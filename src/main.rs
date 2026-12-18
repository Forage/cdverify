// SPDX-License-Identifier: GPL-3.0-or-later

#![deny(unsafe_code)]

mod app;
mod cache;
mod crc;
mod cue;
mod db;
mod decode;
mod disc;
mod events;
mod flacout;
mod parity;
mod repair;
mod report;
mod scan;
mod slip;
mod ui;
mod verify;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use ratatui::crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, KeyEventKind};
use ratatui::crossterm::execute;

use app::{App, Event};
use cache::Cache;
use db::Db;
use verify::Options;

/// Checks a music library's lossless CD rips against AccurateRip and CTDB.
#[derive(Parser, Debug)]
#[command(version)]
struct Cli {
    /// Library folders to scan.
    #[arg(required = true, value_name = "DIR")]
    dirs: Vec<PathBuf>,
    /// Minimum AccurateRip confidence for a track to count as accurate.
    /// Use 2 if you have submitted your own rips to AccurateRip.
    #[arg(long, default_value_t = 1)]
    min_confidence: u32,
    /// Ignore dBpoweramp ACCURATERIPRESULT tags and always decode.
    #[arg(long)]
    no_tag: bool,
    /// Worker threads (default: number of CPUs).
    #[arg(long)]
    threads: Option<usize>,
    /// Pressing offset search range in samples (0 disables the search).
    #[arg(long, default_value_t = crc::MAX_OFFSET, value_parser = clap::value_parser!(i64).range(0..=crc::MAX_OFFSET))]
    offset_range: i64,
    /// Don't list albums that aren't lossless 44.1 kHz/16-bit audio.
    #[arg(long)]
    skip_non_cd: bool,
    /// Report path (JSON; a .txt summary is written alongside). Written on `e`,
    /// or automatically when finished in --headless mode.
    #[arg(long, default_value = "cdverify-report.json")]
    report: PathBuf,
    /// No TUI: print one line per album and write the report when done.
    #[arg(long)]
    headless: bool,
    /// Like --headless, but print progress and results as JSON Lines (one
    /// JSON object per line, described in JSON.md), for programs that run
    /// cdverify.
    #[arg(long)]
    json: bool,
    /// Don't ask the CUETools database (CTDB) for the data track of Enhanced
    /// CDs that AccurateRip doesn't know by their audio tracks alone.
    #[arg(long)]
    no_ctdb: bool,
    /// Use CTDB as the primary source: albums matching CTDB's parity data
    /// are accurate, and only those that don't are checked against
    /// AccurateRip. By default AccurateRip comes first: CTDB decides only
    /// albums AccurateRip doesn't know.
    #[arg(long, conflicts_with = "ctdb_only")]
    ctdb_first: bool,
    /// AccurateRip first (the default; kept for compatibility).
    #[arg(long, hide = true, conflicts_with_all = ["ctdb_only", "ctdb_first"])]
    ar_first: bool,
    /// Check against the CUETools database (CTDB) alone, never asking
    /// AccurateRip. CTDB judges whole discs: albums it doesn't know are Not
    /// Found, and there's no per-track result or sample slip detection.
    #[arg(long, conflicts_with = "no_ctdb")]
    ctdb_only: bool,
    /// Repair albums with ripping errors using CTDB's repair data, writing
    /// corrected copies of the damaged tracks under this folder (mirroring
    /// the library layout). The library itself is never modified.
    #[arg(long, value_name = "DIR")]
    repair: Option<PathBuf>,
    /// Check every album against CTDB's parity data (no writing).
    #[arg(long, hide = true)]
    ctdb_check: bool,
    /// Re-verify every folder, ignoring cached results (the cache is still updated).
    #[arg(long)]
    rescan: bool,
    /// Results cache file [default: ~/.cache/cdverify/cache.json, or
    /// %LOCALAPPDATA%\cdverify\cache.json on Windows].
    #[arg(long)]
    cache: Option<PathBuf>,
}

fn main() -> Result<std::process::ExitCode> {
    let mut cli = Cli::parse();
    cli.headless |= cli.json;
    if let Some(dir) = cli.dirs.iter().find(|d| !d.is_dir()) {
        anyhow::bail!("{} is not a folder", dir.display());
    }
    // Before the scan, not after it.
    report::summary_path(&cli.report)?;
    let ctdb_first = !cli.no_ctdb && cli.ctdb_first;
    let opts = Options {
        min_confidence: cli.min_confidence,
        use_tags: !cli.no_tag,
        offset_range: cli.offset_range,
        max_candidates: 4,
        use_ctdb: !cli.no_ctdb,
        ctdb_first,
        ctdb_only: cli.ctdb_only,
    };
    let threads = cli
        .threads
        .unwrap_or_else(|| thread::available_parallelism().map_or(4, |n| n.get()))
        .max(1);

    let cache_path = cli.cache.clone().unwrap_or_else(cache::default_path);
    let cache = Cache::load(&cache_path, ctdb_first);
    let prior = (!cli.rescan).then(|| Arc::new(cache.clone()));

    let repair_opts = RepairOptions {
        out: cli.repair.clone(),
        check_all: cli.ctdb_check,
        weak_below: verify::weak_ctdb_below(&opts),
    };
    let (tx, rx) = mpsc::channel();
    // Canonicalize so cache keys don't depend on how the path was typed.
    let dirs = cli
        .dirs
        .iter()
        .map(|d| std::fs::canonicalize(d).with_context(|| format!("can't open {}", d.display())))
        .collect::<Result<Vec<_>>>()?;
    let dirs = scan::outermost(dirs);
    // Labels and the layout of repaired copies are relative to this: the
    // folder itself, or the one several have in common.
    let root = scan::common_ancestor(&dirs);
    let db = Arc::new(Db::new());
    // Headless mode has no `r` key, and the repairer's sender would keep the
    // channel open after the workers are gone.
    let repairer = (!cli.headless).then(|| app::Repairer {
        tx: tx.clone(),
        db: db.clone(),
        root: root.clone(),
        out: cli.repair.clone().or_else(repair::default_out),
        weak_below: repair_opts.weak_below,
    });
    // Work out both modes' results (CTDB first and AccurateRip first) so a later run in
    // either mode comes from the cache; without CTDB there's only one.
    // --ctdb-only answers a question of its own.
    let both = !cli.no_ctdb && !cli.ctdb_only;
    start(
        dirs.clone(),
        root.clone(),
        threads,
        opts,
        both,
        prior,
        repair_opts,
        db,
        tx,
        cli.json,
    );

    let mut app = App::new(cli.report.clone(), cli.skip_non_cd, cache, cache_path);
    app.repairer = repairer;
    app.sources = match (cli.no_ctdb, cli.ctdb_only, ctdb_first) {
        (true, _, _) => "AccurateRip",
        (_, true, _) => "CTDB",
        (_, _, true) => "CTDB + AccurateRip",
        (_, _, false) => "AccurateRip + CTDB",
    };
    if cli.json {
        let mode = match (cli.no_ctdb, cli.ctdb_only, ctdb_first) {
            (true, _, _) => "ar-only",
            (_, true, _) => "ctdb-only",
            (_, _, true) => "ctdb-first",
            (_, _, false) => "ar-first",
        };
        events::emit(events::hello(&root, &dirs, mode, cli.repair.as_deref()));
    }
    app.dirs = dirs;
    if cli.headless {
        run_headless(&mut app, rx, cli.json.then(events::Emitter::default))
    } else {
        let mut terminal = ratatui::init();
        quiet_worker_panics();
        execute!(std::io::stdout(), EnableMouseCapture)?;
        let result = run_tui(&mut terminal, &mut app, rx);
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        ratatui::restore();
        if let Err(e) = app.save_cache() {
            eprintln!("{e}");
        }
        result.map(|()| std::process::ExitCode::SUCCESS)
    }
}

/// Keeps panics off the TUI's screen unless they end it. ratatui's panic
/// hook restores the terminal on any panic, but workers and repairs catch
/// theirs and go on (reporting them in their results), which would leave
/// the TUI drawing into a terminal out of raw mode, with the message
/// printed over it. Only the main thread's panics reach ratatui's hook.
fn quiet_worker_panics() {
    let main = thread::current().id();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if thread::current().id() == main {
            hook(info);
        }
    }));
}

/// Scans `root` and processes folders on `threads` worker threads.
#[derive(Clone)]
struct RepairOptions {
    out: Option<PathBuf>,
    check_all: bool,
    /// CTDB matches below this confidence don't stop a repair of an album
    /// AccurateRip finds errors in.
    weak_below: u32,
}

/// Whether --ar-first mode checks this album against CTDB's parity data.
fn wants_repair(album: &verify::AlbumResult, ro: &RepairOptions) -> bool {
    ro.check_all
        || (album.ctdb_known
            && (album.slip.is_some()
                || album.realign.is_some()
                || (album.verdict == verify::Verdict::RipErrors && album.diagnosis.is_none())))
}

/// Undoes [`maybe_repair`] on a cached result, so it can be reused as the
/// AccurateRip half of a CTDB-first check.
fn without_repair(album: &verify::AlbumResult, min_confidence: u32) -> verify::AlbumResult {
    let mut album = album.clone();
    verify::undo_ctdb_outvote(&mut album, min_confidence);
    if let Some(outcome) = album.repair_outcome.take() {
        let note = format!("; {}", outcome.verdict_note());
        album.reason = album.reason.trim_suffix(&note).to_string();
        if outcome == repair::Outcome::Verified {
            album.recheck = verify::needs_recheck(&album);
        }
    }
    album.repair = None;
    album.ctdb_match = None;
    album.repair_plan = None;
    // Whatever is built on it is checked against CTDB this run.
    album.cached = false;
    album
}

/// Checks albums with ripping errors against CTDB's parity data (every
/// album with `check_all`), writing repaired copies when `--repair` is given
/// and `write` is set (this run is in --ar-first mode: only the run's own mode
/// writes, so the two modes never write different repairs to one place).
/// `known`: the outcome of a CTDB check already made for the album's TOC.
/// `plan`: the CTDB-first check's repair plan, with the TOC it's for. For
/// the album's own TOC it writes the copy without a check; it's kept for a
/// later --repair if the album stays repairable to the same entry.
#[expect(
    clippy::too_many_arguments,
    reason = "worker plumbing, called from one place"
)]
fn maybe_repair(
    album: &mut verify::AlbumResult,
    job: &scan::AlbumJob,
    root: &std::path::Path,
    db: &Db,
    ro: &RepairOptions,
    write: bool,
    known: Option<(repair::Checked, Option<Vec<repair::EntryResult>>)>,
    plan: Option<(&str, &repair::RepairPlan)>,
    progress: verify::Progress<'_>,
) {
    // Already checked against CTDB (CTDB first).
    if album.repair_outcome.is_some() {
        return;
    }
    let Some(toc) = album.ctdb_toc.clone() else {
        return;
    };
    if wants_repair(album, ro) {
        let dest = ro
            .out
            .as_ref()
            .filter(|_| write)
            .map(|o| repair::destination(o, root, &job.dir));
        // The CTDB-first check's plan for this TOC writes the copy without
        // checking the album again.
        let planned = || {
            let plan = plan.filter(|(t, _)| *t == toc).map(|(_, p)| p);
            let (plan, dest) = plan.zip(dest.as_deref())?;
            Some(repair::write_planned(job, plan, dest, &mut |f| {
                progress(verify::Stage::Repair, f)
            }))
        };
        let mut entries = None;
        let known = known.map(|(checked, e)| {
            entries = e;
            checked
        });
        let (outcome, msg, entry) = known.or_else(planned).unwrap_or_else(|| {
            let distrust = match album.verdict {
                verify::Verdict::RipErrors => ro.weak_below,
                _ => 0,
            };
            let (checked, e) = repair::run(
                job,
                &toc,
                db,
                album.slip,
                album.realign.as_ref(),
                dest.as_deref(),
                distrust,
                &album.mismatched(),
                &mut |f| progress(verify::Stage::Repair, f),
            );
            entries = e;
            checked
        });
        let outvoted = outcome == repair::Outcome::Verified
            && repair::exact_match(&msg)
                .is_some_and(|m| verify::ctdb_outvotes(album, m, ro.weak_below));
        if !outvoted && (album.verdict == verify::Verdict::RipErrors || album.slip.is_some()) {
            album.reason = format!("{}; {}", album.reason, outcome.verdict_note());
        }
        if let Some(recheck) = outcome.recheck() {
            album.recheck = recheck;
        }
        // Not written (yet): the plan for this entry is kept for --repair.
        if outcome == repair::Outcome::Repairable {
            album.repair_plan = plan
                .map(|(_, p)| p)
                .filter(|p| entry == Some(repair::CtdbMatch::new(p.confidence, p.offset)))
                .cloned();
        }
        album.repair_outcome = Some(outcome);
        album.repair = Some(msg);
        album.ctdb_match = entry;
        album.ctdb_entries = entries;
    }
}

/// Checks one album in this run's mode and, with `both`, in the other mode
/// too, sharing the AccurateRip and CTDB checks between them. `other` is a
/// cached result for the other mode, which is reused.
#[expect(
    clippy::too_many_arguments,
    reason = "worker plumbing, called from one place"
)]
fn check_album(
    job: &scan::AlbumJob,
    root: &std::path::Path,
    db: &Db,
    opts: &Options,
    both: bool,
    ro: &RepairOptions,
    other: Option<verify::AlbumResult>,
    progress: verify::Progress<'_>,
) -> (verify::AlbumResult, Option<verify::AlbumResult>) {
    let dest = ro
        .out
        .as_ref()
        .map(|o| repair::destination(o, root, &job.dir));
    if !both {
        let mut album = match opts.ctdb_first {
            true => {
                verify::verify_ctdb_first(job, db, opts, dest.as_deref(), None, None, progress).0
            }
            false => verify::verify(job, db, opts, progress),
        };
        maybe_repair(&mut album, job, root, db, ro, true, None, None, progress);
        return (album, None);
    }
    // With the other mode cached, only this run's mode is checked, and
    // (being this run's) it may write repaired copies.
    let (normal, inverted) = match (other, opts.ctdb_first) {
        (Some(normal), true) => {
            // A result from CTDB has no AccurateRip check in it to reuse.
            let ar = (!normal.ar_unknown).then(|| without_repair(&normal, opts.min_confidence));
            let inverted = verify::verify_ctdb_first(
                job,
                db,
                opts,
                dest.as_deref(),
                ar.as_ref(),
                None,
                progress,
            )
            .0;
            (normal, inverted)
        }
        (Some(inverted), false) => {
            let mut normal = verify::verify(job, db, opts, progress);
            let plan = plan_for(&inverted);
            maybe_repair(&mut normal, job, root, db, ro, true, None, plan, progress);
            (normal, inverted)
        }
        (None, _) => check_both(job, root, db, opts, dest.as_deref(), ro, progress),
    };
    let normal = ar_fallback(normal, &inverted);
    match opts.ctdb_first {
        true => (inverted, Some(normal)),
        false => (normal, Some(inverted)),
    }
}

/// The --ar-first result for an album AccurateRip can't decide: one it
/// doesn't know, couldn't be asked about, or knows only some tracks of (or
/// below `--min-confidence`). That's CTDB's, from the CTDB-first check
/// (`inverted`), as CTDB-first mode falls back to AccurateRip. The two modes
/// differ only in which database decides an album both know.
fn ar_fallback(normal: verify::AlbumResult, inverted: &verify::AlbumResult) -> verify::AlbumResult {
    use verify::Verdict;
    let lookup_failed = normal.verdict == Verdict::CannotCheck
        && normal.reason.starts_with(verify::AR_LOOKUP_FAILED);
    let undecided = matches!(normal.verdict, Verdict::NotFound | Verdict::CannotCheck);
    if !undecided {
        return normal;
    }
    if matches!(inverted.verdict, Verdict::NotFound | Verdict::CannotCheck) {
        // Neither database decides it: say what CTDB found too ("not in
        // CTDB", or a failed lookup), which the CTDB-first check adds to
        // this same AccurateRip result.
        let mut normal = normal;
        if let Some(ctdb) = inverted.reason.strip_prefix(normal.reason.as_str())
            && !ctdb.is_empty()
        {
            normal.reason.push_str(ctdb);
            normal.recheck |= inverted.recheck;
        }
        return normal;
    }
    let mut album = inverted.clone();
    album.ctdb_first = false;
    album.ar_unknown = true;
    album.cached = false;
    // The verdict says what CTDB found; say what AccurateRip did.
    if !album.reason.contains("AccurateRip") {
        let mut ar = normal.reason.chars();
        let ar: String = ar
            .next()
            .map(|c| c.to_lowercase().chain(ar).collect())
            .unwrap_or_default();
        album.reason = format!("{}; {ar}", album.reason);
    }
    // A failed lookup is worth retrying; an album AccurateRip can't decide
    // gets its verdict from CTDB, which settles it like CTDB-first mode does.
    album.recheck |= lookup_failed;
    album
}

/// Both modes' results for an album, from one AccurateRip and one CTDB check.
fn check_both(
    job: &scan::AlbumJob,
    root: &std::path::Path,
    db: &Db,
    opts: &Options,
    dest: Option<&std::path::Path>,
    ro: &RepairOptions,
    progress: verify::Progress<'_>,
) -> (verify::AlbumResult, verify::AlbumResult) {
    // CTDB's parity pass shares AccurateRip's first decode.
    let mut prep = verify::CtdbPrep::new(job, db, opts);
    let mut normal = verify::verify_with(job, db, opts, prep.as_mut(), progress);
    // Only this run's mode writes repaired copies: the two modes' CTDB
    // checks can be for different TOCs, and so different repairs.
    let dest = dest.filter(|_| opts.ctdb_first);
    let (inverted, checked) =
        verify::verify_ctdb_first(job, db, opts, dest, Some(&normal), prep, progress);
    // --ar-first mode's CTDB check is the same one if it's for the same TOC.
    // In --ar-first mode with --repair, a repairable album's copy is written
    // from that check's plan, or else the album is checked again to write it
    // (a rare second decode).
    let write = !opts.ctdb_first;
    let known = checked
        .filter(|_| inverted.ctdb_toc == normal.ctdb_toc)
        .filter(|(o, ..)| !(write && ro.out.is_some() && *o == repair::Outcome::Repairable))
        .map(|c| (c, inverted.ctdb_entries.clone()));
    let plan = plan_for(&inverted);
    maybe_repair(&mut normal, job, root, db, ro, write, known, plan, progress);
    (normal, inverted)
}

/// The CTDB-first check's repair plan and the TOC it's for (which may be
/// another layout than the one --ar-first mode starts from).
fn plan_for(inverted: &verify::AlbumResult) -> Option<(&str, &repair::RepairPlan)> {
    let plan = inverted.repair_plan.as_ref()?;
    let toc = inverted.ctdb_toc.as_deref()?;
    (inverted.repair_outcome == Some(repair::Outcome::Repairable)).then_some((toc, plan))
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker plumbing, called from one place"
)]
fn start(
    dirs: Vec<PathBuf>,
    root: PathBuf,
    threads: usize,
    opts: Options,
    both: bool,
    prior: Option<Arc<Cache>>,
    ro: RepairOptions,
    db: Arc<Db>,
    tx: Sender<Event>,
    json: bool,
) {
    thread::spawn(move || {
        let folders = scan::find_folders(&dirs);
        let _ = tx.send(Event::Total(folders.len()));
        let queue = Arc::new(Mutex::new(VecDeque::from(folders)));
        for worker in 0..threads {
            let (queue, db, opts, tx) = (queue.clone(), db.clone(), opts, tx.clone());
            let prior = prior.clone();
            let ro = ro.clone();
            let root = root.clone();
            thread::spawn(move || {
                loop {
                    let next = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
                    let Some((dir, files)) = next else { break };
                    // A panic (say, in a decoder) costs this folder only, and
                    // its Done still arrives so the run can finish.
                    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        check_folder(
                            worker,
                            &dir,
                            &files,
                            &root,
                            &db,
                            &opts,
                            both,
                            prior.as_deref(),
                            &ro,
                            &tx,
                            json,
                        )
                    }));
                    let event = done.unwrap_or_else(|panic| {
                        let label = dir
                            .strip_prefix(&root)
                            .unwrap_or(&dir)
                            .display()
                            .to_string();
                        Event::Done {
                            worker,
                            albums: vec![verify::internal_error(&dir, label, &*panic)],
                            dir,
                            stamps: None,
                            from_cache: false,
                            other: both.then(Vec::new),
                        }
                    });
                    let _ = tx.send(event);
                }
            });
        }
    });
}

/// Whether `out` (the --repair folder) holds a repaired copy of one of the
/// album's files.
fn has_repaired_copy(
    album: &verify::AlbumResult,
    out: &std::path::Path,
    root: &std::path::Path,
) -> bool {
    let dest = repair::destination(out, root, &album.dir);
    album
        .tracks
        .iter()
        .filter_map(|t| t.path.file_name())
        .any(|name| dest.join(name).is_file())
}

/// A hook that turns where an album's decodes and repair writing are into
/// Track events.
fn track_hook(
    tx: &Sender<Event>,
    worker: usize,
    dir: &std::path::Path,
    job: &scan::AlbumJob,
) -> decode::TrackHook {
    let (tx, title, dir) = (tx.clone(), job.title.clone(), dir.to_path_buf());
    let numbers: Vec<u32> = (job.tracks.iter().enumerate())
        .map(|(k, t)| t.number.unwrap_or(k as u32 + 1))
        .collect();
    let mut pass = 0;
    Box::new(move |d| {
        let (phase, k, index, tracks) = match d {
            decode::Decoding::Pass => {
                pass += 1;
                return;
            }
            decode::Decoding::Track(k) => ("check", k, k, numbers.len()),
            decode::Decoding::Writing { track, nth, of } => ("repair", track, nth, of),
        };
        let _ = tx.send(Event::Track {
            worker,
            dir: dir.clone(),
            album: title.clone(),
            number: numbers[k],
            index,
            tracks,
            pass,
            phase,
        });
    })
}

/// Checks one folder, or takes its results from `prior`, and returns its
/// `Done` event.
#[expect(
    clippy::too_many_arguments,
    reason = "worker plumbing, called from one place"
)]
fn check_folder(
    worker: usize,
    dir: &std::path::Path,
    files: &[PathBuf],
    root: &std::path::Path,
    db: &Db,
    opts: &Options,
    both: bool,
    prior: Option<&Cache>,
    ro: &RepairOptions,
    tx: &Sender<Event>,
    json: bool,
) -> Event {
    let stamps = cache::stamps(files);
    let other_opts = Options {
        ctdb_first: !opts.ctdb_first,
        ..*opts
    };
    let lookup = |other: bool| {
        let (c, s) = prior.zip(stamps.as_ref())?;
        let (albums, o) = match other {
            true => (c.get_other(dir, s)?, &other_opts),
            false => (c.get(dir, s)?, opts),
        };
        verify::cached_valid(&albums, o).then_some(albums)
    };
    // A repairable album gets its repaired copy written when --repair is
    // given, as does a repaired one whose copy isn't in that folder (another
    // --repair folder, or one since deleted).
    let unrepaired = |a: &verify::AlbumResult| {
        ro.out.as_ref().is_some_and(|out| match a.repair_outcome {
            Some(repair::Outcome::Repairable) => true,
            Some(repair::Outcome::Repaired) => !has_repaired_copy(a, out, root),
            _ => false,
        })
    };
    let cached = |other: bool| lookup(other).filter(|albums| !albums.iter().any(unrepaired));
    // This mode's cached results are enough. The other mode is only filled
    // in for folders that get scanned anyway: one missing from the cache
    // needs rechecking (e.g. an album AccurateRip doesn't know), which is
    // for a run in that mode.
    // A CTDB-first result accepted for an exact CTDB match may need another
    // look, which the --ar-first results cached beside it tell.
    let stale_other = opts.ctdb_first
        && prior
            .zip(stamps.as_ref())
            .and_then(|(c, s)| c.get_other(dir, s))
            .is_some_and(|a| verify::stale_ctdb_match(&a));
    if let Some(albums) = cached(false).filter(|_| !stale_other) {
        // The other mode's results too, if cached, for --json's
        // `other_mode` (the app doesn't store them again).
        let other = (json && both).then(|| cached(true)).flatten();
        return Event::Done {
            worker,
            dir: dir.to_path_buf(),
            stamps,
            from_cache: true,
            albums,
            other,
        };
    }
    // Repairable albums whose corrections are cached only need their copies
    // written: no decode to work the corrections out again.
    if let Some(out) = &ro.out
        && let Some(mut albums) = lookup(false).filter(|albums| {
            albums.iter().any(unrepaired)
                && albums.iter().filter(|a| unrepaired(a)).all(|a| {
                    a.repair_plan
                        .as_ref()
                        .is_some_and(|p| !p.bound_crcs.is_empty())
                })
        })
    {
        let label = dir.trim_prefix(root).display().to_string();
        let _ = tx.send(Event::Started {
            worker,
            dir: dir.to_path_buf(),
            label,
        });
        let jobs = scan::group(dir, scan::probe_files(files));
        // Progress covers the folder: each album its share.
        let count = albums.iter().filter(|a| unrepaired(a)).count().max(1);
        for (i, album) in albums.iter_mut().filter(|a| unrepaired(a)).enumerate() {
            let Some(job) = jobs.iter().find(|j| j.title == album.title) else {
                continue;
            };
            let Some(plan) = album.repair_plan.take() else {
                continue;
            };
            let dest = repair::destination(out, root, &job.dir);
            let mut progress = |frac: f32| {
                let _ = tx.send(Event::Progress {
                    worker,
                    stage: verify::Stage::Repair,
                    frac: (i as f32 + frac) / count as f32,
                });
            };
            let mut write = || repair::write_planned(job, &plan, &dest, &mut progress);
            let (outcome, msg, _) = match json {
                true => decode::with_track_hook(track_hook(tx, worker, dir, job), write),
                false => write(),
            };
            if outcome == repair::Outcome::Repaired {
                album.reason = album.reason.replacen(
                    repair::Outcome::Repairable.verdict_note(),
                    outcome.verdict_note(),
                    1,
                );
            } else {
                // Writing failed: the plan is still good for another try.
                album.repair_plan = Some(plan);
            }
            album.repair_outcome = Some(outcome);
            album.repair = Some(msg);
            album.cached = false;
        }
        let other = both.then(|| lookup(true)).flatten();
        return Event::Done {
            worker,
            dir: dir.to_path_buf(),
            stamps,
            from_cache: false,
            albums,
            other,
        };
    }
    let other_hit = both.then(|| cached(true)).flatten();
    let label = dir.trim_prefix(root).display().to_string();
    let _ = tx.send(Event::Started {
        worker,
        dir: dir.to_path_buf(),
        label,
    });
    let tracks = scan::probe_files(files);
    let jobs = scan::group(dir, tracks);
    let n = jobs.len() as f32;
    // The other mode's cached results are reused album by album, if the
    // albums still line up with this folder's.
    let mut other_hit = other_hit
        .filter(|a| a.len() == jobs.len() && a.iter().zip(&jobs).all(|(r, j)| r.title == j.title))
        .map(Vec::into_iter);
    let (albums, other): (Vec<_>, Vec<_>) = jobs
        .iter()
        .enumerate()
        .map(|(i, job)| {
            let mut progress = |stage, frac: f32| {
                let _ = tx.send(Event::Progress {
                    worker,
                    stage,
                    frac: (i as f32 + frac) / n,
                });
            };
            let other = other_hit.as_mut().and_then(Iterator::next);
            let check = || check_album(job, root, db, opts, both, ro, other, &mut progress);
            // Only --json shows which track is being decoded.
            match json {
                true => decode::with_track_hook(track_hook(tx, worker, dir, job), check),
                false => check(),
            }
        })
        .unzip();
    Event::Done {
        worker,
        dir: dir.to_path_buf(),
        stamps,
        from_cache: false,
        albums,
        other: both.then(|| other.into_iter().flatten().collect()),
    }
}

fn run_tui(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: Receiver<Event>,
) -> Result<()> {
    loop {
        // Progress events arrive per decoded packet; coalesce them per frame.
        while let Ok(ev) = rx.try_recv() {
            app.handle(ev);
        }
        terminal.draw(|f| ui::draw(f, app))?;
        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                event::Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if app.key(key) {
                        return Ok(());
                    }
                }
                event::Event::Mouse(m) => app.mouse(m),
                _ => {}
            }
        }
    }
}

/// Fails (exit status 1) if the workers stopped before every folder was
/// checked. With `json`, prints JSON Lines instead of text.
fn run_headless(
    app: &mut App,
    rx: Receiver<Event>,
    mut json: Option<events::Emitter>,
) -> Result<std::process::ExitCode> {
    while !app.finished() {
        let Ok(ev) = rx.recv() else { break };
        let skip_non_cd = app.skip_non_cd;
        let shown = |a: &verify::AlbumResult| !skip_non_cd || !app::is_non_cd(a);
        match &mut json {
            Some(e) => e.lines(&ev, shown).into_iter().for_each(events::emit),
            None => {
                if let Event::Done { albums, .. } = &ev {
                    for a in albums.iter().filter(|a| shown(a)) {
                        events::print(format_args!(
                            "{:<18} {}  [{}]",
                            a.verdict.label(),
                            a.title,
                            a.reason
                        ));
                        if let Some(r) = &a.repair {
                            events::print(format_args!("{:<18} {r}", ""));
                        }
                    }
                }
            }
        }
        app.handle(ev);
        // Nobody reads the rest (`cdverify --headless lib | head`): stop, but
        // keep what's been checked so far.
        if events::reader_gone() {
            break;
        }
    }
    // In JSON mode, problems go to standard output too, as warnings.
    let warn = |msg: &str| match json {
        Some(_) => events::emit(events::warning(msg)),
        None => eprintln!("{msg}"),
    };
    if !app.finished() {
        warn("Workers stopped before every folder was checked");
    }
    if let Err(e) = app.save_cache() {
        warn(&e);
    }
    let (json_path, txt) = report::write(&app.report_path, &app.albums)?;
    match json {
        Some(_) => events::emit(events::finished(
            app.finished(),
            app.done,
            app.cached,
            &json_path,
            &txt,
        )),
        None => {
            eprintln!(
                "{} of {} folders from cache ({})",
                app.cached,
                app.done,
                app.cache_path.display()
            );
            eprintln!(
                "Report written to {} and {}",
                json_path.display(),
                txt.display()
            );
        }
    }
    Ok(match app.finished() {
        true => std::process::ExitCode::SUCCESS,
        false => std::process::ExitCode::FAILURE,
    })
}
