// SPDX-License-Identifier: GPL-3.0-or-later

//! Verifying one album against AccurateRip.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use serde::{Deserialize, Serialize};

use crate::crc::{Frame450Windows, OffsetAccum, TrackCrc};
use crate::db::{self, Db, Entry, Pressing, TocLayout};
use crate::decode;
use crate::disc::{self, DiscId, SECTOR_FRAMES};
use crate::repair::{self, Outcome};
use crate::scan::AlbumJob;
use crate::slip::{Realign, RealignTrack, Slip, Twice};

#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub min_confidence: u32,
    pub use_tags: bool,
    pub offset_range: i64,
    pub max_candidates: usize,
    /// Ask CTDB for the data track of Enhanced CDs missing from AccurateRip.
    pub use_ctdb: bool,
    /// Check against CTDB first; ask AccurateRip only about albums that
    /// don't match it.
    pub ctdb_first: bool,
    /// Check against CTDB alone, never asking AccurateRip (implies
    /// `ctdb_first`).
    pub ctdb_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Verdict {
    Corrupted,
    RipErrors,
    Accurate,
    /// The disc isn't in the AccurateRip database.
    NotFound,
    CannotCheck,
}

impl Verdict {
    pub const ALL: [Verdict; 5] = [
        Verdict::Corrupted,
        Verdict::RipErrors,
        Verdict::Accurate,
        Verdict::NotFound,
        Verdict::CannotCheck,
    ];

    /// Position in [`Verdict::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Verdict::Corrupted => 0,
            Verdict::RipErrors => 1,
            Verdict::Accurate => 2,
            Verdict::NotFound => 3,
            Verdict::CannotCheck => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Verdict::Corrupted => "Tracks Corrupted",
            Verdict::RipErrors => "Ripping Errors",
            Verdict::Accurate => "Accurately Ripped",
            Verdict::NotFound => "Not Found",
            Verdict::CannotCheck => "Cannot Check",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackStatus {
    Accurate,
    /// Accurate according to a dBpoweramp `ACCURATERIPRESULT` tag.
    AccurateTag,
    /// The whole rip matches a CTDB entry (CTDB first, the default).
    AccurateCtdb,
    LowConfidence,
    Mismatch,
    NotInDb,
    Corrupted,
    Unchecked,
}

impl TrackStatus {
    pub fn label(self) -> &'static str {
        match self {
            TrackStatus::Accurate => "Accurate",
            TrackStatus::AccurateTag => "Accurate (tag)",
            TrackStatus::AccurateCtdb => "Accurate (CTDB)",
            TrackStatus::LowConfidence => "Low confidence",
            TrackStatus::Mismatch => "Mismatch",
            TrackStatus::NotInDb => "Not in DB",
            TrackStatus::Corrupted => "Corrupted",
            TrackStatus::Unchecked => "-",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackResult {
    pub number: u32,
    pub path: PathBuf,
    pub v1: Option<u32>,
    pub v2: Option<u32>,
    /// The matching DB checksum, or the most confident one on a mismatch.
    pub db_crc: Option<u32>,
    pub confidence: u32,
    pub offset: i64,
    pub status: TrackStatus,
    pub note: Option<String>,
    /// On a mismatch, the total AccurateRip confidence of the checksums the
    /// track disagrees with: how much evidence says the rip is wrong (`None`
    /// for older cache entries).
    #[serde(default)]
    pub disputed: Option<u32>,
    /// What CTDB says about the track, if the album was checked against
    /// its parity data and an entry gives track CRCs.
    #[serde(default)]
    pub ctdb: Option<crate::repair::CtdbTrack>,
    /// Why the track's file can't be checked (`note`, as a code).
    #[serde(default)]
    pub problem: Option<Ineligible>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumResult {
    pub title: String,
    /// The album tag, if the tracks have one.
    #[serde(default)]
    pub album: Option<String>,
    /// The album artist tag, if the tracks have one (`title` uses the track
    /// artist without it, which on a compilation is just one of many).
    #[serde(default)]
    pub album_artist: Option<String>,
    /// The track artist, if every track has the same one.
    #[serde(default)]
    pub artist: Option<String>,
    pub dir: PathBuf,
    pub verdict: Verdict,
    pub reason: String,
    pub disc_id: Option<String>,
    pub url: Option<String>,
    pub pressings: usize,
    pub tracks: Vec<TrackResult>,
    /// The result may change on a later run (database updates, corruption
    /// that might be a transient read error), so it must not be cached.
    pub recheck: bool,
    /// Loaded from the results cache rather than verified this run.
    #[serde(default)]
    pub cached: bool,
    /// MusicBrainz disc ID of the reconstructed TOC.
    #[serde(default)]
    pub mb_disc_id: Option<String>,
    /// A `MUSICBRAINZ_DISCID` tag that differs from `mb_disc_id`.
    #[serde(default)]
    pub mb_tag_mismatch: Option<String>,
    /// Set when the disc was identified as an Enhanced CD via CTDB.
    #[serde(default)]
    pub data_track: Option<String>,
    /// Hidden track one audio in a file of its own: not checked (neither
    /// database covers it), its length is the pregap before track 1.
    #[serde(default)]
    pub hidden_track: Option<PathBuf>,
    /// For albums with ripping errors: whether CTDB knows the disc and has
    /// repair data for it.
    #[serde(default)]
    pub ctdb_repair: Option<String>,
    /// CTDB has entries for this disc (so a parity check is possible).
    #[serde(default)]
    pub ctdb_known: bool,
    /// Result of the CTDB parity check, if one ran.
    #[serde(default)]
    pub repair_outcome: Option<crate::repair::Outcome>,
    /// The disc's TOC in CTDB's notation (real layout, as far as known).
    #[serde(default)]
    pub ctdb_toc: Option<String>,
    /// Outcome of a CTDB repair attempt.
    #[serde(default)]
    pub repair: Option<String>,
    /// Explanation of a ripping error, e.g. a sample slip.
    #[serde(default)]
    pub diagnosis: Option<String>,
    /// The sample slip the diagnosis describes, if it can be realigned.
    #[serde(default)]
    pub slip: Option<Slip>,
    /// Checked CTDB first (`--ctdb-first`).
    #[serde(default)]
    pub ctdb_first: bool,
    /// Checked against CTDB alone (`--ctdb-only`).
    #[serde(default)]
    pub ctdb_only: bool,
    /// Checked by decoding with `--no-ctdb`: no layout lookups or repair
    /// check, which a run with CTDB has to make up for.
    #[serde(default)]
    pub without_ctdb: bool,
    /// An `--ar-first` result that is CTDB's, as AccurateRip doesn't know
    /// the album (or couldn't be asked): no AccurateRip check to reuse.
    #[serde(default)]
    pub ar_unknown: bool,
    /// `--offset-range` of a check that decoded the album (`None` for older
    /// cache entries and albums that weren't decoded).
    #[serde(default)]
    pub offset_range: Option<i64>,
    /// Mismatched tracks to realign one by one, for sample slips that
    /// [`slip`](Self::slip) doesn't cover.
    #[serde(default)]
    pub realign: Option<Realign>,
    /// How sample slips were handled (see [`SLIPS_VERSION`]; 0 for older
    /// cache entries).
    #[serde(default)]
    pub slips_version: u32,
    /// Exact CTDB matches were weighed against the ends of the disc that
    /// CTDB's CRC32 leaves out (false for older cache entries).
    #[serde(default)]
    pub ctdb_edges: bool,
    /// The pressing offset the tracks were judged at against AccurateRip, in
    /// samples: positive when the rip's audio is later than the database's.
    #[serde(default)]
    pub ar_offset: Option<i64>,
    /// The CTDB entry the rip matches, or that its repair matches.
    #[serde(default)]
    pub ctdb_match: Option<crate::repair::CtdbMatch>,
    /// What the CTDB check found for each entry (`None` if no check ran to
    /// the end, or the outcome comes from realigning a sample slip).
    #[serde(default)]
    pub ctdb_entries: Option<Vec<crate::repair::EntryResult>>,
    /// Why the album can't be checked at all (`reason`, as a code). Such
    /// albums aren't cached.
    #[serde(default)]
    pub cannot_check: Option<Ineligible>,
    /// For a repairable album: the corrections, so `--repair` can write the
    /// copy later without working them out again. Never serialized with the
    /// result (reports and `--json` don't show it): the results cache keeps
    /// it beside the result (see `cache::Entry::plans`).
    #[serde(skip)]
    pub repair_plan: Option<crate::repair::RepairPlan>,
}

impl AlbumResult {
    /// The tracks AccurateRip finds don't match, as `(index, offset)`.
    pub fn mismatched(&self) -> Vec<(usize, i64)> {
        self.tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.status == TrackStatus::Mismatch)
            .map(|(k, t)| (k, t.offset))
            .collect()
    }

    pub fn musicbrainz_url(&self) -> Option<String> {
        self.mb_disc_id
            .as_ref()
            .map(|id| format!("https://musicbrainz.org/cdtoc/{id}"))
    }
}

/// The track artist all `tracks` share: none if any differs or is missing.
fn common_artist(tracks: &[crate::scan::TrackInfo]) -> Option<String> {
    let first = tracks.first()?.track_artist.clone()?;
    tracks
        .iter()
        .all(|t| t.track_artist.as_deref() == Some(first.as_str()))
        .then_some(first)
}

/// The result for a folder whose check panicked.
pub fn internal_error(
    dir: &Path,
    title: String,
    panic: &(dyn std::any::Any + Send),
) -> AlbumResult {
    let what = panic_message(panic);
    let job = AlbumJob {
        dir: dir.to_path_buf(),
        title,
        tracks: Vec::new(),
        hidden: None,
    };
    let mut result = blank_result(&job);
    result.reason = format!("Internal error: {what}");
    result.recheck = true;
    result
}

/// A caught panic's message, or "panic" if it has none.
pub fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("panic")
}

/// What an album's check is doing: each pass over its audio starts again
/// from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The first decode, for AccurateRip and CTDB at once.
    Check,
    /// AccurateRip checksums at other pressings' offsets.
    Offsets,
    /// Realigning a sample slip against CTDB.
    Realign,
    /// Checking against CTDB's repair data, or writing repaired copies.
    Repair,
}

impl Stage {
    /// What to show beside the progress, if anything.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Stage::Check => None,
            Stage::Offsets => Some("pressing offsets"),
            Stage::Realign => Some("realigning"),
            Stage::Repair => Some("repairing"),
        }
    }
}

pub type Progress<'a> = &'a mut dyn FnMut(Stage, f32);

/// A result with every track unchecked.
fn blank_result(job: &AlbumJob) -> AlbumResult {
    AlbumResult {
        title: job.title.clone(),
        album: job.tracks.iter().find_map(|t| t.album.clone()),
        album_artist: job.tracks.iter().find_map(|t| t.album_artist.clone()),
        artist: common_artist(&job.tracks),
        dir: job.dir.clone(),
        verdict: Verdict::CannotCheck,
        reason: String::new(),
        disc_id: None,
        url: None,
        pressings: 0,
        recheck: false,
        cached: false,
        mb_disc_id: None,
        mb_tag_mismatch: None,
        data_track: None,
        hidden_track: job.hidden.as_ref().map(|h| h.path.clone()),
        ctdb_repair: None,
        ctdb_known: false,
        repair_outcome: None,
        ctdb_toc: None,
        repair: None,
        diagnosis: None,
        slip: None,
        ctdb_first: false,
        ctdb_only: false,
        without_ctdb: false,
        ar_unknown: false,
        offset_range: None,
        realign: None,
        slips_version: SLIPS_VERSION,
        ctdb_edges: true,
        ar_offset: None,
        ctdb_match: None,
        ctdb_entries: None,
        cannot_check: None,
        repair_plan: None,
        tracks: job
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| TrackResult {
                number: t.number.unwrap_or(i as u32 + 1),
                path: t.path.clone(),
                v1: None,
                v2: None,
                db_crc: None,
                confidence: 0,
                offset: 0,
                status: TrackStatus::Unchecked,
                note: t.problem.as_ref().map(ToString::to_string),
                disputed: None,
                ctdb: None,
                problem: t.problem.clone(),
            })
            .collect(),
    }
}

/// Track lengths in sectors of an eligible album and its AccurateRip ID
/// (audio-only, or with a CD image's pregap); sets the disc IDs.
fn identify(job: &AlbumJob, result: &mut AlbumResult) -> (Vec<u32>, DiscId) {
    let sectors = track_sectors(job);
    let id = DiscId::with_pregap(&sectors, job.pregap());
    result.disc_id = Some(id.file_name());
    result.url = Some(id.url());
    set_mb_id(job, result, &sectors, job.pregap());
    (sectors, id)
}

/// Track lengths in sectors of an eligible album.
#[expect(
    clippy::unwrap_used,
    reason = "check_eligible rejects albums with a track of unknown length"
)]
fn track_sectors(job: &AlbumJob) -> Vec<u32> {
    job.tracks
        .iter()
        .map(|t| (t.frames.unwrap() / SECTOR_FRAMES) as u32)
        .collect()
}

/// The layout a CD image's CUE sheet or a hidden track's file gives: a
/// pregap before track 1.
fn image_layout(job: &AlbumJob) -> Option<TocLayout> {
    let start = job.pregap();
    (start > 0).then_some(TocLayout::Pregap { start })
}

/// Sets the MusicBrainz disc ID for track 1 at `start`, flagging a differing tag.
fn set_mb_id(job: &AlbumJob, result: &mut AlbumResult, sectors: &[u32], start: u32) {
    set_mb_disc_id(job, result, disc::musicbrainz_id(sectors, start));
}

/// Sets the MusicBrainz disc ID for the disc's real layout. An Enhanced CD's
/// trailing data track isn't part of its MusicBrainz ID (the lead-out is the
/// end of the audio session), so only a pregap or a leading data track
/// changes it.
fn set_mb_id_for_layout(
    job: &AlbumJob,
    result: &mut AlbumResult,
    sectors: &[u32],
    layout: TocLayout,
) {
    match layout {
        TocLayout::Pregap { start } => set_mb_id(job, result, sectors, start),
        TocLayout::DataFirst {
            audio_start,
            leadout,
        } => {
            let id = disc::musicbrainz_id_leading_data(sectors, audio_start, leadout);
            set_mb_disc_id(job, result, id);
        }
        TocLayout::DataLast { pregap, .. } if pregap > 0 => set_mb_id(job, result, sectors, pregap),
        TocLayout::DataLast { .. } => {}
    }
}

fn set_mb_disc_id(job: &AlbumJob, result: &mut AlbumResult, mb_id: String) {
    result.mb_tag_mismatch = job
        .tracks
        .iter()
        .filter_map(|t| t.mb_disc_id.as_ref())
        .find(|t| **t != mb_id)
        .cloned();
    result.mb_disc_id = Some(mb_id);
}

pub fn verify(job: &AlbumJob, db: &Db, opts: &Options, progress: Progress<'_>) -> AlbumResult {
    verify_with(job, db, opts, None, progress)
}

/// [`verify`], also feeding `ctdb` its first decode of the album.
pub fn verify_with(
    job: &AlbumJob,
    db: &Db,
    opts: &Options,
    ctdb: Option<&mut CtdbPrep>,
    progress: Progress<'_>,
) -> AlbumResult {
    let mut result = verify_with_inner(job, db, opts, ctdb, progress);
    incomplete_unless_found(job, &mut result);
    result
}

fn verify_with_inner(
    job: &AlbumJob,
    db: &Db,
    opts: &Options,
    mut ctdb: Option<&mut CtdbPrep>,
    progress: Progress<'_>,
) -> AlbumResult {
    let mut result = blank_result(job);
    if let Err(why) = check_eligible(job) {
        result.reason = why.to_string();
        result.cannot_check = Some(why);
        result.recheck = true;
        return result;
    }
    let (sectors, id) = identify(job, &mut result);

    if opts.use_tags {
        let tagged: Option<Vec<u32>> = job
            .tracks
            .iter()
            .map(|t| t.ar_result.as_deref().and_then(tag_confidence))
            .collect();
        // Tags below the threshold don't settle it: decode and check.
        let tagged = tagged.filter(|c| c.iter().all(|&c| c >= opts.min_confidence.max(1)));
        if let Some(confs) = tagged {
            for (t, c) in result.tracks.iter_mut().zip(confs) {
                t.status = TrackStatus::AccurateTag;
                t.confidence = c;
            }
            result.verdict = Verdict::Accurate;
            result.reason = "AccurateRipResult tags".into();
            return result;
        }
    }

    result.without_ctdb = !opts.use_ctdb;
    result.offset_range = Some(opts.offset_range);
    let bounds: Arc<[u64]> = std::iter::once(0)
        .chain(sectors.iter().scan(0u64, |acc, &s| {
            *acc += s as u64 * SECTOR_FRAMES;
            Some(*acc)
        }))
        .collect();

    let lookup = db.lookup(&id);
    let mut pressings = match &lookup {
        Ok(Some(p)) if !p.is_empty() => Some(p.clone()),
        _ => None,
    };

    // Pass 1: offset 0, MD5 verification and frame-450 windows. Once the
    // first tracks' windows are in, their likely pressing offsets get
    // checksums too, replaying the frames buffered until then, so that the
    // album usually needs no second decode.
    let mut acc0 = OffsetAccum::new(0, bounds.clone());
    let mut windows = Frame450Windows::new(opts.offset_range, &bounds);
    let mut early: Vec<OffsetAccum> = Vec::new();
    let mut buffer: Option<Vec<u32>> = pressings.as_ref().map(|_| Vec::new());
    let mut ready = 0;
    let total = bounds.last().copied().unwrap_or(0) as f32;
    let notes = decode::decode_album(&job.tracks, true, |pos, frames| {
        acc0.push(pos, frames);
        windows.push(pos, frames);
        if let Some(Ok(pass)) = ctdb.as_mut().and_then(|c| c.pass.as_mut()) {
            pass.push(frames);
        }
        for a in early.iter_mut() {
            a.push(pos, frames);
        }
        // The buffer is replayed from position 0, so it only holds a
        // gapless prefix; a track that decoded short ends the buffering.
        if buffer.as_ref().is_some_and(|b| b.len() as u64 != pos) {
            buffer = None;
        }
        if let (Some(buf), Some(p)) = (buffer.as_mut(), pressings.as_deref()) {
            buf.extend_from_slice(frames);
            let end = pos + frames.len() as u64;
            let before = ready;
            while ready < windows.tracks() && windows.end(ready) <= end {
                ready += 1;
            }
            let offsets = match ready > before {
                true => candidate_offsets(p, &windows, ready, opts.max_candidates),
                false => Vec::new(),
            };
            if !offsets.is_empty() || ready == windows.tracks() || buf.len() > EARLY_BUFFER {
                early = offsets
                    .into_iter()
                    .map(|o| {
                        let mut a = OffsetAccum::new(o, bounds.clone());
                        a.push(0, buf);
                        a
                    })
                    .collect();
                buffer = None;
            }
        }
        progress(Stage::Check, (pos + frames.len() as u64) as f32 / total);
    });
    if let Some(c) = ctdb {
        c.notes = Some(notes.clone());
    }
    let mut corrupted = vec![false; job.tracks.len()];
    for (k, note) in notes.into_iter().enumerate() {
        if let Some(note) = note {
            corrupted[k] = true;
            result.tracks[k].note = Some(note);
        }
    }

    let crc0 = acc0.finish();
    let n = crc0.len();
    // Matched well enough: a match below --min-confidence can be a few rips
    // made without the disc's data track or pregap, while its real layout
    // has many more.
    let min = opts.min_confidence.max(1);
    let well_matched_at_zero = |p: &[Pressing]| {
        crc0.iter()
            .enumerate()
            .all(|(k, c)| find_match(k, c, Some(p)).confidence >= min)
    };

    // Candidate IDs. AccurateRip's ID depends on the real TOC, which the
    // audio files don't fully reveal: a data track (Enhanced or mixed-mode
    // CD) or a pregap before track 1 that wasn't ripped. If the audio-only ID
    // is unknown or doesn't fully match, ask CTDB for the real layouts and
    // try those IDs too. An image's CUE sheet already gives the layout.
    let mut sets: Vec<(Option<LayoutMatch>, db::Pressings)> = Vec::new();
    if let Some(p) = pressings.take() {
        sets.push((None, p));
    }
    if opts.use_ctdb
        && image_layout(job).is_none()
        && !sets.first().is_some_and(|(_, p)| well_matched_at_zero(p))
    {
        sets.extend(
            find_layouts(db, &sectors)
                .into_iter()
                .map(|(m, p)| (Some(m), p)),
        );
    }

    // Checksums at every pressing offset that some candidate's frame-450
    // checksums point to. Pass 1 usually covered them; the rest take one
    // more decode.
    let mut offsets: Vec<i64> = Vec::new();
    for (_, p) in sets.iter().filter(|(_, p)| !well_matched_at_zero(p)) {
        for o in candidate_offsets(p, &windows, windows.tracks(), opts.max_candidates) {
            if !offsets.contains(&o) {
                offsets.push(o);
            }
        }
    }
    let mut crcs: Vec<(i64, Vec<TrackCrc>)> = vec![(0, crc0)];
    crcs.extend(
        early
            .iter()
            .filter(|a| offsets.contains(&a.offset))
            .map(|a| (a.offset, a.finish())),
    );
    let mut accs: Vec<OffsetAccum> = offsets
        .iter()
        .filter(|o| !early.iter().any(|a| a.offset == **o))
        .map(|&o| OffsetAccum::new(o, bounds.clone()))
        .collect();
    if !accs.is_empty() {
        progress(Stage::Offsets, 0.0);
        decode::decode_album(&job.tracks, false, |pos, frames| {
            for a in accs.iter_mut() {
                a.push(pos, frames);
            }
            progress(Stage::Offsets, (pos + frames.len() as u64) as f32 / total);
        });
        crcs.extend(accs.iter().map(|a| (a.offset, a.finish())));
    }

    // Each track's best match over all offsets, for one candidate ID.
    let evaluate = |p: Option<&[Pressing]>| -> Vec<(i64, TrackCrc, Match)> {
        (0..n)
            .map(|k| {
                let (o0, c0) = &crcs[0];
                let mut best = (*o0, c0[k], find_match(k, &c0[k], p));
                for (o, c) in &crcs[1..] {
                    let m = find_match(k, &c[k], p);
                    if m.confidence > best.2.confidence {
                        best = (*o, c[k], m);
                    }
                }
                best
            })
            .collect()
    };

    // Keep the ID with the most tracks matching well enough (see
    // `layout_score`); ties go to the audio-only ID.
    let mut chosen = None;
    let mut chosen_score = None;
    for (layout, p) in sets {
        let eval = evaluate(Some(&p));
        let score = layout_score(eval.iter().map(|b| b.2.confidence), min);
        if chosen_score.is_none_or(|s| score > s) {
            chosen_score = Some(score);
            chosen = Some((layout, p, eval));
        }
    }
    let mut data_first = false;
    let mut real_layout = image_layout(job);
    let best = match chosen {
        Some((layout, p, eval)) => {
            if let Some(m) = layout {
                real_layout = Some(m.layout);
                result.disc_id = Some(m.id.file_name());
                result.url = Some(m.id.url());
                result.data_track = Some(m.note);
                data_first = matches!(m.layout, TocLayout::DataFirst { .. });
                set_mb_id_for_layout(job, &mut result, &sectors, m.layout);
            }
            pressings = Some(p);
            eval
        }
        None => evaluate(None),
    };
    result.pressings = pressings.as_ref().map_or_default(|p| p.len());

    let set = |t: &mut TrackResult, k: usize, (offset, crc, m): (i64, TrackCrc, Match)| {
        t.v1 = Some(crc.v1);
        t.v2 = Some(crc.v2);
        t.offset = offset;
        t.db_crc = m.db_crc;
        t.confidence = m.confidence;
        t.status = if corrupted[k] {
            TrackStatus::Corrupted
        } else if pressings.is_none() || m.db_crc.is_none() {
            TrackStatus::NotInDb
        } else if m.confidence >= opts.min_confidence.max(1) {
            TrackStatus::Accurate
        } else if m.confidence > 0 {
            TrackStatus::LowConfidence
        } else {
            TrackStatus::Mismatch
        };
        t.disputed = (t.status == TrackStatus::Mismatch).then_some(m.disputed);
    };
    for (k, b) in best.into_iter().enumerate() {
        set(&mut result.tracks[k], k, b);
    }
    // Each track at its own best offset, which is what shows a sample slip.
    let mut per_track = result.tracks.clone();
    // A rip in one piece lines up with AccurateRip at one offset, so every
    // track is judged at the offset most of them match at: a track that
    // matches only somewhere else has gained or lost samples.
    if let Some(p) = pressings.as_deref() {
        let (o, c) = album_offset(&crcs, p);
        result.ar_offset = Some(*o);
        for k in 0..n {
            let m = find_match(k, &c[k], Some(p));
            set(&mut result.tracks[k], k, (*o, c[k], m));
        }
        // Not a track ripped as silence where a pressing has audio: that's
        // a mismatch (a read failure may leave zeros).
        let silence = |k: usize| c[k].v1 == 0 && c[k].v2 == 0;
        for k in other_pressings_only(p, c)
            .into_iter()
            .filter(|&k| !silence(k))
        {
            for t in [&mut result.tracks[k], &mut per_track[k]] {
                if t.status == TrackStatus::Mismatch {
                    t.status = TrackStatus::NotInDb;
                    t.db_crc = None;
                    t.disputed = None;
                }
            }
        }
    }

    // Every offset each track is known to line up at, and in which
    // pressing: a disc can be in AccurateRip as several pressings, and a
    // track's best match needn't be its neighbour's. A matching frame-450
    // checksum counts too: some entries have only that, and some
    // submissions' full checksums are at offsets that drift from track to
    // track.
    let matching: Vec<Vec<(usize, i64)>> = (0..n)
        .map(|k| {
            let ps = pressings.as_deref().map_or(&[][..], |p| &p[..]);
            let mut lineup = Vec::new();
            for (o, c) in &crcs {
                for (i, p) in ps.iter().enumerate() {
                    if let Some(e) = p.entries.get(k)
                        && e.crc != 0
                        && (e.crc == c[k].v1 || e.crc == c[k].v2)
                    {
                        lineup.push((i, *o));
                    }
                }
            }
            let range = windows.range();
            let all = windows.crc450_all(k);
            for (i, p) in ps.iter().enumerate() {
                let Some(e) = p.entries.get(k).filter(|e| e.crc450 != 0) else {
                    continue;
                };
                for (j, &c) in all.iter().enumerate() {
                    let at = (i, j as i64 - range);
                    if c == e.crc450 && !lineup.contains(&at) {
                        lineup.push(at);
                    }
                }
            }
            lineup
        })
        .collect();

    (result.verdict, result.reason) = match ar_verdict(
        &result.tracks,
        result.data_track.as_deref(),
        data_first,
        opts.min_confidence,
    ) {
        corrupted @ (Verdict::Corrupted, _) => corrupted,
        _ if let (None, Err(e)) = (&pressings, &lookup) => {
            (Verdict::CannotCheck, format!("{AR_LOOKUP_FAILED}: {e}"))
        }
        _ if pressings.as_ref().is_none_or(|p| p.is_empty()) => {
            (Verdict::NotFound, "Not in AccurateRip database".into())
        }
        verdict => verdict,
    };
    if matches!(result.verdict, Verdict::RipErrors | Verdict::Accurate)
        && let Some((diagnosis, slip)) = sample_slip(&per_track, &matching)
    {
        result.diagnosis = Some(diagnosis);
        result.slip = slip;
        if result.verdict == Verdict::RipErrors
            && !data_first
            && let Some(p) = pressings.as_deref()
        {
            result.realign = realign_plan(
                &result,
                &per_track,
                &matching,
                p,
                opts.min_confidence.max(1),
            );
        }
    }
    let toc = db::ctdb_toc(
        &disc::audio_offsets(&sectors),
        sectors.iter().sum(),
        real_layout,
    );
    result.ctdb_toc = Some(toc.clone());
    if (result.verdict == Verdict::RipErrors || result.slip.is_some()) && opts.use_ctdb {
        let note = match db::ctdb_repair_info(db, &toc) {
            Ok(Some((conf, parity))) => {
                result.ctdb_known = true;
                let data = if parity {
                    "with repair data"
                } else {
                    "no repair data"
                };
                format!("In CTDB (confidence {conf}), {data}")
            }
            Ok(None) => "Not in CTDB".into(),
            Err(e) => format!("{CTDB_LOOKUP_FAILED}: {e}"),
        };
        result.ctdb_repair = Some(note);
    }
    if result.diagnosis.is_some() {
        result.reason.push_str("; sample slip");
    }
    result.recheck = needs_recheck(&result);
    result
}

const CTDB_LOOKUP_FAILED: &str = "CTDB lookup failed";
/// Version of the sample slip handling: 1 compared offsets within
/// pressings, 2 realigns tracks one by one. Older results with a slip are
/// checked again.
const SLIPS_VERSION: u32 = 2;
pub const AR_LOOKUP_FAILED: &str = "AccurateRip lookup failed";
/// Note on an album AccurateRip finds errors in, but that matches a CTDB
/// entry too weak to trust (followed by its confidence).
const WEAK_CTDB_MATCH: &str =
    "matches only a CTDB entry, perhaps its own submission, with confidence";
const CTDB_MATCH: &str = "Accurate (matches CTDB, confidence ";
const AR_CONFIRMS: &str = "confirmed by AccurateRip";
const AR_CANNOT_CONFIRM: &str = "AccurateRip can't confirm it";

/// CTDB matches below this confidence are checked with AccurateRip: one
/// submission may be the rip's own. Like AccurateRip's `--min-confidence`,
/// but never below 2.
pub fn weak_ctdb_below(opts: &Options) -> u32 {
    opts.min_confidence.max(2)
}

/// Whether a CTDB-first result accepted a CTDB match too weak to trust alone
/// without asking AccurateRip, as versions before that check did.
fn unchecked_weak_ctdb(a: &AlbumResult, opts: &Options) -> bool {
    a.reason
        .strip_prefix(CTDB_MATCH)
        .and_then(|r| r.split(',').next())
        .and_then(|c| c.parse::<u32>().ok())
        .is_some_and(|c| c < weak_ctdb_below(opts))
        && !a.reason.contains(AR_CONFIRMS)
        && (!a.reason.contains(AR_CANNOT_CONFIRM)
            // Cached by versions that didn't retry a failed lookup.
            || a.reason
                .contains(&format!("{AR_CANNOT_CONFIRM}: {AR_LOOKUP_FAILED}")))
}
const NOT_IN_CTDB: &str = "; not in CTDB";

/// What an album AccurateRip finds errors in says once CTDB outvotes it.
const CTDB_OUTVOTES: &str = "AccurateRip outvoted:";

/// Settles an album AccurateRip finds errors in that matches CTDB exactly
/// (`ctdb`, the confidence and offset of the match, as
/// [`repair::exact_match`](crate::repair::exact_match) gives them) as accurate, if CTDB's
/// confidence is at least `weak_below` and greater than that of every
/// AccurateRip checksum a track disagrees with: a lone AccurateRip
/// submission with read errors of its own shouldn't outweigh several CTDB
/// submissions that agree with the rip. Every track AccurateRip doesn't
/// call accurate becomes accurate by CTDB, which vouches for the whole
/// disc; the reason keeps AccurateRip's side of the story. Not for sample
/// slips, which CTDB matches can't settle. Returns whether the verdict
/// changed.
pub fn ctdb_outvotes(album: &mut AlbumResult, ctdb: (u32, i64), weak_below: u32) -> bool {
    let (confidence, offset) = ctdb;
    let mismatched = || {
        album
            .tracks
            .iter()
            .filter(|t| t.status == TrackStatus::Mismatch)
    };
    let disputed = mismatched().map(|t| t.disputed).max().flatten();
    let Some(disputed) = disputed.filter(|_| mismatched().all(|t| t.disputed.is_some())) else {
        return false;
    };
    if album.verdict != Verdict::RipErrors
        || album.slip.is_some()
        || album.realign.is_some()
        || album.diagnosis.is_some()
        || confidence < weak_below
        || confidence <= disputed
    {
        return false;
    }
    let tracks: Vec<u32> = mismatched().map(|t| t.number).collect();
    let tracks = tracks
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let ar = album
        .reason
        .split(';')
        .next()
        .unwrap_or_default()
        .to_string();
    album.verdict = Verdict::Accurate;
    album.reason = format!(
        "{CTDB_MATCH}{confidence}, offset {offset:+}); {CTDB_OUTVOTES} {ar} \
         (track{} {tracks}, confidence {disputed})",
        if tracks.contains(',') { "s" } else { "" },
    );
    album.recheck = false;
    for t in &mut album.tracks {
        if matches!(
            t.status,
            TrackStatus::Mismatch | TrackStatus::NotInDb | TrackStatus::LowConfidence
        ) {
            t.status = TrackStatus::AccurateCtdb;
        }
    }
    true
}

/// Undoes [`ctdb_outvotes`], giving AccurateRip's verdict back.
pub fn undo_ctdb_outvote(album: &mut AlbumResult, min_confidence: u32) {
    if album.verdict != Verdict::Accurate || !album.reason.contains(CTDB_OUTVOTES) {
        return;
    }
    let data_first = album
        .data_track
        .as_deref()
        .is_some_and(|d| d.starts_with("Mixed-mode"));
    // AccurateRip's statuses, from what it found: only mismatches record
    // the confidence they disagree with.
    for t in &mut album.tracks {
        if t.status == TrackStatus::AccurateCtdb {
            t.status = if t.disputed.is_some() {
                TrackStatus::Mismatch
            } else if t.confidence > 0 {
                TrackStatus::LowConfidence
            } else {
                TrackStatus::NotInDb
            };
        }
    }
    (album.verdict, album.reason) = ar_verdict(
        &album.tracks,
        album.data_track.as_deref(),
        data_first,
        min_confidence,
    );
}

/// Whether a [`verify`] result may change on a later run of unchanged files:
/// albums missing from the database (or below the confidence threshold) may
/// be added, lookups may fail transiently and corruption may be a read error.
/// Accurate rips and ripping errors are final.
pub fn needs_recheck(result: &AlbumResult) -> bool {
    match result.verdict {
        Verdict::Accurate => false,
        Verdict::RipErrors => result
            .ctdb_repair
            .as_deref()
            .is_some_and(|n| n.starts_with(CTDB_LOOKUP_FAILED)),
        Verdict::Corrupted | Verdict::CannotCheck | Verdict::NotFound => true,
    }
}

/// Whether cached results still hold under the current options.
pub fn cached_valid(albums: &[AlbumResult], opts: &Options) -> bool {
    // Results from the other mode answer a different question.
    albums
        .iter()
        .all(|a| a.ctdb_first == opts.ctdb_first && a.ctdb_only == opts.ctdb_only)
        // Albums that can't be checked at all aren't final: rejecting one
        // takes no decoding, and newer versions accept more (a hidden
        // track's file, a data track in the track total) and may open more
        // files or read more of their parameters. Versions before this one
        // cached them.
        && albums.iter().all(|a| a.verdict != Verdict::CannotCheck)
        // Sample slips found before they could be repaired get another look.
        && albums.iter().all(|a| {
            !a.diagnosis
                .as_deref()
                .is_some_and(|d| d.contains("repair data can't fix"))
        })
        // So do those diagnosed or realigned by older versions.
        && albums.iter().all(|a| {
            a.slips_version >= SLIPS_VERSION
                || !a.diagnosis.as_deref().is_some_and(|d| d.starts_with("Sample slip"))
        })
        // Tracks judged at different offsets predate judging them all at one.
        && albums.iter().all(|a| {
            let mut offsets = a
                .tracks
                .iter()
                .filter(|t| t.status != TrackStatus::AccurateCtdb && t.v1.is_some())
                .map(|t| t.offset);
            offsets.next().is_none_or(|o| offsets.all(|p| p == o))
        })
        && !stale_ctdb_match(albums)
        // Exact CTDB matches of albums with ripping errors, from before
        // they could outvote AccurateRip.
        && albums.iter().all(|a| {
            !(a.verdict == Verdict::RipErrors
                && a.repair_outcome == Some(Outcome::Verified)
                && a.tracks
                    .iter()
                    .any(|t| t.status == TrackStatus::Mismatch && t.disputed.is_none()))
        })
        // Albums CTDB outvoted AccurateRip on before their tracks were
        // marked accurate too.
        && albums.iter().all(|a| {
            !(a.verdict == Verdict::Accurate
                && a.reason.contains(CTDB_OUTVOTES)
                && a.tracks.iter().any(|t| t.status == TrackStatus::Mismatch))
        })
        // Weak CTDB matches accepted without asking AccurateRip.
        && albums.iter().all(|a| !unchecked_weak_ctdb(a, opts))
        // A check without CTDB skipped layout lookups and the repair check.
        && albums.iter().all(|a| !(a.without_ctdb && opts.use_ctdb))
        // And one with it may have let CTDB decide an album AccurateRip
        // doesn't know.
        && albums.iter().all(|a| !(a.ar_unknown && !opts.use_ctdb))
        && albums
            .iter()
            .all(|a| a.offset_range.is_none_or(|r| r == opts.offset_range))
        && albums
            .iter()
            .flat_map(|a| &a.tracks)
            .all(|t| match t.status {
                TrackStatus::Accurate => t.confidence >= opts.min_confidence,
                TrackStatus::AccurateTag => {
                    opts.use_tags && t.confidence >= opts.min_confidence.max(1)
                }
                _ => true,
            })
}

/// Whether an album with ripping errors was let off by an exact CTDB match
/// before such matches were weighed against the ends of the disc that
/// CTDB doesn't check. In --ar-first mode that's the album itself; a
/// CTDB-first result shows it in the other mode's (`--ar-first`) results.
pub fn stale_ctdb_match(albums: &[AlbumResult]) -> bool {
    albums.iter().any(|a| {
        !a.ctdb_edges
            && a.verdict == Verdict::RipErrors
            && a.repair_outcome == Some(Outcome::Verified)
    })
}

/// The AccurateRip result for a CTDB-first check: `ar` if given, else a fresh
/// [`verify`].
fn accuraterip(
    job: &AlbumJob,
    db: &Db,
    opts: &Options,
    ar: Option<&AlbumResult>,
    progress: Progress<'_>,
) -> AlbumResult {
    let mut ar = match ar {
        Some(a) => a.clone(),
        None => verify(job, db, opts, progress),
    };
    ar.ctdb_first = true;
    ar
}

/// CTDB first (the default): checks the album against CTDB's parity data and asks
/// AccurateRip only about albums that don't match it, reusing `ar` (a
/// [`verify`] result) if given. `dest` is where repaired copies go
/// (`--repair`). Also returns the CTDB check's outcome and description, if
/// it ran. `prep`, from [`CtdbPrep::new`], saves a decode if it was fed one.
pub fn verify_ctdb_first(
    job: &AlbumJob,
    db: &Db,
    opts: &Options,
    dest: Option<&Path>,
    ar: Option<&AlbumResult>,
    prep: Option<CtdbPrep>,
    progress: Progress<'_>,
) -> (AlbumResult, Option<repair::Checked>) {
    let (mut result, checked) = verify_ctdb_first_inner(job, db, opts, dest, ar, prep, progress);
    incomplete_unless_found(job, &mut result);
    (result, checked)
}

fn verify_ctdb_first_inner(
    job: &AlbumJob,
    db: &Db,
    opts: &Options,
    dest: Option<&Path>,
    ar: Option<&AlbumResult>,
    prep: Option<CtdbPrep>,
    progress: Progress<'_>,
) -> (AlbumResult, Option<repair::Checked>) {
    let mut result = blank_result(job);
    result.ctdb_first = true;
    result.ctdb_only = opts.ctdb_only;
    if let Err(why) = check_eligible(job) {
        result.reason = why.to_string();
        result.cannot_check = Some(why);
        result.recheck = true;
        return (result, None);
    }
    let (sectors, _) = identify(job, &mut result);
    let prep = prep.unwrap_or_else(|| CtdbPrep::lookup(job, db));
    let layout = match prep.layout {
        Ok(Some(disc)) => disc.layout(),
        Ok(None) if opts.ctdb_only => {
            result.verdict = Verdict::NotFound;
            result.reason = "Not in CTDB".into();
            result.recheck = true;
            return (result, None);
        }
        Err(e) if opts.ctdb_only => {
            result.reason = format!("CTDB lookup failed: {e}");
            result.recheck = true;
            return (result, None);
        }
        // CTDB can't say: AccurateRip has the final word.
        Ok(None) => {
            let mut ar = accuraterip(job, db, opts, ar, progress);
            if !ar.reason.ends_with(NOT_IN_CTDB) {
                ar.reason.push_str(NOT_IN_CTDB);
            }
            return (ar, None);
        }
        Err(e) => {
            let mut ar = accuraterip(job, db, opts, ar, progress);
            ar.reason = format!("{}; CTDB lookup failed: {e}", ar.reason);
            ar.recheck = true;
            return (ar, None);
        }
    };
    let mut layout = layout;
    let mut toc = ctdb_toc(&sectors, layout);
    let mut analysis = match (prep.pass, prep.notes) {
        (Some(Ok(pass)), Some(notes)) => pass.finish(&notes, db),
        (Some(Err(e)), _) => Err(e),
        _ => repair::analyze(
            job,
            &toc,
            db,
            Some(other_layouts(job, &toc, weak_ctdb_below(opts))),
            &mut |f| progress(Stage::Check, f),
        ),
    };
    // The check compares the entries of every layout CTDB knows the disc
    // in: the entry that settles it tells the disc's layout (unless a weak
    // match is distrusted below, which takes the repair's).
    if let Some(chosen) = analysis.as_ref().ok().and_then(|a| a.toc())
        && chosen != toc
    {
        let offsets = disc::audio_offsets(&sectors);
        layout = db::layout_from_toc(chosen, &offsets, sectors.iter().sum());
        toc = chosen.to_string();
    }
    // A track whose FLAC MD5 doesn't match is Corrupted, as in --ar-first mode,
    // even if its audio matches CTDB: AccurateRip's check reports it.
    let Some((confidence, offset)) = analysis
        .as_ref()
        .ok()
        .filter(|a| !a.md5_mismatch)
        .and_then(|a| a.verified())
    else {
        let (mut outcome, mut msg, mut entry) = match &analysis {
            Ok(a) => repair::finish(job, a, dest, &[]),
            Err(e) => repair::failed(e),
        };
        // A repair that wasn't written is kept for --repair to write later.
        let mut plan = analysis
            .as_ref()
            .ok()
            .filter(|_| outcome == Outcome::Repairable)
            .and_then(repair::Analysis::repair_plan);
        if opts.ctdb_only {
            ctdb_only_verdict(&mut result, analysis.as_ref().ok(), outcome, &msg);
            let checked = (outcome, msg, entry);
            set_ctdb(&mut result, toc, &checked, analysis.as_ref().ok());
            result.repair_plan = plan;
            return (result, Some(checked));
        }
        // Not a clean CTDB match: let AccurateRip have its say.
        let mut ar = accuraterip(job, db, opts, ar, progress);
        let as_ripped = (outcome, msg.clone(), entry);
        // A sample slip is beyond the parity as ripped, but maybe not once
        // realigned.
        if outcome == Outcome::NotRepairable
            && let Some(slip) = ar.slip
        {
            (outcome, msg, entry) = crate::slip::run(job, &toc, db, slip, dest, &mut |f| {
                progress(Stage::Realign, f)
            });
            // A realigned repair is written in one go: no plan to keep.
            plan = None;
        }
        (outcome, msg, entry) = repair::with_realign(
            (outcome, msg, entry),
            job,
            &toc,
            db,
            ar.realign.as_ref(),
            dest,
            &mut |f| progress(Stage::Realign, f),
        );
        // The per-track counts are for the audio as ripped: not for an
        // outcome a realign gave.
        let checked = (outcome, msg.clone(), entry);
        let tracks = analysis.as_ref().ok().filter(|_| checked == as_ripped);
        set_ctdb(&mut ar, toc, &checked, tracks);
        ar.repair_plan = plan;
        if outcome == Outcome::Failed {
            ar.recheck = true;
        }
        match ar.verdict {
            Verdict::Accurate => {
                ar.reason.push_str("; differs from CTDB");
                // A slip between tracks, which CTDB can tell about.
                if ar.slip.is_some() {
                    ar.reason = format!("{}, {}", ar.reason, outcome.verdict_note());
                }
            }
            Verdict::RipErrors => {
                ar.reason = format!("{}; {}", ar.reason, outcome.verdict_note());
            }
            Verdict::Corrupted => {}
            Verdict::CannotCheck if outcome == Outcome::Failed => {}
            Verdict::CannotCheck | Verdict::NotFound => {
                ar.reason = format!(
                    "Doesn't match CTDB, {}; AccurateRip: {}",
                    outcome.verdict_note(),
                    ar.reason
                );
                ar.verdict = Verdict::RipErrors;
                ar.recheck = true;
            }
        }
        return (ar, Some((outcome, msg, entry)));
    };

    // An entry this weak may be this very rip, submitted by whoever ripped
    // it: it confirms nothing. AccurateRip has the final word if it knows
    // the album.
    let mut corroboration = String::new();
    if confidence < weak_ctdb_below(opts) {
        let mut ar = accuraterip(job, db, opts, ar, progress);
        corroboration = match ar.verdict {
            Verdict::Accurate => format!("; {AR_CONFIRMS}"),
            _ => format!("; {AR_CANNOT_CONFIRM}: {}", ar.reason),
        };
        // A failed lookup decides nothing: ask AccurateRip again next run.
        result.recheck = ar.verdict == Verdict::CannotCheck;
        if matches!(ar.verdict, Verdict::RipErrors | Verdict::Corrupted) {
            ar.reason = format!("{}; {WEAK_CTDB_MATCH} {confidence}", ar.reason);
            ar.ctdb_known = true;
            ar.ctdb_toc = Some(toc);
            // So a more confident entry can be repaired to.
            let (mut outcome, mut msg, mut entry) = match analysis.as_mut() {
                Ok(a) if ar.verdict == Verdict::RipErrors => {
                    a.distrust_below(weak_ctdb_below(opts));
                    // The repair may now go to another layout's entry.
                    if let Some(t) = a.toc() {
                        ar.ctdb_toc = Some(t.to_string());
                    }
                    repair::finish(job, a, dest, &[])
                }
                _ => (
                    Outcome::Verified,
                    String::new(),
                    Some(repair::CtdbMatch::new(confidence, offset)),
                ),
            };
            // Slipped, the rip may still be repairable to a confident entry
            // once realigned.
            let mut from_realign = false;
            if ar.verdict == Verdict::RipErrors
                && matches!(outcome, Outcome::Verified | Outcome::NotRepairable)
            {
                let toc = ar.ctdb_toc.clone().unwrap_or_default();
                let mut realigned = match ar.slip {
                    Some(slip) => crate::slip::run(job, &toc, db, slip, dest, &mut |f| {
                        progress(Stage::Realign, f)
                    }),
                    None => (Outcome::NotRepairable, String::new(), None),
                };
                realigned = repair::with_realign(
                    realigned,
                    job,
                    &toc,
                    db,
                    ar.realign.as_ref(),
                    dest,
                    &mut |f| progress(Stage::Realign, f),
                );
                if matches!(realigned.0, Outcome::Repairable | Outcome::Repaired) {
                    (outcome, msg, entry) = realigned;
                    from_realign = true;
                }
            }
            let msg = match outcome {
                Outcome::Verified => format!(
                    "Matches a CTDB entry with confidence {confidence} exactly, but \
                     AccurateRip disagrees: that entry is probably this rip's own \
                     submission, not a confirmation"
                ),
                _ => {
                    ar.reason = format!("{}; {}", ar.reason, outcome.verdict_note());
                    msg
                }
            };
            let toc = ar.ctdb_toc.take().unwrap_or_default();
            let checked = (outcome, msg, entry);
            // As above: the counts aren't for a realigned rip.
            let tracks = analysis.as_ref().ok().filter(|_| !from_realign);
            set_ctdb(&mut ar, toc, &checked, tracks);
            // With the weak match distrusted, the plan is the repair the
            // check settled on: kept for --repair, as above.
            if outcome == Outcome::Repairable {
                ar.repair_plan = tracks.and_then(repair::Analysis::repair_plan);
            }
            if let Some(recheck) = outcome.recheck().filter(|_| outcome != Outcome::Verified) {
                ar.recheck = recheck;
            }
            return (ar, Some(checked));
        }
    }

    // CTDB's CRC32 leaves out the ends of the disc, which AccurateRip checks
    // in the first and last tracks. If every track AccurateRip finds errors
    // in reaches into them, the match can't vouch for those tracks (a rip
    // with its last samples zeroed matches CTDB exactly): AccurateRip has
    // the final word.
    if let (Some(ar), Ok(a)) = (
        ar.filter(|a| a.verdict == Verdict::RipErrors),
        analysis.as_ref(),
    ) && !a.blind_tracks(&ar.mismatched()).is_empty()
    {
        let mut ar = accuraterip(job, db, opts, Some(ar), progress);
        let checked = repair::finish(job, a, dest, &ar.mismatched());
        ar.reason = format!("{}; {}", ar.reason, checked.0.verdict_note());
        set_ctdb(&mut ar, toc, &checked, Some(a));
        return (ar, Some(checked));
    }

    // An image's layout comes from its CUE sheet (or a hidden track's file):
    // `identify` covered it, unless CTDB knows more (a data track as well).
    if let Some(layout) = layout.filter(|l| image_layout(job) != Some(*l)) {
        let (id, note) = layout_id(&sectors, layout);
        result.disc_id = Some(id.file_name());
        result.url = Some(id.url());
        result.data_track = Some(note);
        set_mb_id_for_layout(job, &mut result, &sectors, layout);
    }
    for t in &mut result.tracks {
        t.status = TrackStatus::AccurateCtdb;
    }
    set_ctdb_tracks(&mut result, analysis.as_ref().ok());
    result.verdict = Verdict::Accurate;
    let entry = repair::CtdbMatch::new(confidence, offset);
    result.reason = format!(
        "{CTDB_MATCH}{confidence}, offset {:+}){corroboration}",
        entry.offset
    );
    result.ctdb_match = Some(entry);
    result.ctdb_known = true;
    result.ctdb_toc = Some(toc);
    result.repair_outcome = Some(Outcome::Verified);
    let msg = analysis.map(|a| a.summary()).unwrap_or_default();
    (result, Some((Outcome::Verified, msg, Some(entry))))
}

/// Gives `result` what the CTDB check of `toc` found (`checked`, and
/// `analysis` if it ran to the end): its outcome and description, the entry
/// matched, and what CTDB says about each track.
fn set_ctdb(
    result: &mut AlbumResult,
    toc: String,
    (outcome, msg, entry): &repair::Checked,
    analysis: Option<&repair::Analysis>,
) {
    result.ctdb_known = *outcome != Outcome::Failed;
    result.ctdb_toc = Some(toc);
    result.repair_outcome = Some(*outcome);
    result.repair = Some(msg.clone());
    result.ctdb_match = *entry;
    set_ctdb_tracks(result, analysis);
}

/// Gives the album what CTDB says about each entry, and each track what it
/// says about the track, from the CTDB check.
fn set_ctdb_tracks(result: &mut AlbumResult, analysis: Option<&repair::Analysis>) {
    result.ctdb_entries = analysis.map(repair::Analysis::entries);
    let Some(tracks) = analysis
        .map(repair::Analysis::tracks)
        .filter(|t| t.len() == result.tracks.len())
    else {
        return;
    };
    for (t, c) in result.tracks.iter_mut().zip(tracks) {
        t.ctdb = Some(c);
    }
}

/// Sets a `--ctdb-only` verdict for an album that isn't a clean CTDB match,
/// from its CTDB check (`analysis`, if it ran to the end) and its outcome
/// and message.
/// CTDB judges the whole disc, so only the tracks a repair would change are
/// marked.
fn ctdb_only_verdict(
    result: &mut AlbumResult,
    analysis: Option<&repair::Analysis>,
    outcome: Outcome,
    msg: &str,
) {
    (result.verdict, result.reason) = match outcome {
        // The audio matches CTDB, but a FLAC MD5 doesn't match it.
        Outcome::Verified => (
            Verdict::Corrupted,
            "FLAC MD5 mismatch (the audio matches CTDB)".into(),
        ),
        Outcome::Failed => {
            result.recheck = true;
            let why = msg.trim_start_matches("Repair check failed: ");
            (Verdict::CannotCheck, format!("CTDB check failed: {why}"))
        }
        // Not without AccurateRip's mismatches, which --ctdb-only doesn't have.
        Outcome::Repairable | Outcome::Repaired | Outcome::NotRepairable | Outcome::Blind => (
            Verdict::RipErrors,
            format!("Doesn't match CTDB; {}", outcome.verdict_note()),
        ),
    };
    let damaged = analysis.map(repair::Analysis::plan_tracks);
    for n in damaged.into_iter().flatten() {
        if let Some(t) = result.tracks.get_mut(n as usize - 1) {
            t.status = TrackStatus::Mismatch;
        }
    }
}

/// The CTDB half of an album's check, looked up before AccurateRip's decode
/// so that the same decode can feed CTDB's parity pass.
pub struct CtdbPrep {
    layout: Result<Option<CtdbDisc>>,
    pass: Option<Result<repair::Pass>>,
    /// The decode's notes on damaged tracks, once `pass` has been fed.
    notes: Option<Vec<Option<String>>>,
}

impl CtdbPrep {
    /// Looks the album up in CTDB, ready to be fed a decode if CTDB knows
    /// the disc. `None` for an album that can't be checked.
    pub fn new(job: &AlbumJob, db: &Db, opts: &Options) -> Option<CtdbPrep> {
        check_eligible(job).ok()?;
        let mut prep = CtdbPrep::lookup(job, db);
        if let Ok(Some(disc)) = &prep.layout {
            let toc = ctdb_toc(&track_sectors(job), disc.layout());
            let others = other_layouts(job, &toc, weak_ctdb_below(opts));
            prep.pass = Some(repair::Pass::new(job, &toc, db).map(|p| p.with_others(Some(others))));
        }
        Some(prep)
    }

    /// The lookup alone, for an eligible album.
    fn lookup(job: &AlbumJob, db: &Db) -> CtdbPrep {
        let sectors = track_sectors(job);
        let offsets = disc::audio_offsets(&sectors);
        let audio_end: u32 = sectors.iter().sum();
        CtdbPrep {
            layout: ctdb_layout(db, &offsets, audio_end, image_layout(job)),
            pass: None,
            notes: None,
        }
    }
}

/// CTDB's TOC for an album's tracks laid out as `layout`.
fn ctdb_toc(sectors: &[u32], layout: Option<TocLayout>) -> String {
    db::ctdb_toc(&disc::audio_offsets(sectors), sectors.iter().sum(), layout)
}

/// How CTDB knows a disc.
enum CtdbDisc {
    /// By the audio tracks alone.
    AudioOnly,
    /// With a layout the audio files don't reveal (data track, pregap).
    Layout(TocLayout),
}

impl CtdbDisc {
    fn layout(&self) -> Option<TocLayout> {
        match self {
            CtdbDisc::AudioOnly => None,
            CtdbDisc::Layout(layout) => Some(*layout),
        }
    }
}

/// The layouts CTDB may know `job` in besides `toc`, for its CTDB check to
/// compare their entries too; exact matches below `trust` don't settle it.
pub fn other_layouts(job: &AlbumJob, toc: &str, trust: u32) -> db::OtherLayouts {
    let sectors = track_sectors(job);
    db::OtherLayouts {
        offsets: disc::audio_offsets(&sectors),
        audio_end: sectors.iter().sum(),
        known: image_layout(job),
        toc: toc.to_string(),
        trust,
    }
}

/// How CTDB knows this disc, or `Ok(None)` if it doesn't. `known` is the
/// layout from an image's CUE sheet, which is the only one tried.
fn ctdb_layout(
    db: &Db,
    offsets: &[u32],
    audio_end: u32,
    known: Option<TocLayout>,
) -> Result<Option<CtdbDisc>> {
    if let Some(layout) = known {
        let toc = db::ctdb_toc(offsets, audio_end, Some(layout));
        return Ok(db::ctdb_repair_info(db, &toc)?.map(|_| CtdbDisc::Layout(layout)));
    }
    let plain = db::ctdb_toc(offsets, audio_end, None);
    let plain_confidence = db::ctdb_repair_info(db, &plain)?.map(|(c, _)| c);
    // CTDB can know a disc both ways: an Enhanced CD ripped with and without
    // its data track. The way most submissions know it wins.
    // Once CTDB knows the audio-only TOC, a failed lookup of the other
    // layouts only means there's nothing to compare it with.
    let known_plain = plain_confidence.is_some();
    let layouts = match db::ctdb_layouts(db, offsets, audio_end) {
        Ok(layouts) => layouts,
        Err(_) if known_plain => Vec::new(),
        Err(e) => return Err(e),
    };
    let Some(layout) = layouts.into_iter().next() else {
        return Ok(plain_confidence.map(|_| CtdbDisc::AudioOnly));
    };
    let toc = db::ctdb_toc(offsets, audio_end, Some(layout));
    let confidence = match db::ctdb_repair_info(db, &toc) {
        Ok(info) => info.map(|(c, _)| c),
        Err(_) if known_plain => None,
        Err(e) => return Err(e),
    };
    Ok(match (plain_confidence, confidence) {
        (Some(p), Some(c)) if c > p => Some(CtdbDisc::Layout(layout)),
        (Some(_), _) => Some(CtdbDisc::AudioOnly),
        (None, _) => Some(CtdbDisc::Layout(layout)),
    })
}

/// The tracks (indices) only pressings other than the rip's own have a
/// checksum for: with `crcs` the rip's checksums at the album's offset, the
/// rip's own pressings match more than half of the tracks AccurateRip has a
/// checksum for, and have none for these (a near-silent track some rippers
/// leave out). They're not in the database, rather than a mismatch against a
/// different pressing's audio. None if no pressing is clearly the rip's own:
/// a stray matching track doesn't make one.
fn other_pressings_only(pressings: &[Pressing], crcs: &[TrackCrc]) -> Vec<usize> {
    let has = |pr: &Pressing, k: usize| pr.entries.get(k).is_some_and(|e| e.crc != 0);
    let matched = |pr: &Pressing| {
        (0..crcs.len())
            .filter(|&k| has(pr, k) && [crcs[k].v1, crcs[k].v2].contains(&pr.entries[k].crc))
            .count()
    };
    let known = (0..crcs.len())
        .filter(|&k| pressings.iter().any(|pr| has(pr, k)))
        .count();
    let own: Vec<&Pressing> = pressings
        .iter()
        .filter(|pr| matched(pr) * 2 > known)
        .collect();
    if own.is_empty() {
        return Vec::new();
    }
    (0..crcs.len())
        .filter(|&k| !own.iter().any(|pr| has(pr, k)))
        .collect()
}

/// AccurateRip's verdict on an album from its tracks' statuses, once
/// AccurateRip knows the album: corrupted, ripping errors, accurate, or
/// can't check. `data_track` is the layout note (see [`LayoutMatch`]), and
/// on a `data_first` disc the last track can't be in AccurateRip.
fn ar_verdict(
    tracks: &[TrackResult],
    data_track: Option<&str>,
    data_first: bool,
    min_confidence: u32,
) -> (Verdict, String) {
    let count = |s: TrackStatus| tracks.iter().filter(|t| t.status == s).count();
    let n = tracks.len();
    // Digital silence can't be in AccurateRip: its checksums are 0, which
    // AccurateRip never stores (CUETools calls these silent tracks and leaves
    // them out). Such a track is only not in the database when no pressing
    // has a checksum for it: see `other_pressings_only`.
    let silent =
        |t: &TrackResult| t.status == TrackStatus::NotInDb && t.v1 == Some(0) && t.v2 == Some(0);
    let silent_tracks = tracks.iter().filter(|t| silent(t)).count();
    // Nor can the last track of a data-first disc, which is expected.
    let mixed_mode_last = data_first
        && tracks
            .last()
            .is_some_and(|t| t.status == TrackStatus::NotInDb && !silent(t));
    let unverifiable = silent_tracks + mixed_mode_last as usize;
    if count(TrackStatus::Corrupted) > 0 {
        (
            Verdict::Corrupted,
            format!("{} of {n} tracks corrupted", count(TrackStatus::Corrupted)),
        )
    } else if count(TrackStatus::Mismatch) > 0 {
        (
            Verdict::RipErrors,
            format!(
                "{} of {n} tracks do not match",
                count(TrackStatus::Mismatch)
            ),
        )
    } else if count(TrackStatus::Accurate) + unverifiable == n {
        let mut notes = Vec::new();
        if let Some(o) = tracks.iter().map(|t| t.offset).find(|&o| o != 0) {
            notes.push(format!("pressing offset {o:+}"));
        }
        match silent_tracks {
            0 => {}
            1 => notes.push("1 silent track".into()),
            k => notes.push(format!("{k} silent tracks")),
        }
        match (data_track, data_first) {
            (Some(_), true) => notes.push("mixed-mode CD; last track not in AccurateRip".into()),
            (Some(n), false) if n.starts_with("Enhanced") => notes.push("Enhanced CD".into()),
            (Some(_), false) => notes.push("track 1 pregap".into()),
            (None, _) => {}
        }
        let reason = match notes.is_empty() {
            true => "Accurate".to_string(),
            false => format!("Accurate ({})", notes.join("; ")),
        };
        (Verdict::Accurate, reason)
    } else {
        let low = count(TrackStatus::LowConfidence);
        let missing = count(TrackStatus::NotInDb);
        let mut parts = Vec::new();
        if low > 0 {
            parts.push(format!(
                "{low} of {n} tracks below confidence {min_confidence}"
            ));
        }
        if missing > 0 {
            parts.push(format!("{missing} of {n} tracks not in AccurateRip"));
        }
        let unchecked = n - count(TrackStatus::Accurate) - low - missing;
        if unchecked > 0 || parts.is_empty() {
            parts.push(format!("{unchecked} of {n} tracks not checked"));
        }
        (Verdict::CannotCheck, parts.join(", "))
    }
}

/// Looks up the data track of an Enhanced CD in CTDB and returns the first
/// resulting AccurateRip ID that the database knows.
struct LayoutMatch {
    layout: TocLayout,
    id: DiscId,
    note: String,
}

/// Looks up other layouts of this disc (data tracks, an unripped pregap) in
/// CTDB and returns those AccurateRip knows, with their pressings.
fn find_layouts(db: &Db, sectors: &[u32]) -> Vec<(LayoutMatch, db::Pressings)> {
    let offsets = disc::audio_offsets(sectors);
    let audio_end: u32 = sectors.iter().sum();
    let Ok(layouts) = db::ctdb_layouts(db, &offsets, audio_end) else {
        return Vec::new();
    };
    layouts
        .into_iter()
        .take(5)
        .filter_map(|layout| {
            let (id, note) = layout_id(sectors, layout);
            let mut pressings = db.lookup(&id).ok().flatten().filter(|p| !p.is_empty())?;
            if matches!(layout, TocLayout::DataFirst { .. }) {
                pressings = Arc::new(shift_out_data_track(&pressings));
            }
            Some((LayoutMatch { layout, id, note }, pressings))
        })
        .collect()
}

/// The AccurateRip ID of our audio tracks laid out as `layout`, with a note
/// describing the layout.
fn layout_id(sectors: &[u32], layout: TocLayout) -> (DiscId, String) {
    match layout {
        TocLayout::DataLast {
            pregap,
            start,
            leadout,
        } => (
            DiscId::with_data_track(sectors, pregap, start, leadout),
            format!(
                "Enhanced CD: data track at sector {start}, {} sectors long{} (from CTDB)",
                leadout - start,
                match pregap {
                    0 => String::new(),
                    p => format!("; track 1 at sector {p}"),
                }
            ),
        ),
        TocLayout::DataFirst {
            audio_start,
            leadout,
        } => (
            DiscId::with_leading_data_track(sectors, audio_start, leadout),
            format!(
                "Mixed-mode CD: data track 1, {audio_start} sectors long (from CTDB); \
                         AccurateRip has no entry for the last track"
            ),
        ),
        TocLayout::Pregap { start } => (
            DiscId::with_pregap(sectors, start),
            format!("Track 1 starts at sector {start}; the pregap isn't in the rip (from CTDB)"),
        ),
    }
}

/// On discs that start with a data track, AccurateRip's entries are numbered
/// by disc track: entry 1 is the data track and the last audio track has
/// none. Re-index so entry `k` belongs to audio track `k`, with an empty
/// (unverifiable) entry for the last one.
fn shift_out_data_track(pressings: &[Pressing]) -> Vec<Pressing> {
    pressings
        .iter()
        .map(|p| Pressing {
            entries: p
                .entries
                .iter()
                .skip(1)
                .copied()
                .chain(std::iter::once(Entry {
                    confidence: 0,
                    crc: 0,
                    crc450: 0,
                }))
                .collect(),
        })
        .collect()
}

/// How well a disc ID's pressings match the rip, from each track's
/// confidence: the tracks matching with at least `min`, then those matching
/// at all, then the confidence in all. An ID only a few rips made without the
/// disc's data track or pregap may match every track once; the real one may
/// match all but a damaged track many times, and should win.
fn layout_score(confidences: impl Iterator<Item = u32>, min: u32) -> (usize, usize, u32) {
    confidences.fold((0, 0, 0), |(good, any, sum), c| {
        (good + (c >= min) as usize, any + (c > 0) as usize, sum + c)
    })
}

/// The checksums (of `crcs`, one per offset) that match `pressings` on the
/// most tracks, then with the most confidence; the earliest on a tie.
fn album_offset<'a>(
    crcs: &'a [(i64, Vec<TrackCrc>)],
    pressings: &[Pressing],
) -> &'a (i64, Vec<TrackCrc>) {
    let score = |c: &[TrackCrc]| {
        let ms = c
            .iter()
            .enumerate()
            .map(|(k, c)| find_match(k, c, Some(pressings)).confidence);
        ms.fold((0, 0), |(n, sum), conf| {
            (n + (conf > 0) as usize, sum + conf)
        })
    };
    let mut best = &crcs[0];
    let mut best_score = score(&best.1);
    for e in &crcs[1..] {
        let s = score(&e.1);
        if s > best_score {
            (best, best_score) = (e, s);
        }
    }
    best
}

/// Where in the album a track lines up with AccurateRip: all of an
/// accurate track, or the 588 samples at 0:06 (frame 450) of one that
/// doesn't match as a whole.
struct Anchor<'a> {
    k: usize,
    number: u32,
    whole: bool,
    /// Every (pressing, offset) it lines up at.
    lineup: &'a [(usize, i64)],
}

/// How far apart two anchors line up: offsets `(from, to)` at which they
/// line up in the same pressing (equal if they join up). Pressings differ
/// by whole offsets, so every pressing both line up in should put them the
/// same distance apart, but a block of AccurateRip's response can hold
/// checksums of more than one pressing, so some say otherwise. The distance
/// most pressings agree on wins, then no distance, then the shortest. Only
/// if the two share no pressing is every pair of offsets compared. The
/// offsets are given in pressing `prefer` if it has them, so that a chain
/// of slips reads in one pressing's terms.
fn gap(p: &Anchor, q: &Anchor, prefer: Option<usize>) -> Option<(i64, i64, Option<usize>)> {
    // (distance, pressing, from, to) for each pair in the same pressing.
    let mut pairs: Vec<(i64, usize, i64, i64)> = Vec::new();
    for &(i, from) in p.lineup {
        for &(j, to) in q.lineup {
            if i == j {
                pairs.push((to - from, i, from, to));
            }
        }
    }
    if pairs.is_empty() {
        let mut best: Option<(i64, i64)> = None;
        let key = |(f, t): (i64, i64)| ((t - f).abs(), f.abs());
        for &(_, from) in p.lineup {
            for &(_, to) in q.lineup {
                if best.is_none_or(|b| key((from, to)) < key(b)) {
                    best = Some((from, to));
                }
            }
        }
        return best.map(|(f, t)| (f, t, None));
    }
    pairs.sort_unstable();
    pairs.dedup_by_key(|&mut (d, i, _, _)| (d, i));
    let votes = |d: i64| pairs.iter().filter(|x| x.0 == d).count();
    let (shift, _, _, _) = *pairs
        .iter()
        .max_by_key(|x| (votes(x.0), x.0 == 0, std::cmp::Reverse(x.0.abs())))?;
    pairs
        .iter()
        .filter(|x| x.0 == shift)
        .min_by_key(|x| (Some(x.1) != prefer, x.2.abs()))
        .map(|x| (x.2, x.3, Some(x.1)))
}

/// Where between two anchors, one after the other, the drive lost sync.
fn slip_place(p: &Anchor, q: &Anchor) -> String {
    match (p.whole, q.whole) {
        (true, true) if q.k == p.k + 1 => {
            format!("between tracks {} and {}", p.number, q.number)
        }
        (_, false) if q.k == p.k + 1 => format!("in the first 6 seconds of track {}", q.number),
        (false, _) if q.k == p.k + 1 => format!("in track {} after 0:06", p.number),
        (false, false) if q.k == p.k => unreachable!("one anchor per track"),
        _ => {
            let from = match p.whole {
                true => format!("the end of track {}", p.number),
                false => format!("0:06 into track {}", p.number),
            };
            let to = match q.whole {
                true => format!("the start of track {}", q.number),
                false => format!("0:06 into track {}", q.number),
            };
            format!("between {from} and {to}")
        }
    }
}

/// Where the tracks line up with AccurateRip: accurate ones as a whole,
/// mismatched ones at 0:06 if they do (see [`sample_slip`]).
fn anchors<'a>(tracks: &[TrackResult], matching: &'a [Vec<(usize, i64)>]) -> Vec<Anchor<'a>> {
    let mut anchors = Vec::new();
    for (k, t) in tracks.iter().enumerate() {
        let lineup = &matching[k][..];
        let whole = match t.status {
            TrackStatus::Accurate => true,
            TrackStatus::Mismatch => false,
            _ => continue,
        };
        if lineup.is_empty() {
            continue;
        }
        anchors.push(Anchor {
            k,
            number: t.number,
            whole,
            lineup,
        });
    }
    anchors
}

/// Each mismatched track's shift at 0:06 from the nearest accurate track,
/// if it lines up there.
fn shifts_at_450(tracks: &[TrackResult], matching: &[Vec<(usize, i64)>]) -> Vec<Option<i64>> {
    let anchors = anchors(tracks, matching);
    let mut out = vec![None; tracks.len()];
    for (i, m) in anchors.iter().enumerate().filter(|(_, a)| !a.whole) {
        let before = anchors[..i].iter().rev().find(|a| a.whole);
        let after = anchors[i + 1..].iter().find(|a| a.whole);
        out[m.k] = match (before, after) {
            (Some(b), _) => gap(b, m, None).map(|(from, to, _)| to - from),
            (None, Some(a)) => gap(m, a, None).map(|(from, to, _)| from - to),
            (None, None) => None,
        };
    }
    out
}

/// The mismatched tracks of a rip AccurateRip sees sample slips in, to
/// realign one by one (see [`crate::slip::realign`]), if any line up at
/// 0:06 at a shift that suggests where to look.
fn realign_plan(
    result: &AlbumResult,
    per_track: &[TrackResult],
    matching: &[Vec<(usize, i64)>],
    pressings: &[Pressing],
    min_confidence: u32,
) -> Option<Realign> {
    let at450 = shifts_at_450(per_track, matching);
    let mut shifts: Vec<i64> = at450
        .iter()
        .flatten()
        .filter(|&&s| s != 0)
        .flat_map(|&s| [s, -s])
        .collect();
    shifts.sort_by_key(|s| (s.abs(), *s));
    shifts.dedup();
    shifts.truncate(MAX_REALIGN_SHIFTS);
    let tracks: Vec<RealignTrack> = result
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.status == TrackStatus::Mismatch)
        .map(|(k, _)| RealignTrack {
            track: k,
            at450: at450[k],
            crcs: pressings
                .iter()
                .filter_map(|p| p.entries.get(k))
                .filter(|e| e.crc != 0 && e.confidence as u32 >= min_confidence)
                .map(|e| e.crc)
                .collect(),
        })
        .collect();
    (!shifts.is_empty() && !tracks.is_empty()).then(|| Realign {
        offset: result.tracks.first().map_or(0, |t| t.offset),
        shifts,
        tracks,
    })
}

/// Most shifts tried when realigning tracks one by one: each costs a pass
/// over every mismatched track.
const MAX_REALIGN_SHIFTS: usize = 6;

/// A drive that loses sync drops or repeats samples, shifting all the audio
/// after that point: what lines up with AccurateRip before it does so at a
/// different offset after it. Accurate tracks line up as a whole; a track
/// that doesn't may still line up at 0:06, by its frame-450 checksum, which
/// shows where in the album the offset changes (`matching[k]` being every
/// pressing and offset track `k` lines up at, as a whole or at 0:06). As
/// ripped that's beyond CTDB's parity; realigned it may not be (see
/// [`crate::slip`]). Accurate tracks in a row lining up at different offsets
/// means the drive lost sync where they meet (or in silence there), which
/// AccurateRip can't see but CTDB can. Returns the diagnosis and the slip to
/// realign, if the drive lost sync once between two accurate tracks, or
/// twice around a track lining up in between at 0:06 (as a track ripped on
/// its own at a different offset does).
fn sample_slip(
    tracks: &[TrackResult],
    matching: &[Vec<(usize, i64)>],
) -> Option<(String, Option<Slip>)> {
    let anchors = anchors(tracks, matching);

    let mut notes = Vec::new();
    // The anchors (indices) each slip is right after.
    let mut slips = Vec::new();
    let mut pressing = None;
    for (i, pq) in anchors.windows(2).enumerate() {
        let [p, q] = pq else { unreachable!() };
        let Some((from, to, used)) = gap(p, q, pressing).filter(|(f, t, _)| f != t) else {
            continue;
        };
        pressing = used;
        let shift = to - from;
        notes.push(format!(
            "{} {} samples {} ({from:+} to {to:+})",
            if shift < 0 { "dropped" } else { "repeated" },
            shift.abs(),
            slip_place(p, q),
        ));
        slips.push(i);
    }
    if notes.is_empty() {
        return None;
    }
    // The accurate tracks either side, and how far apart they line up.
    let around = |first: usize, last: usize| {
        let before = anchors[..=first].iter().rev().find(|a| a.whole)?;
        let after = anchors[last + 1..].iter().find(|a| a.whole)?;
        let (from, to, _) = gap(before, after, None)?;
        Some((before, after, to - from))
    };
    let slip = match slips[..] {
        [i] => around(i, i).and_then(|(b, a, shift)| {
            (shift != 0).then_some(Slip {
                first: b.k + 1,
                last: a.k - 1,
                shift,
                twice: None,
            })
        }),
        [i, j] if j == i + 1 && !anchors[j].whole => around(i, j).and_then(|(b, a, shift)| {
            let m = &anchors[j];
            let (from, to, _) = gap(b, m, None)?;
            (to != from && to - from != shift).then_some(Slip {
                first: b.k + 1,
                last: a.k - 1,
                shift,
                twice: Some(Twice {
                    track: m.k,
                    shift: to - from,
                }),
            })
        }),
        _ => None,
    };
    let bad: Vec<String> = tracks
        .iter()
        .filter(|t| t.status == TrackStatus::Mismatch)
        .map(|t| t.number.to_string())
        .collect();
    let advice = match &bad[..] {
        [] => "the tracks are accurate, but they don't join up".to_string(),
        [one] => format!("unless CTDB can repair it, re-rip track {one}"),
        _ => format!(
            "unless CTDB can repair them, re-rip tracks {}",
            bad.join(", ")
        ),
    };
    let times = match notes.len() {
        1 => "once".to_string(),
        2 => "twice".to_string(),
        n => format!("{n} times"),
    };
    Some((
        format!(
            "Sample slip: the drive lost sync {times}: {}; {advice}",
            notes.join("; ")
        ),
        slip,
    ))
}

/// Why an album can't be checked at all, found before any decoding or
/// lookup. Shown as `reason`, and in the JSON output as `cannot_check`: an
/// object whose `code` is the variant's name in snake case, with its fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Ineligible {
    LossyFormat,
    /// A lossless (or unknown) format cdverify can't decode, by its
    /// extension (see [`crate::scan::audio_kind`]).
    UnsupportedFormat,
    /// A file that couldn't be opened, with the decoder's error.
    CannotDecode {
        error: String,
    },
    /// A CUE sheet (a file, or one in the audio's tags) doesn't fit the
    /// audio it describes.
    CueMisfit,
    /// Not 44.1 kHz/16-bit stereo; 0 for a parameter that couldn't be read.
    NotCdQuality {
        sample_rate: u32,
        bits: u32,
        channels: usize,
    },
    UnknownLength,
    NotWholeSectors,
    TrackTooShort,
    /// The track numbers aren't 1 to the number of tracks.
    TrackNumbers,
    /// Fewer tracks than the track total.
    Incomplete {
        tracks: u32,
        total: u32,
    },
    TooManyTracks,
    TooLong,
}

impl std::fmt::Display for Ineligible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ineligible::LossyFormat => f.write_str("lossy format"),
            Ineligible::UnsupportedFormat => f.write_str("unsupported format"),
            Ineligible::CannotDecode { error } => write!(f, "cannot decode: {error}"),
            Ineligible::CueMisfit => f.write_str("CUE sheet doesn't fit the audio"),
            Ineligible::NotCdQuality {
                sample_rate,
                bits,
                channels,
            } => write!(
                f,
                "Not CD quality ({sample_rate} Hz, {bits} bit, {channels} ch)"
            ),
            Ineligible::UnknownLength => f.write_str("Unknown track length"),
            Ineligible::NotWholeSectors => f.write_str("Track length is not whole CD sectors"),
            Ineligible::TrackTooShort => f.write_str("Track too short"),
            Ineligible::TrackNumbers => f.write_str("Incomplete album (track numbers not 1..n)"),
            Ineligible::Incomplete { tracks, total } => {
                write!(f, "Incomplete album ({tracks} of {total} tracks)")
            }
            Ineligible::TooManyTracks => f.write_str("More than 99 tracks"),
            Ineligible::TooLong => f.write_str("Longer than a CD can hold"),
        }
    }
}

/// Checks that an album can be verified at all (lossless CD audio, complete).
fn check_eligible(job: &AlbumJob) -> Result<(), Ineligible> {
    if let Some(problem) = job.tracks.iter().find_map(|t| t.problem.clone()) {
        return Err(problem);
    }
    for t in &job.tracks {
        if t.sample_rate != Some(44100) || t.bits != Some(16) || t.channels != Some(2) {
            return Err(Ineligible::NotCdQuality {
                sample_rate: t.sample_rate.unwrap_or(0),
                bits: t.bits.unwrap_or(0),
                channels: t.channels.unwrap_or(0),
            });
        }
        match t.frames {
            None => return Err(Ineligible::UnknownLength),
            Some(f) if f % SECTOR_FRAMES != 0 => return Err(Ineligible::NotWholeSectors),
            Some(f) if f < 5 * SECTOR_FRAMES => return Err(Ineligible::TrackTooShort),
            _ => {}
        }
    }
    let n = job.tracks.len() as u32;
    let numbers: Vec<Option<u32>> = job.tracks.iter().map(|t| t.number).collect();
    if numbers
        .iter()
        .enumerate()
        .any(|(i, &num)| num != Some(i as u32 + 1))
    {
        return Err(Ineligible::TrackNumbers);
    }
    // One track more than there are is what taggers make of an Enhanced
    // CD's data track: such an album is checked, and called incomplete
    // after all only if neither database knows it (see
    // [`incomplete_unless_found`]).
    if let Some(total) = job.tracks.iter().find_map(|t| t.total)
        && total != n
        && total != n + 1
    {
        return Err(Ineligible::Incomplete { tracks: n, total });
    }
    if n > 99 {
        return Err(Ineligible::TooManyTracks);
    }
    // Which also keeps the u32 sector arithmetic on TOCs from overflowing.
    let sectors = job
        .tracks
        .iter()
        .filter_map(|t| t.frames)
        .chain(job.tracks.first().and_then(|t| t.image_start))
        .chain(job.hidden.as_ref().and_then(|h| h.frames))
        .fold(0u64, |a, f| a.saturating_add(f / SECTOR_FRAMES));
    if sectors > MAX_CD_SECTORS {
        return Err(Ineligible::TooLong);
    }
    Ok(())
}

/// An album whose track total is one more than its tracks, which neither
/// database knows, is more likely missing its last track than an Enhanced
/// CD: it's reported as incomplete, as before.
fn incomplete_unless_found(job: &AlbumJob, result: &mut AlbumResult) {
    let n = job.tracks.len() as u32;
    if job.tracks.iter().find_map(|t| t.total) == Some(n + 1)
        && result.verdict == Verdict::NotFound
        && result.data_track.is_none()
    {
        let why = Ineligible::Incomplete {
            tracks: n,
            total: n + 1,
        };
        result.verdict = Verdict::CannotCheck;
        result.reason = why.to_string();
        result.cannot_check = Some(why);
    }
}

/// The most a CD's TOC can address: 100 minutes at 75 sectors a second.
const MAX_CD_SECTORS: u64 = 100 * 60 * 75;

/// Parses dBpoweramp's `ACCURATERIPRESULT`, e.g.
/// `AccurateRip: Accurate (confidence 12)   [ABCD1234]`, returning the confidence.
pub fn tag_confidence(tag: &str) -> Option<u32> {
    let lower = tag.to_ascii_lowercase();
    if lower.contains("not accurate") || lower.contains("inaccurate") {
        return None;
    }
    let rest = &lower[lower.find("accurate (confidence ")? + "accurate (confidence ".len()..];
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Match {
    pub confidence: u32,
    pub db_crc: Option<u32>,
    /// Total confidence of the checksums that don't match.
    pub disputed: u32,
}

fn find_match(k: usize, crc: &TrackCrc, pressings: Option<&[Pressing]>) -> Match {
    let mut confidence = 0;
    let mut disputed = 0;
    let mut matched = None;
    let mut top: Option<Entry> = None;
    for e in pressings
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.entries.get(k).copied())
    {
        if e.crc == 0 {
            continue;
        }
        if e.crc == crc.v1 || e.crc == crc.v2 {
            confidence += e.confidence as u32;
            matched = Some(e.crc);
        } else {
            disputed += e.confidence as u32;
            if top.is_none_or(|t| e.confidence > t.confidence) {
                top = Some(e);
            }
        }
    }
    Match {
        confidence,
        disputed,
        db_crc: matched.or(top.map(|e| e.crc)),
    }
}

/// Frames pass 1 buffers at most while waiting for likely pressing offsets
/// (8 MB, about 48 seconds). Track 1's frame-450 window ends 6 seconds in.
const EARLY_BUFFER: usize = 2 << 20;

/// Offsets (other than 0) at which the frame-450 checksum of one of the first
/// `tracks` tracks matches the database, most frequently matching first.
fn candidate_offsets(
    pressings: &[Pressing],
    w: &Frame450Windows,
    tracks: usize,
    max: usize,
) -> Vec<i64> {
    let range = w.range();
    let mut hits = vec![0u32; 2 * range as usize + 1];
    let ntracks = pressings
        .first()
        .map_or_default(|p| p.entries.len())
        .min(tracks);
    for k in 0..ntracks {
        let targets: Vec<u32> = pressings
            .iter()
            .filter_map(|p| p.entries.get(k))
            .map(|e| e.crc450)
            .filter(|&c| c != 0)
            .collect();
        if targets.is_empty() {
            continue;
        }
        for (i, c) in w.crc450_all(k).iter().enumerate() {
            if targets.contains(c) {
                hits[i] += 1;
            }
        }
    }
    let mut found: Vec<(u32, i64)> = hits
        .iter()
        .enumerate()
        .filter(|&(i, &h)| h > 0 && i as i64 != range)
        .map(|(i, &h)| (h, i as i64 - range))
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.abs().cmp(&b.1.abs())));
    found.into_iter().take(max).map(|(_, o)| o).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_an_album_cant_be_checked_read_as_before() {
        let quality = Ineligible::NotCdQuality {
            sample_rate: 96000,
            bits: 24,
            channels: 2,
        };
        assert_eq!(
            quality.to_string(),
            "Not CD quality (96000 Hz, 24 bit, 2 ch)"
        );
        assert_eq!(
            serde_json::to_value(&quality).unwrap(),
            serde_json::json!({"code": "not_cd_quality", "sample_rate": 96000, "bits": 24, "channels": 2})
        );
        let short = Ineligible::Incomplete {
            tracks: 9,
            total: 10,
        };
        assert_eq!(short.to_string(), "Incomplete album (9 of 10 tracks)");
        assert_eq!(
            serde_json::to_value(Ineligible::UnsupportedFormat).unwrap(),
            serde_json::json!({"code": "unsupported_format"})
        );
        let broken = Ineligible::CannotDecode {
            error: "bad header".into(),
        };
        assert_eq!(broken.to_string(), "cannot decode: bad header");
    }

    /// A track for [`ar_verdict`]: its status, AccurateRip checksums and
    /// offset.
    fn ar_track(status: TrackStatus, crc: u32, offset: i64) -> TrackResult {
        TrackResult {
            number: 0,
            path: PathBuf::new(),
            v1: Some(crc),
            v2: Some(crc),
            db_crc: None,
            confidence: 0,
            offset,
            status,
            note: None,
            disputed: None,
            ctdb: None,
            problem: None,
        }
    }

    #[test]
    fn tracks_only_other_pressings_know() {
        let crc = |k: u32| TrackCrc { v1: k, v2: k };
        let block = |crcs: &[u32]| Pressing {
            entries: crcs
                .iter()
                .map(|&crc| Entry {
                    confidence: 4,
                    crc,
                    crc450: 0,
                })
                .collect(),
        };
        // The rip (tracks 1..4) is pressing `own`, which has no checksum for
        // track 4; only another pressing has one, which the rip doesn't match.
        let rip = [crc(1), crc(2), crc(3), crc(9)];
        let own = block(&[1, 2, 3, 0]);
        let other = block(&[11, 12, 13, 14]);
        assert_eq!(other_pressings_only(&[other.clone(), own], &rip), vec![3]);
        // A rip matching another pressing on one stray track has no own
        // pressing: its mismatches stay mismatches.
        let stray = block(&[1, 0, 0, 0]);
        assert!(other_pressings_only(&[other, stray], &rip).is_empty());
    }

    #[test]
    fn layouts_are_scored_by_tracks_matching_well() {
        // Without the data track, one rip matching all 16 tracks; with it,
        // 31 rips matching all but a damaged track.
        let audio_only = layout_score([1; 16].into_iter(), 2);
        let real = layout_score([31; 15].into_iter().chain([0]), 2);
        assert!(real > audio_only);
        // Below the minimum on both, more tracks matching still counts.
        assert!(layout_score([1, 1].into_iter(), 2) > layout_score([1, 0].into_iter(), 2));
    }

    #[test]
    fn ar_verdicts() {
        use TrackStatus::*;
        let v = |t: &[TrackResult]| ar_verdict(t, None, false, 2);
        let ok = || ar_track(Accurate, 1, 0);
        assert_eq!(v(&[ok(), ok()]), (Verdict::Accurate, "Accurate".into()));
        assert_eq!(v(&[ok(), ar_track(Mismatch, 1, 0)]).0, Verdict::RipErrors);
        assert_eq!(
            v(&[ar_track(Mismatch, 1, 0), ar_track(Corrupted, 1, 0)]).0,
            Verdict::Corrupted
        );
        assert_eq!(
            v(&[ok(), ar_track(LowConfidence, 1, 0)]),
            (
                Verdict::CannotCheck,
                "1 of 2 tracks below confidence 2".into()
            )
        );
        assert_eq!(
            v(&[ar_track(Accurate, 1, 18)]).1,
            "Accurate (pressing offset +18)"
        );
        // A mixed-mode CD's last track can't be in AccurateRip.
        let mixed = [ok(), ar_track(NotInDb, 1, 0)];
        assert_eq!(
            ar_verdict(&mixed, Some("Mixed-mode CD"), true, 2).0,
            Verdict::Accurate
        );
        assert_eq!(
            v(&mixed),
            (
                Verdict::CannotCheck,
                "1 of 2 tracks not in AccurateRip".into()
            )
        );
        // Nor can silence.
        let silent = || ar_track(NotInDb, 0, 0);
        assert_eq!(
            v(&[ok(), silent(), silent()]),
            (Verdict::Accurate, "Accurate (2 silent tracks)".into())
        );
        assert_eq!(v(&[ok(), silent()]).1, "Accurate (1 silent track)");
        // A silent last track of a mixed-mode CD counts once: with another
        // track unchecked, the disc can't be called accurate.
        let low = || ar_track(LowConfidence, 1, 0);
        assert_eq!(
            ar_verdict(&[ok(), low(), silent()], Some("Mixed-mode CD"), true, 2).0,
            Verdict::CannotCheck
        );
    }

    /// Yung Lean's Unknown Death 2002: AccurateRip's one submission
    /// (confidence 1) disagrees on tracks 2 and 5 and lacks tracks 6-12;
    /// CTDB matches the whole rip with confidence 4.
    fn lone_bad_submission() -> AlbumResult {
        let job = AlbumJob {
            dir: PathBuf::new(),
            title: String::new(),
            tracks: Vec::new(),
            hidden: None,
        };
        let mut a = blank_result(&job);
        a.tracks = (1..=12)
            .map(|n| {
                let status = match n {
                    2 | 5 => TrackStatus::Mismatch,
                    6.. => TrackStatus::NotInDb,
                    _ => TrackStatus::Accurate,
                };
                let mut t = track(n, 0, status);
                t.v1 = Some(n);
                t.v2 = Some(n);
                t.disputed = (status == TrackStatus::Mismatch).then_some(1);
                t.confidence = (status == TrackStatus::Accurate) as u32;
                t
            })
            .collect();
        (a.verdict, a.reason) = ar_verdict(&a.tracks, None, false, 1);
        a.repair_outcome = Some(Outcome::Verified);
        a
    }

    #[test]
    fn confident_ctdb_match_outvotes_weak_accuraterip() {
        let mut a = lone_bad_submission();
        assert_eq!(a.verdict, Verdict::RipErrors);
        let before = a.reason.clone();
        assert!(ctdb_outvotes(&mut a, (4, 0), 2));
        assert_eq!(a.verdict, Verdict::Accurate);
        assert_eq!(
            a.reason,
            "Accurate (matches CTDB, confidence 4, offset +0); AccurateRip outvoted: \
             2 of 12 tracks do not match (tracks 2, 5, confidence 1)"
        );
        // CTDB vouches for every track; AccurateRip's own matches stay.
        let statuses: Vec<_> = a.tracks.iter().map(|t| t.status).collect();
        assert_eq!(statuses[0], TrackStatus::Accurate);
        assert!(
            statuses[1..2]
                .iter()
                .chain(&statuses[4..])
                .all(|&s| s == TrackStatus::AccurateCtdb)
        );
        // Marked by the first version of the rule: checked again.
        let mut old = a.clone();
        old.tracks[1].status = TrackStatus::Mismatch;
        let opts = Options {
            min_confidence: 1,
            use_tags: true,
            offset_range: 2939,
            max_candidates: 4,
            use_ctdb: true,
            ctdb_first: false,
            ctdb_only: false,
        };
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        assert!(!cached_valid(&[old], &opts));
        undo_ctdb_outvote(&mut a, 1);
        assert_eq!(a.verdict, Verdict::RipErrors);
        assert_eq!(a.reason, before);
        let restored: Vec<_> = a.tracks.iter().map(|t| t.status).collect();
        assert_eq!(
            restored,
            lone_bad_submission()
                .tracks
                .iter()
                .map(|t| t.status)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn ctdb_match_needs_more_confidence_than_accuraterip() {
        // As confident as AccurateRip's dissent: a tie isn't a win.
        let mut a = lone_bad_submission();
        a.tracks[4].disputed = Some(4);
        assert!(!ctdb_outvotes(&mut a, (4, 0), 2));
        assert_eq!(a.verdict, Verdict::RipErrors);
        // Too weak to trust, whatever AccurateRip says.
        let mut a = lone_bad_submission();
        assert!(!ctdb_outvotes(&mut a, (1, 0), 2));
        // Not without knowing AccurateRip's confidence (older cache entries).
        let mut a = lone_bad_submission();
        a.tracks[1].disputed = None;
        assert!(!ctdb_outvotes(&mut a, (4, 0), 2));
        // Nor for a sample slip.
        let mut a = lone_bad_submission();
        a.diagnosis = Some("Sample slip".into());
        assert!(!ctdb_outvotes(&mut a, (4, 0), 2));
        // Older cache entries are checked again to weigh them.
        let opts = Options {
            min_confidence: 1,
            use_tags: true,
            offset_range: 2939,
            max_candidates: 4,
            use_ctdb: true,
            ctdb_first: false,
            ctdb_only: false,
        };
        let mut a = lone_bad_submission();
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        a.tracks[1].disputed = None;
        assert!(!cached_valid(&[a], &opts));
    }

    #[test]
    fn find_match_totals_dissent() {
        let entry = |confidence, crc| crate::db::Entry {
            confidence,
            crc,
            crc450: 0,
        };
        let pressings = [
            Pressing {
                entries: vec![entry(3, 7)],
            },
            Pressing {
                entries: vec![entry(2, 8)],
            },
            Pressing {
                entries: vec![entry(0, 0)],
            },
        ];
        let crc = TrackCrc { v1: 9, v2: 9 };
        let m = find_match(0, &crc, Some(&pressings));
        assert_eq!((m.confidence, m.disputed, m.db_crc), (0, 5, Some(7)));
        let crc = TrackCrc { v1: 8, v2: 1 };
        let m = find_match(0, &crc, Some(&pressings));
        assert_eq!((m.confidence, m.disputed), (2, 3));
    }

    #[test]
    fn common_artist_needs_every_track_to_agree() {
        let track = |a: Option<&str>| crate::scan::TrackInfo {
            track_artist: a.map(String::from),
            ..Default::default()
        };
        let same = [
            track(Some("Dropkick Murphys")),
            track(Some("Dropkick Murphys")),
        ];
        assert_eq!(common_artist(&same).as_deref(), Some("Dropkick Murphys"));
        let split = [track(Some("Dropkick Murphys")), track(Some("The Business"))];
        assert_eq!(common_artist(&split), None);
        let untagged = [track(Some("Dropkick Murphys")), track(None)];
        assert_eq!(common_artist(&untagged), None);
        assert_eq!(common_artist(&[]), None);
    }

    fn track(number: u32, offset: i64, status: TrackStatus) -> TrackResult {
        TrackResult {
            number,
            path: PathBuf::new(),
            v1: None,
            v2: None,
            db_crc: None,
            confidence: 0,
            offset,
            status,
            note: None,
            disputed: None,
            ctdb: None,
            problem: None,
        }
    }

    /// Every track lining up in pressing 0 only, at its own offset if it's
    /// accurate.
    fn best_only(t: &[TrackResult]) -> Vec<Vec<(usize, i64)>> {
        t.iter()
            .map(|t| match t.status {
                TrackStatus::Mismatch => vec![],
                _ => vec![(0, t.offset)],
            })
            .collect()
    }

    #[test]
    fn detects_sample_slip() {
        use TrackStatus::*;
        let slip = [
            track(1, 48, Accurate),
            track(2, 0, Mismatch),
            track(3, 42, Accurate),
        ];
        let (d, s) = sample_slip(&slip, &best_only(&slip)).unwrap();
        assert!(d.contains("lost sync once"), "{d}");
        assert!(d.contains("re-rip track 2"), "{d}");
        assert_eq!(
            s,
            Some(Slip {
                first: 1,
                last: 1,
                shift: -6,
                twice: None,
            })
        );
        // Same offset on both sides: an ordinary ripping error, maybe repairable.
        let plain = [
            track(1, 42, Accurate),
            track(2, 0, Mismatch),
            track(3, 42, Accurate),
        ];
        assert_eq!(sample_slip(&plain, &best_only(&plain)), None);
        // Tracks 1 and 3 best match different pressings, but both match
        // pressing 1 at +42: the rip is in one piece.
        let both = vec![vec![(0, 48), (1, 42)], vec![], vec![(1, 42)]];
        assert_eq!(sample_slip(&slip, &both), None);
        // Two accurate tracks that don't join up.
        let boundary = [
            track(1, 48, Accurate),
            track(2, 48, Accurate),
            track(3, 42, Accurate),
        ];
        let (d, s) = sample_slip(&boundary, &best_only(&boundary)).unwrap();
        assert!(
            d.contains("dropped 6 samples between tracks 2 and 3 (+48 to +42)"),
            "{d}"
        );
        assert!(d.contains("don't join up"), "{d}");
        assert_eq!(
            s,
            Some(Slip {
                first: 2,
                last: 1,
                shift: -6,
                twice: None,
            })
        );
    }

    #[test]
    fn locates_slips_by_frame_450() {
        use TrackStatus::*;
        // Track 2 lines up at +30 at 0:06 between tracks at +36: the drive
        // slipped twice, and the accurate tracks either side say nothing.
        let tracks = [
            track(1, 36, Accurate),
            track(2, 0, Mismatch),
            track(3, 36, Accurate),
        ];
        let matching = vec![vec![(0, 36)], vec![(0, 30)], vec![(0, 36)]];
        let (d, s) = sample_slip(&tracks, &matching).unwrap();
        assert!(d.contains("lost sync twice"), "{d}");
        assert!(
            d.contains("dropped 6 samples in the first 6 seconds of track 2 (+36 to +30)"),
            "{d}"
        );
        assert!(
            d.contains("repeated 6 samples in track 2 after 0:06 (+30 to +36)"),
            "{d}"
        );
        assert_eq!(
            s,
            Some(Slip {
                first: 1,
                last: 1,
                shift: 0,
                twice: Some(Twice {
                    track: 1,
                    shift: -6
                }),
            })
        );
        // Twice, not cancelling out.
        let tracks = [
            track(1, 36, Accurate),
            track(2, 0, Mismatch),
            track(3, 40, Accurate),
        ];
        let matching = vec![vec![(0, 36)], vec![(0, 30)], vec![(0, 40)]];
        let (_, s) = sample_slip(&tracks, &matching).unwrap();
        assert_eq!(
            s,
            Some(Slip {
                first: 1,
                last: 1,
                shift: 4,
                twice: Some(Twice {
                    track: 1,
                    shift: -6
                }),
            })
        );
        // One slip, before 0:06 of track 2, realigns around track 2.
        let tracks = [
            track(1, 36, Accurate),
            track(2, 0, Mismatch),
            track(3, 0, Mismatch),
            track(4, 42, Accurate),
        ];
        let matching = vec![vec![(0, 36)], vec![(0, 42)], vec![], vec![(0, 42)]];
        let (d, s) = sample_slip(&tracks, &matching).unwrap();
        assert!(d.contains("lost sync once"), "{d}");
        assert!(d.contains("re-rip tracks 2, 3"), "{d}");
        assert_eq!(
            s,
            Some(Slip {
                first: 1,
                last: 2,
                shift: 6,
                twice: None,
            })
        );
        // A bad track lining up with its neighbours at 0:06: no slip.
        let matching = vec![vec![(0, 36)], vec![(0, 36)], vec![], vec![(0, 36)]];
        assert_eq!(sample_slip(&tracks, &matching), None);
    }

    #[test]
    fn compares_offsets_within_pressings() {
        use TrackStatus::*;
        // A real disc in AccurateRip as several pressings, whose track 3 was
        // ripped 48 samples off: at 0:06 it's 48 samples from where each
        // pressing has it. Blocks 2 and 4 also match tracks 2 and 4 as a
        // whole at +0, which is another pressing's offset. Comparing offsets
        // across pressings saw slips of 31 and 831 samples, and none of 48.
        let around = vec![
            (2, 0),
            (4, 0),
            (3, -91),
            (5, -91),
            (0, -862),
            (1, -862),
            (6, -879),
            (7, -879),
            (1, 0),
            (2, -91),
            (3, -879),
            (4, -1536),
        ];
        let middle = vec![(0, -814), (1, 48), (2, -43), (3, -831), (4, -1488)];
        let tracks = [
            track(1, 0, Accurate),
            track(2, -862, Accurate),
            track(3, 0, Mismatch),
            track(4, 0, Accurate),
        ];
        let matching = vec![around.clone(), around.clone(), middle, around];
        let (d, s) = sample_slip(&tracks, &matching).unwrap();
        assert!(
            d.contains("repeated 48 samples in the first 6 seconds of track 3 (+0 to +48)"),
            "{d}"
        );
        assert!(
            d.contains("dropped 48 samples in track 3 after 0:06 (+48 to +0)"),
            "{d}"
        );
        assert_eq!(
            s,
            Some(Slip {
                first: 2,
                last: 2,
                shift: 0,
                twice: Some(Twice {
                    track: 2,
                    shift: 48
                }),
            })
        );
    }

    #[test]
    fn plans_realigning_tracks_one_by_one() {
        use TrackStatus::*;
        // Tracks 2 and 4 line up 6 samples either side of the rest at 0:06;
        // track 5 nowhere.
        let tracks = [
            track(1, 36, Accurate),
            track(2, 36, Mismatch),
            track(3, 36, Accurate),
            track(4, 36, Mismatch),
            track(5, 36, Mismatch),
        ];
        let matching = vec![
            vec![(0, 36)],
            vec![(0, 30)],
            vec![(0, 36)],
            vec![(0, 42)],
            vec![],
        ];
        assert_eq!(
            shifts_at_450(&tracks, &matching),
            vec![None, Some(-6), None, Some(6), None]
        );
        let entry = |crc| crate::db::Entry {
            confidence: 5,
            crc,
            crc450: 0,
        };
        let pressings = [Pressing {
            entries: (1..=5).map(entry).collect(),
        }];
        let job = AlbumJob {
            dir: PathBuf::new(),
            title: String::new(),
            tracks: Vec::new(),
            hidden: None,
        };
        let mut result = blank_result(&job);
        result.tracks = tracks.to_vec();
        let plan = realign_plan(&result, &tracks, &matching, &pressings, 1).unwrap();
        assert_eq!(plan.offset, 36);
        assert_eq!(plan.shifts, vec![-6, 6]);
        let summary: Vec<_> = plan
            .tracks
            .iter()
            .map(|t| (t.track, t.at450, t.crcs.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, Some(-6), vec![2]),
                (3, Some(6), vec![4]),
                (4, None, vec![5])
            ]
        );
        // Too little confidence to go by.
        let plan = realign_plan(&result, &tracks, &matching, &pressings, 6).unwrap();
        assert!(plan.tracks.iter().all(|t| t.crcs.is_empty()));
        // Nothing lines up anywhere else: nothing to go by.
        let flat = vec![vec![(0, 36)], vec![(0, 36)], vec![(0, 36)], vec![], vec![]];
        assert_eq!(realign_plan(&result, &tracks, &flat, &pressings, 1), None);
    }

    #[test]
    fn rechecks_weak_ctdb_matches() {
        let opts = |min_confidence| Options {
            min_confidence,
            use_tags: true,
            offset_range: 2939,
            max_candidates: 4,
            use_ctdb: true,
            ctdb_first: true,
            ctdb_only: false,
        };
        let job = AlbumJob {
            dir: PathBuf::new(),
            title: String::new(),
            tracks: Vec::new(),
            hidden: None,
        };
        let mut a = blank_result(&job);
        a.reason = format!("{CTDB_MATCH}1, offset +0)");
        assert!(unchecked_weak_ctdb(&a, &opts(1)));
        a.reason = format!("{CTDB_MATCH}1, offset +0); {AR_CONFIRMS}");
        assert!(!unchecked_weak_ctdb(&a, &opts(1)));
        a.reason = format!("{CTDB_MATCH}1, offset +0); {AR_CANNOT_CONFIRM}: Not in AccurateRip");
        assert!(!unchecked_weak_ctdb(&a, &opts(1)));
        a.reason = format!("{CTDB_MATCH}1, offset +0); {AR_CANNOT_CONFIRM}: {AR_LOOKUP_FAILED}: x");
        assert!(unchecked_weak_ctdb(&a, &opts(1)));
        a.reason = format!("{CTDB_MATCH}2, offset +0)");
        assert!(!unchecked_weak_ctdb(&a, &opts(1)));
        assert!(unchecked_weak_ctdb(&a, &opts(3)));
    }

    #[test]
    fn cache_respects_ctdb_and_offset_range() {
        let opts = Options {
            min_confidence: 1,
            use_tags: true,
            offset_range: 2939,
            max_candidates: 4,
            use_ctdb: true,
            ctdb_first: false,
            ctdb_only: false,
        };
        let job = AlbumJob {
            dir: PathBuf::new(),
            title: String::new(),
            tracks: Vec::new(),
            hidden: None,
        };
        let mut a = blank_result(&job);
        // An album that couldn't be checked at all, as older versions
        // cached it: a newer one may accept it.
        a.reason = Ineligible::TrackNumbers.to_string();
        assert!(!cached_valid(std::slice::from_ref(&a), &opts));
        a.verdict = Verdict::Accurate;
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        a.without_ctdb = true;
        assert!(!cached_valid(std::slice::from_ref(&a), &opts));
        let no_ctdb = Options {
            use_ctdb: false,
            ..opts
        };
        assert!(cached_valid(std::slice::from_ref(&a), &no_ctdb));
        a.without_ctdb = false;
        a.ar_unknown = true;
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        assert!(!cached_valid(std::slice::from_ref(&a), &no_ctdb));
        a.ar_unknown = false;
        a.offset_range = Some(100);
        assert!(!cached_valid(std::slice::from_ref(&a), &opts));
        a.offset_range = Some(2939);
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        // A slip diagnosed comparing offsets across pressings.
        a.diagnosis = Some("Sample slip: the drive lost sync twice: …".into());
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        a.slips_version = 1;
        assert!(!cached_valid(std::slice::from_ref(&a), &opts));
        a.diagnosis = None;
        assert!(cached_valid(std::slice::from_ref(&a), &opts));
        let mut tag = track(1, 0, TrackStatus::AccurateTag);
        tag.confidence = 1;
        a.tracks = vec![tag];
        let strict = Options {
            min_confidence: 2,
            ..opts
        };
        assert!(!cached_valid(std::slice::from_ref(&a), &strict));
    }

    #[test]
    fn parses_ar_tag() {
        assert_eq!(
            tag_confidence("AccurateRip: Accurate (confidence 12)   [ABCD1234]"),
            Some(12)
        );
        assert_eq!(
            tag_confidence("AccurateRip: Not Accurate (confidence 3)"),
            None
        );
        assert_eq!(tag_confidence("AccurateRip: Inaccurate"), None);
        assert_eq!(tag_confidence("Not Present"), None);
    }
}
