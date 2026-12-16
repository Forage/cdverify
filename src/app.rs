// SPDX-License-Identifier: GPL-3.0-or-later

//! TUI application state.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Margin, Position, Rect};
use ratatui::widgets::ListState;

use crate::cache::{Cache, FileStamp};
use crate::report;
use crate::verify::{AlbumResult, Stage, Verdict};

pub enum Event {
    /// Number of folders to process, once scanning finishes.
    Total(usize),
    Started {
        worker: usize,
        dir: PathBuf,
        label: String,
    },
    Progress {
        worker: usize,
        stage: Stage,
        frac: f32,
    },
    /// A decode of an album reached a track (for --json).
    Track {
        worker: usize,
        dir: PathBuf,
        album: String,
        number: u32,
        /// 0-based position in the album, of `tracks`.
        index: usize,
        tracks: usize,
        /// Which decode of the album this is: 1 for the first, which every
        /// check makes; more for a second offset pass or a realigned repair.
        pass: u32,
        /// "check" while decoding to check, "repair" while writing repaired
        /// copies (`index` and `tracks` then count the files to write).
        phase: &'static str,
    },
    /// Progress or outcome of a repair started with `r`.
    Repair {
        dir: PathBuf,
        title: String,
        msg: String,
        /// Set once the repair is finished.
        outcome: Option<crate::repair::Outcome>,
        /// The CTDB entry the repair matches, once finished.
        entry: Option<crate::repair::CtdbMatch>,
    },
    Done {
        worker: usize,
        dir: PathBuf,
        /// File stamps for the cache (`None` if a file couldn't be stat'ed).
        stamps: Option<Vec<FileStamp>>,
        from_cache: bool,
        albums: Vec<AlbumResult>,
        /// With `--both`: the other mode's results, for the cache.
        other: Option<Vec<AlbumResult>>,
    },
}

/// Screen areas from the last draw, for mouse hit-testing.
#[derive(Debug, Default)]
pub struct HitAreas {
    pub tabs: Vec<Rect>,
    pub list: Rect,
    pub details: Rect,
}

/// What the `r` key needs to repair an album in the background.
pub struct Repairer {
    pub tx: std::sync::mpsc::Sender<Event>,
    pub db: std::sync::Arc<crate::db::Db>,
    pub root: PathBuf,
    /// `None` without `--repair` and a home folder for the default.
    pub out: Option<PathBuf>,
    /// CTDB matches below this confidence don't stop a repair of an album
    /// AccurateRip finds errors in.
    pub weak_below: u32,
}

/// A folder being checked.
pub struct Active {
    pub name: String,
    /// Progress through the current pass over the audio.
    pub frac: f32,
    /// The most progress seen, which the overall gauge counts so that a
    /// second pass doesn't move it backwards.
    pub peak: f32,
    pub stage: Stage,
}

pub struct App {
    pub albums: Vec<AlbumResult>,
    pub total: Option<usize>,
    pub done: usize,
    /// Per worker: (folder being processed, progress within it).
    pub active: BTreeMap<usize, Active>,
    pub tab: usize,
    pub lists: [ListState; Verdict::ALL.len()],
    pub detail_scroll: usize,
    pub message: Option<String>,
    pub report_path: PathBuf,
    pub skip_non_cd: bool,
    pub cache: Cache,
    pub cache_path: PathBuf,
    cache_dirty: bool,
    /// Folders whose results came from the cache.
    pub cached: usize,
    pub hit: HitAreas,
    pub repairer: Option<Repairer>,
    /// The databases checked against, in order, for the progress panel.
    pub sources: &'static str,
    repairing: bool,
    /// The scanned folders, and the folders seen in them so far: once all
    /// are in, cache entries for folders no longer there are dropped.
    pub dirs: Vec<PathBuf>,
    seen: std::collections::HashSet<PathBuf>,
}

impl App {
    pub fn new(report_path: PathBuf, skip_non_cd: bool, cache: Cache, cache_path: PathBuf) -> App {
        App {
            albums: Vec::new(),
            total: None,
            done: 0,
            active: BTreeMap::new(),
            tab: 0,
            lists: Default::default(),
            detail_scroll: 0,
            message: None,
            report_path,
            skip_non_cd,
            cache,
            cache_path,
            cache_dirty: false,
            cached: 0,
            hit: HitAreas::default(),
            repairer: None,
            sources: "AccurateRip",
            repairing: false,
            dirs: Vec::new(),
            seen: Default::default(),
        }
    }

    pub fn finished(&self) -> bool {
        self.total.is_some_and(|t| self.done >= t)
    }

    pub fn bucket(&self, v: Verdict) -> Vec<&AlbumResult> {
        self.albums.iter().filter(|a| a.verdict == v).collect()
    }

    pub fn selected(&self) -> Option<&AlbumResult> {
        let v = Verdict::ALL[self.tab];
        let i = self.lists[self.tab].selected()?;
        self.bucket(v).get(i).copied()
    }

    pub fn handle(&mut self, ev: Event) {
        match ev {
            Event::Total(n) => self.total = Some(n),
            Event::Started { worker, label, .. } => {
                self.active.insert(
                    worker,
                    Active {
                        name: label,
                        frac: 0.0,
                        peak: 0.0,
                        stage: Stage::Check,
                    },
                );
            }
            Event::Track { .. } => {}
            Event::Progress {
                worker,
                stage,
                frac,
            } => {
                if let Some(a) = self.active.get_mut(&worker) {
                    a.frac = frac;
                    a.peak = a.peak.max(frac);
                    a.stage = stage;
                }
            }
            Event::Repair {
                dir,
                title,
                msg,
                outcome,
                entry,
            } => {
                if let Some(outcome) = outcome {
                    self.repairing = false;
                    if let Some(a) = self
                        .albums
                        .iter_mut()
                        .find(|a| a.dir == dir && a.title == title)
                    {
                        apply_repair(a, outcome, msg.clone(), entry);
                    }
                    let found = self.cache.update_album(&dir, &title, |a| {
                        apply_repair(a, outcome, msg.clone(), entry);
                    });
                    if found {
                        self.cache_dirty = true;
                        let _ = self.save_cache();
                    }
                }
                self.message = Some(msg);
            }
            Event::Done {
                worker,
                dir,
                stamps,
                from_cache,
                albums,
                other,
            } => {
                self.active.remove(&worker);
                self.done += 1;
                self.seen.insert(dir.clone());
                if from_cache {
                    self.cached += 1;
                } else {
                    if let Some(other) = other {
                        self.cache.update_other(dir.clone(), stamps.clone(), &other);
                    }
                    self.cache.update(dir, stamps, &albums);
                    self.cache_dirty = true;
                }
                if self.finished() {
                    for dir in &self.dirs {
                        if self.cache.prune(dir, &self.seen) {
                            self.cache_dirty = true;
                        }
                    }
                    let _ = self.save_cache();
                }
                for a in albums {
                    if self.skip_non_cd && is_non_cd(&a) {
                        continue;
                    }
                    self.insert(a);
                }
            }
        }
    }

    /// Writes the cache if it changed since the last save. On failure the
    /// error is also shown as the status message.
    pub fn save_cache(&mut self) -> Result<(), String> {
        if !self.cache_dirty {
            return Ok(());
        }
        match self.cache.save(&self.cache_path) {
            Ok(()) => {
                self.cache_dirty = false;
                Ok(())
            }
            Err(e) => {
                let msg = format!("Saving cache to {} failed: {e}", self.cache_path.display());
                self.message = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Inserts keeping each bucket sorted, and keeps the selection on the same album.
    fn insert(&mut self, album: AlbumResult) {
        let tab = album.verdict.index();
        fn key(a: &AlbumResult) -> (&PathBuf, &String) {
            (&a.dir, &a.title)
        }
        let pos = self.albums.partition_point(|a| key(a) < key(&album));
        let rank = self.albums[..pos]
            .iter()
            .filter(|a| a.verdict == album.verdict)
            .count();
        self.albums.insert(pos, album);
        let list = &mut self.lists[tab];
        match list.selected() {
            None => list.select(Some(0)),
            Some(s) if s >= rank => list.select(Some(s + 1)),
            _ => {}
        }
    }

    /// Returns true to quit.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        let len = self.bucket(Verdict::ALL[self.tab]).len();
        match key.code {
            KeyCode::Char('q') => return true,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return true,
            // Esc is often pressed to dismiss a terminal text selection, so it
            // only clears the status message.
            KeyCode::Esc => self.message = None,
            KeyCode::Char('c') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.copy_musicbrainz_url()
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.set_tab((self.tab + 1) % Verdict::ALL.len())
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                self.set_tab((self.tab + Verdict::ALL.len() - 1) % Verdict::ALL.len())
            }
            KeyCode::Char(c @ '1'..='5') => self.set_tab(c as usize - '1' as usize),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Home | KeyCode::Char('g') => self.move_selection(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.move_selection(len as isize),
            KeyCode::PageDown => self.move_selection(self.list_page()),
            KeyCode::PageUp => self.move_selection(-self.list_page()),
            KeyCode::Char('r') => self.start_repair(),
            KeyCode::Char('e') => {
                self.message = Some(match report::write(&self.report_path, &self.albums) {
                    Ok((json, txt)) => {
                        format!("Report written to {} and {}", json.display(), txt.display())
                    }
                    Err(e) => format!("Report failed: {e}"),
                });
            }
            _ => {}
        }
        false
    }

    /// Clicks select tabs and albums; the wheel moves the album selection or
    /// scrolls the track details, depending on what is under the pointer.
    pub fn mouse(&mut self, ev: MouseEvent) {
        let pos = Position::new(ev.column, ev.row);
        let list_inner = self.hit.list.inner(Margin::new(1, 1));
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(i) = self.hit.tabs.iter().position(|r| r.contains(pos)) {
                    self.set_tab(i);
                } else if list_inner.contains(pos) {
                    let row = (ev.row - list_inner.y) as usize + self.lists[self.tab].offset();
                    if row < self.bucket(Verdict::ALL[self.tab]).len() {
                        self.lists[self.tab].select(Some(row));
                        self.detail_scroll = 0;
                    }
                }
            }
            MouseEventKind::ScrollDown if self.hit.list.contains(pos) => self.move_selection(1),
            MouseEventKind::ScrollUp if self.hit.list.contains(pos) => self.move_selection(-1),
            MouseEventKind::ScrollDown if self.hit.details.contains(pos) => self.detail_scroll += 3,
            MouseEventKind::ScrollUp if self.hit.details.contains(pos) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3)
            }
            _ => {}
        }
    }

    /// Checks the selected album against CTDB's repair data in the
    /// background and writes repaired copies if possible.
    fn start_repair(&mut self) {
        if self.repairing {
            self.message = Some("A repair is already running".into());
            return;
        }
        let (Some(r), Some(album)) = (&self.repairer, self.selected()) else {
            return;
        };
        match album.repair_outcome {
            Some(crate::repair::Outcome::Verified) => {
                self.message =
                    Some("This rip matches CTDB exactly; there's nothing to repair".into());
                return;
            }
            Some(crate::repair::Outcome::Blind) => {
                self.message = Some(
                    "This rip matches CTDB, which doesn't check the ends of the disc where \
                     AccurateRip finds errors; CTDB can't repair them"
                        .into(),
                );
                return;
            }
            Some(crate::repair::Outcome::Repaired) => {
                self.message = Some(
                    "A repaired copy was already written (use --rescan to check again)".into(),
                );
                return;
            }
            // Only an album that CTDB itself flagged gets checked again.
            None if album.verdict == Verdict::Accurate && album.slip.is_none() => {
                self.message = Some("This rip is accurate; there's nothing to repair".into());
                return;
            }
            _ => {}
        }
        let Some(toc) = album.ctdb_toc.clone() else {
            self.message = Some("This album can't be repaired (not checked against CTDB)".into());
            return;
        };
        let (dir, title) = (album.dir.clone(), album.title.clone());
        let slip = album.slip;
        let realign = album.realign.clone();
        let mismatched = album.mismatched();
        let distrust = match album.verdict {
            Verdict::RipErrors => r.weak_below,
            _ => 0,
        };
        let paths: Vec<PathBuf> = album.tracks.iter().map(|t| t.path.clone()).collect();
        let hidden = album.hidden_track.clone();
        let (tx, db) = (r.tx.clone(), r.db.clone());
        let Some(out) = &r.out else {
            self.message = Some("No home folder for repaired copies; pass --repair DIR".into());
            return;
        };
        let dest = crate::repair::destination(out, &r.root, &dir);
        self.repairing = true;
        self.message = Some(format!("Checking {title} against CTDB…"));
        std::thread::spawn(move || {
            // A panic (in probing, decoding, …) must still end the repair,
            // or `r` stays locked out.
            let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut files = paths.clone();
                files.extend(crate::scan::cue_files_beside(&paths));
                files.extend(hidden.clone());
                let mut tracks = crate::scan::probe_files(&files);
                let hidden = crate::scan::order_tracks(&mut tracks);
                let job = crate::scan::AlbumJob {
                    dir: dir.clone(),
                    title: title.clone(),
                    tracks,
                    hidden,
                };
                let mut last = 0;
                let mut progress = |f: f32| {
                    let pct = (f * 100.0) as u32;
                    if pct >= last + 2 {
                        last = pct;
                        let msg = format!("Checking {title} against CTDB: {pct}%");
                        let _ = tx.send(Event::Repair {
                            dir: dir.clone(),
                            title: title.clone(),
                            msg,
                            outcome: None,
                            entry: None,
                        });
                    }
                };
                crate::repair::run(
                    &job,
                    &toc,
                    &db,
                    slip,
                    realign.as_ref(),
                    Some(&dest),
                    distrust,
                    &mismatched,
                    &mut progress,
                )
                // The screen shows no entries.
                .0
            }))
            .unwrap_or_else(|panic| {
                (
                    crate::repair::Outcome::Failed,
                    format!(
                        "Repair check failed: internal error: {}",
                        crate::verify::panic_message(&*panic)
                    ),
                    None,
                )
            });
            let (outcome, msg, entry) = checked;
            let _ = tx.send(Event::Repair {
                dir,
                title,
                msg,
                outcome: Some(outcome),
                entry,
            });
        });
    }

    fn copy_musicbrainz_url(&mut self) {
        let Some(url) = self.selected().and_then(|a| a.musicbrainz_url()) else {
            self.message = Some("No MusicBrainz disc ID for this album".into());
            return;
        };
        self.message = Some(match copy_to_clipboard(&url) {
            Ok(()) => format!("Copied {url}"),
            Err(e) => format!("Copy failed: {e}"),
        });
    }

    /// Albums visible in the list (inside its border).
    fn list_page(&self) -> isize {
        (self.hit.list.height.saturating_sub(2) as isize).max(1)
    }

    fn set_tab(&mut self, tab: usize) {
        self.tab = tab;
        self.detail_scroll = 0;
    }

    /// Moves the album selection by `delta`, clamped to the list.
    fn move_selection(&mut self, delta: isize) {
        let len = self.bucket(Verdict::ALL[self.tab]).len();
        if len == 0 {
            return;
        }
        let list = &mut self.lists[self.tab];
        let cur = list.selected().unwrap_or(0) as isize;
        list.select(Some(
            cur.saturating_add(delta).clamp(0, len as isize - 1) as usize
        ));
        self.detail_scroll = 0;
    }
}

/// Copies via the Windows clipboard or `wl-copy` on Wayland, otherwise asks
/// the terminal to do it with an OSC 52 escape sequence (also works over SSH
/// in most terminals).
fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    use std::io::Write;

    #[cfg(windows)]
    if clipboard_win::set_clipboard_string(text).is_ok() {
        return Ok(());
    }

    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::process::Command::new("wl-copy")
            .arg(text)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    {
        return Ok(());
    }
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    out.flush()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// Records a CTDB repair attempt's outcome in an album's result, replacing
/// the note of an earlier check in its reason.
fn apply_repair(
    a: &mut AlbumResult,
    outcome: crate::repair::Outcome,
    msg: String,
    entry: Option<crate::repair::CtdbMatch>,
) {
    let note = outcome.verdict_note();
    match a.repair_outcome.map(|o| o.verdict_note()) {
        Some(old) if a.reason.contains(old) => a.reason = a.reason.replacen(old, note, 1),
        _ if a.verdict == Verdict::RipErrors => a.reason = format!("{}; {note}", a.reason),
        _ => {}
    }
    if let Some(recheck) = outcome.recheck() {
        a.recheck = recheck;
    }
    // A repair that couldn't be tried (a failed download, say) leaves the
    // entry the check matched.
    if outcome != crate::repair::Outcome::Failed {
        a.ctdb_match = entry;
    }
    a.repair_outcome = Some(outcome);
    a.repair = Some(msg);
}

pub fn is_non_cd(a: &AlbumResult) -> bool {
    use crate::verify::Ineligible;
    a.verdict == Verdict::CannotCheck
        && matches!(
            a.cannot_check,
            Some(
                Ineligible::NotCdQuality { .. }
                    | Ineligible::LossyFormat
                    | Ineligible::UnsupportedFormat
            )
        )
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_padding() {
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }
}
