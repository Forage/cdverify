// SPDX-License-Identifier: GPL-3.0-or-later
// Based on CUETools' CTDB verification and repair (C) 2008-2025 Gregory S. Chudov

//! Repairing rips with CTDB parity data.
//!
//! 1. Decode the album once, computing CTDB parity (see [`parity`]) and the
//!    CRC32 of every prefix near the edges of CTDB's CRC window and the
//!    tracks' starts.
//! 2. For each CTDB entry for the disc: find our offset from its syndrome.
//!    An exact match whose CRC32 agrees means the rip is already correct.
//! 3. Otherwise download the entry's parity file, work out the corrections
//!    and accept them only if the corrected CRC32 equals the entry's.
//! 4. Write corrected copies of the affected tracks to the output folder.
//!
//! Each track is also compared with the entries' track CRCs, so that what
//! CTDB says about it (as ripped, and once repaired) can be shown per track.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::crc::SKIP_FRAMES;
use crate::db::{self, CtdbEntry, Db};
use crate::decode;
use crate::disc::SECTOR_FRAMES;
use crate::flacout;
use crate::parity::{self, Fix, Geometry, MAX_NPAR, ParityEncoder};
use crate::scan::AlbumJob;

/// The CTDB entry a rip matches, or that its repair matches: the entry's
/// confidence, and the pressing offset at which the rip lines up with it, in
/// samples. The offset has AccurateRip's sign (see [`crate::crc::OffsetAccum`]):
/// positive when the rip's audio is later than the entry's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct CtdbMatch {
    pub confidence: u32,
    pub offset: i64,
}

impl CtdbMatch {
    /// From an offset as the parity search finds it, which has the opposite
    /// sign.
    pub fn new(confidence: u32, parity_offset: i64) -> CtdbMatch {
        CtdbMatch {
            confidence,
            offset: -parity_offset,
        }
    }
}
use crate::slip::{Realign, Slip};

/// What CTDB says about one track: how many of the disc's submissions have
/// the same audio for it (summed over the entries whose CRC32 for the track
/// matches the rip's, each at its own offset), and how many there are in
/// all; with a repair, the same once it's applied, and how many samples it
/// changes in the track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct CtdbTrack {
    pub confidence: u32,
    pub total: u32,
    pub repaired: Option<u32>,
    pub fixed: usize,
}

/// The corrections that turn a rip into a CTDB entry's audio, as worked out
/// by a check, so that writing the repaired copy later needn't decode the
/// album again to work them out (kept in the results cache only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct RepairPlan {
    pub confidence: u32,
    /// As the parity search finds it (not [`CtdbMatch`]'s sign).
    pub offset: i64,
    pub fixes: Vec<Fix>,
    /// CRC32 of the audio checked, up to each track boundary: writing the
    /// plan out checks the files still have it (empty in plans cached by
    /// older versions, which aren't written out but checked again).
    #[serde(default)]
    pub bound_crcs: Vec<u32>,
}

/// What checking a rip against CTDB's parity data found: the outcome, a
/// description for people, and the entry matched, if any.
pub type Checked = (Outcome, String, Option<CtdbMatch>);

/// What one CTDB entry says about the rip.
#[derive(Debug, Clone, Serialize)]
pub enum EntryStatus {
    /// The rip already matches this entry.
    Verified {
        confidence: u32,
        offset: i64,
        /// Frames of the rip `[a, b)` that the entry's CRC32 covers: CTDB
        /// checks nothing outside them.
        #[serde(skip)]
        window: (u64, u64),
    },
    /// The rip can be corrected to match this entry.
    Repairable {
        confidence: u32,
        offset: i64,
        samples: usize,
        tracks: Vec<u32>,
    },
    NotRepairable {
        confidence: u32,
        reason: Why,
    },
}

/// Why the rip can't be repaired to a CTDB entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The entry's parity data is laid out for another stride.
    DifferentStride,
    NoCrc,
    NoSyndrome,
    /// The rip doesn't line up with the entry at any offset.
    TooDifferent,
    /// Not looked at closely: a more confident entry settles the check.
    Outdone,
    NoRepairData,
    ParityTooShort,
    ParityMismatch,
    TooMuchDamage,
    CrcFails,
    /// The entry is repairable, but has fewer rips than
    /// [`MIN_REPAIR_CONFIDENCE`]. Only in [`EntryResult`].
    TooFewRips,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Why::DifferentStride => "different parity stride",
            Why::NoCrc => "CTDB's entry has no CRC32 to check against",
            Why::NoSyndrome => "no syndrome",
            Why::TooDifferent => "too different from this rip",
            Why::Outdone => "a more confident entry matches or repairs this rip",
            Why::NoRepairData => "differs, and CTDB has no repair data for it",
            Why::ParityTooShort => "parity file too short",
            Why::ParityMismatch => "parity file doesn't match its entry",
            Why::TooMuchDamage => "too much damage for the repair data",
            Why::CrcFails => "corrected audio fails CTDB's CRC check",
            Why::TooFewRips => "too few rips have that audio to trust",
        })
    }
}

/// What the CTDB check found for one entry, for the JSON output and the
/// report (see [`Analysis::entries`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct EntryResult {
    /// `verified` (the rip matches it exactly), `repairable` or
    /// `not_repairable`.
    pub status: EntryKind,
    pub confidence: u32,
    /// Where the rip lines up with the entry, as in [`CtdbMatch`].
    pub offset: Option<i64>,
    /// For a repairable entry: the samples and the tracks a repair changes.
    pub samples: Option<usize>,
    pub tracks: Option<Vec<u32>>,
    /// Why the rip isn't repaired to the entry.
    pub reason: Option<Why>,
    /// For an exact match: the frames at the start and the end of the disc
    /// that the entry's CRC32 leaves out, so it can't vouch for them.
    pub left_out: Option<(u64, u64)>,
    /// The check went by this entry: the rip's match, or its repair.
    pub settles: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Verified,
    Repairable,
    NotRepairable,
}

/// How [`Analysis::summary`] starts for an exact match, before its
/// confidence.
const EXACT_MATCH: &str = "Matches CTDB exactly (confidence ";

/// The least confidence of an entry a repair may go to: one rip's audio is
/// no better evidence than this rip's.
pub const MIN_REPAIR_CONFIDENCE: u32 = 2;

/// The confidence and offset of the exact match a [`Outcome::Verified`]
/// check's message describes.
pub fn exact_match(msg: &str) -> Option<(u32, i64)> {
    let (conf, rest) = msg.strip_prefix(EXACT_MATCH)?.split_once(", offset ")?;
    let offset = rest.split_once(')')?.0;
    Some((conf.parse().ok()?, offset.parse().ok()?))
}

/// The overall result of checking a rip against CTDB's parity data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub enum Outcome {
    /// Matches a CTDB entry exactly.
    Verified,
    Repairable,
    /// A repaired copy was written.
    Repaired,
    NotRepairable,
    Failed,
    /// Matches a CTDB entry exactly, but AccurateRip's mismatches lie in
    /// tracks that reach into the ends of the disc, which CTDB's CRC32
    /// doesn't cover: CTDB can neither confirm nor repair them.
    Blind,
}

impl Outcome {
    /// Short note for an album's verdict.
    pub fn verdict_note(self) -> &'static str {
        match self {
            Outcome::Verified => "but matches CTDB exactly",
            Outcome::Repairable => "repairable with CTDB",
            Outcome::Repaired => "repaired copy written",
            Outcome::NotRepairable => "not repairable with CTDB",
            Outcome::Failed => "CTDB check failed",
            Outcome::Blind => "matches CTDB, which doesn't check the ends of the disc",
        }
    }

    /// Whether the album should be checked again next run, if this outcome
    /// decides it: an exact CTDB match is final (until --rescan), like an
    /// accurate rip, and a failed check is worth retrying.
    pub fn recheck(self) -> Option<bool> {
        match self {
            Outcome::Verified => Some(false),
            Outcome::Failed => Some(true),
            Outcome::Repairable | Outcome::Repaired | Outcome::NotRepairable | Outcome::Blind => {
                None
            }
        }
    }
}

pub struct Analysis {
    pub statuses: Vec<EntryStatus>,
    /// The TOC each of `statuses`' entries is filed under in CTDB.
    entry_tocs: Vec<String>,
    /// The position in `statuses` of the entry `plan` repairs to.
    plan_index: Option<usize>,
    /// Some track's FLAC MD5 didn't match its audio.
    pub md5_mismatch: bool,
    /// The most confident repair, if any; see [`Analysis::plan`].
    plan: Option<(u32, i64, Vec<Fix>)>,
    bounds: Arc<[u64]>,
    /// CRC32 of the audio as checked up to each of `bounds` (see
    /// [`Analysis::range_crc`]), so a file that changes before it's
    /// repaired is caught.
    bound_crcs: Vec<u32>,
    /// Exact matches below this confidence don't count when a more
    /// confident entry can be repaired to: they may be this rip's own
    /// submission (see [`Analysis::distrust_below`]).
    distrust_below: u32,
    /// The entries that give track CRCs, for [`Analysis::tracks`].
    track_matches: Vec<TrackMatches>,
    /// Each TOC's total confidence, over all its entries.
    toc_totals: Vec<(String, u32)>,
    /// The TOCs some entry of which gives track CRCs (lined up with the
    /// rip or not).
    track_crc_tocs: Vec<String>,
}

/// Which tracks of the rip a CTDB entry's track CRCs match.
#[derive(Debug, Clone)]
struct TrackMatches {
    toc: String,
    confidence: u32,
    /// Per track: as ripped, and once the planned repair is made.
    ripped: Vec<bool>,
    repaired: Option<Vec<bool>>,
}

impl Analysis {
    /// Per track (empty if no entry gives track CRCs): the confidence of
    /// the entries whose CRC32 for it matches, as ripped and once repaired,
    /// out of the total, as CUETools shows them. Counted over the entries of
    /// the TOC that settles the check (see [`Analysis::toc`]), or of the one
    /// with the most confidence; once repaired only if the repair is made.
    pub fn tracks(&self) -> Vec<CtdbTrack> {
        let Some(toc) = self.toc().map(String::from).or_else(|| {
            self.toc_totals
                .iter()
                .max_by_key(|t| t.1)
                .map(|t| t.0.clone())
        }) else {
            return Vec::new();
        };
        // Another layout's track CRCs say nothing about this one's.
        if !self.track_crc_tocs.contains(&toc) {
            return Vec::new();
        }
        let n = self.bounds.len() - 1;
        // None of them may line up with the rip: then no track matches.
        let mine: Vec<&TrackMatches> = self.track_matches.iter().filter(|m| m.toc == toc).collect();
        let total = self
            .toc_totals
            .iter()
            .find(|t| t.0 == toc)
            .map_or(0, |t| t.1);
        let fixes = self
            .plan
            .as_ref()
            .filter(|_| self.repairable())
            .map(|p| &p.2[..]);
        let sum = |pick: &dyn Fn(&TrackMatches) -> bool| -> u32 {
            mine.iter().filter(|m| pick(m)).map(|m| m.confidence).sum()
        };
        (0..n)
            .map(|k| CtdbTrack {
                confidence: sum(&|m| m.ripped[k]),
                total,
                repaired: fixes.map(|_| sum(&|m| m.repaired.as_ref().is_some_and(|r| r[k]))),
                fixed: fixes.map_or(0, |f| {
                    f.iter()
                        .filter(|x| {
                            (self.bounds[k]..self.bounds[k + 1]).contains(&(x.word as u64 / 2))
                        })
                        .count()
                }),
            })
            .collect()
    }

    pub fn summary(&self) -> String {
        if let Some((confidence, offset)) = self.verified() {
            let offset = CtdbMatch::new(confidence, offset).offset;
            return format!(
                "{EXACT_MATCH}{confidence}, offset {offset:+}): the rip is \
                 correct for that version of the disc, so there's nothing to repair"
            );
        }
        match self.best_repairable() {
            Some(EntryStatus::Repairable {
                confidence,
                samples,
                tracks,
                ..
            }) => format!(
                "Repairable: {samples} samples differ in track{} {} (CTDB confidence {confidence})",
                if tracks.len() == 1 { "" } else { "s" },
                join_numbers(tracks)
            ),
            _ => {
                let reasons: Vec<String> = self
                    .statuses
                    .iter()
                    .filter_map(|s| match s {
                        EntryStatus::NotRepairable { confidence, reason } => {
                            Some(format!("{reason} (confidence {confidence})"))
                        }
                        EntryStatus::Repairable {
                            confidence,
                            samples,
                            tracks,
                            ..
                        } => Some(format!(
                            "{samples} samples differ in track{} {}, but {} (confidence {confidence})",
                            if tracks.len() == 1 { "" } else { "s" },
                            join_numbers(tracks),
                            Why::TooFewRips
                        )),
                        _ => None,
                    })
                    .collect();
                match reasons.is_empty() {
                    true => "Not repairable: no CTDB entries for this disc".into(),
                    false => format!("Not repairable: {}", reasons.join("; ")),
                }
            }
        }
    }

    /// Confidence and offset of the CTDB entry the rip matches exactly. A
    /// rip matching one entry is that version of the disc: "repairing" it
    /// toward another entry would rewrite correct audio. Unless the match is
    /// below [`Analysis::distrust_below`] and a more confident entry is
    /// repairable.
    pub fn verified(&self) -> Option<(u32, i64)> {
        match self.statuses[self.verified_index()?] {
            EntryStatus::Verified {
                confidence, offset, ..
            } => Some((confidence, offset)),
            _ => None,
        }
    }

    /// The position in `statuses` of the [`verified`](Self::verified) entry.
    fn verified_index(&self) -> Option<usize> {
        self.statuses
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match s {
                EntryStatus::Verified { confidence, .. } => Some((i, *confidence)),
                _ => None,
            })
            // On a tie, the first: the rip's own layout before the others.
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
            .filter(|&(_, conf)| {
                conf >= self.distrust_below || self.plan().is_none_or(|p| p.0 <= conf)
            })
            .map(|v| v.0)
    }

    /// The entry a repair goes to (see [`Analysis::fix_plan`]): the most
    /// confident one the rip can be repaired to, and of those the one with
    /// the fewest samples to change.
    pub fn best_repairable(&self) -> Option<&EntryStatus> {
        self.plan_index().map(|i| &self.statuses[i])
    }

    /// The most confident repair, if its entry has the confidence of at
    /// least [`MIN_REPAIR_CONFIDENCE`] rips. Repairing to the only rip that
    /// has some audio would trust that one rip over this one, with nothing
    /// to say which is right: an exact match that weak doesn't count either
    /// when AccurateRip disagrees (see [`Analysis::distrust_below`]).
    fn plan(&self) -> Option<&(u32, i64, Vec<Fix>)> {
        self.plan.as_ref().filter(|p| p.0 >= MIN_REPAIR_CONFIDENCE)
    }

    /// The position in `statuses` of the entry [`Analysis::plan`] repairs to.
    fn plan_index(&self) -> Option<usize> {
        self.plan().and(self.plan_index)
    }

    /// The CTDB TOC of the entry that settles the check: the exact match, or
    /// else the entry a repair goes to. Depends on
    /// [`Analysis::distrust_below`], so ask after setting it.
    pub fn toc(&self) -> Option<&str> {
        let i = self.verified_index().or(self.plan_index())?;
        self.entry_tocs.get(i).map(String::as_str)
    }

    /// What the check found for each entry, in CTDB's order.
    pub fn entries(&self) -> Vec<EntryResult> {
        let settles = self.verified_index().or(self.plan_index());
        let total = self.bounds.last().copied().unwrap_or(0);
        let blank = |status, confidence, i| EntryResult {
            status,
            confidence,
            offset: None,
            samples: None,
            tracks: None,
            reason: None,
            left_out: None,
            settles: settles == Some(i),
        };
        self.statuses
            .iter()
            .enumerate()
            .map(|(i, s)| match s {
                EntryStatus::Verified {
                    confidence,
                    offset,
                    window: (a, b),
                } => EntryResult {
                    offset: Some(CtdbMatch::new(*confidence, *offset).offset),
                    left_out: Some((*a, total.saturating_sub(*b))),
                    ..blank(EntryKind::Verified, *confidence, i)
                },
                EntryStatus::Repairable {
                    confidence,
                    offset,
                    samples,
                    tracks,
                } => EntryResult {
                    offset: Some(CtdbMatch::new(*confidence, *offset).offset),
                    samples: Some(*samples),
                    tracks: Some(tracks.clone()),
                    reason: (*confidence < MIN_REPAIR_CONFIDENCE).then_some(Why::TooFewRips),
                    ..blank(EntryKind::Repairable, *confidence, i)
                },
                EntryStatus::NotRepairable { confidence, reason } => EntryResult {
                    reason: Some(*reason),
                    ..blank(EntryKind::NotRepairable, *confidence, i)
                },
            })
            .collect()
    }

    /// The frames `[a, b)` of the rip that the [`verified`](Self::verified)
    /// entry's CRC32 covers.
    fn verified_window(&self) -> Option<(u64, u64)> {
        match self.statuses[self.verified_index()?] {
            EntryStatus::Verified { window, .. } => Some(window),
            _ => None,
        }
    }

    /// Of the tracks AccurateRip finds don't match (`(index, offset)`), the
    /// numbers of those whose checked audio reaches outside the CRC32 window
    /// of the CTDB entry the rip matches exactly. Empty if the rip matches
    /// no entry, or if any mismatched track lies wholly within the window:
    /// then CTDB vouches for audio AccurateRip disputes, and the match
    /// stands as another version of the disc.
    pub fn blind_tracks(&self, mismatched: &[(usize, i64)]) -> Vec<u32> {
        let Some((a, b)) = self.verified_window() else {
            return Vec::new();
        };
        let last = self.bounds.len().saturating_sub(2);
        let mut blind = Vec::new();
        for &(k, offset) in mismatched {
            let (Some(&start), Some(&end)) = (self.bounds.get(k), self.bounds.get(k + 1)) else {
                return Vec::new();
            };
            // The frames AccurateRip checks, as in `crc::OffsetAccum`.
            let from = start + if k == 0 { SKIP_FRAMES - 1 } else { 0 };
            let to = end.saturating_sub(if k == last { SKIP_FRAMES } else { 0 });
            let (from, to) = (from as i64 + offset, to as i64 + offset);
            if from >= a as i64 && to <= b as i64 {
                return Vec::new();
            }
            blind.push(k as u32 + 1);
        }
        blind
    }

    /// Stops an exact match below confidence `conf` from ruling out a repair
    /// toward a more confident entry: for when AccurateRip says the rip has
    /// errors, so a weak entry it matches is probably its own submission.
    pub fn distrust_below(&mut self, conf: u32) {
        self.distrust_below = conf;
    }

    /// The corrections that make the rip match CTDB: none if it already
    /// does, else the most confident repair. With that entry's confidence
    /// and offset.
    pub fn fix_plan(&self) -> Option<(u32, i64, &[Fix])> {
        match self.verified() {
            Some((conf, offset)) => Some((conf, offset, &[])),
            None => self
                .plan()
                .map(|(conf, offset, fixes)| (*conf, *offset, &fixes[..])),
        }
    }

    /// The tracks (numbered from 1) the repair in [`Analysis::fix_plan`]
    /// changes.
    pub fn plan_tracks(&self) -> Vec<u32> {
        self.fix_plan()
            .map(|(_, _, fixes)| affected_tracks(&self.bounds, fixes))
            .unwrap_or_default()
    }

    /// The entry the rip matches exactly, or else the one its most confident
    /// repair matches.
    pub fn entry(&self) -> Option<CtdbMatch> {
        self.fix_plan()
            .map(|(conf, offset, _)| CtdbMatch::new(conf, offset))
    }

    /// The most confident repair, for writing it later; none if the rip
    /// already matches an entry or can't be repaired.
    pub fn repair_plan(&self) -> Option<RepairPlan> {
        if self.verified().is_some() {
            return None;
        }
        self.plan().map(|(confidence, offset, fixes)| RepairPlan {
            confidence: *confidence,
            offset: *offset,
            fixes: fixes.clone(),
            bound_crcs: self.bound_crcs.clone(),
        })
    }

    pub fn repairable(&self) -> bool {
        self.verified().is_none() && self.plan().is_some()
    }

    /// CRC32 of the audio checked for tracks `first..last` (indices into
    /// the album's tracks), if the whole range was fed.
    /// CRC32 of track `k`'s audio as checked.
    pub fn track_crc(&self, k: usize) -> Option<u32> {
        self.range_crc(k, k + 1)
    }

    fn range_crc(&self, first: usize, last: usize) -> Option<u32> {
        let (a, b) = (*self.bound_crcs.get(first)?, *self.bound_crcs.get(last)?);
        let len = self.bounds[last].checked_sub(self.bounds[first])?;
        Some(b ^ crc32_shift(a, len * 4))
    }

    pub fn outcome(&self) -> Outcome {
        if self.verified().is_some() {
            Outcome::Verified
        } else if self.repairable() {
            Outcome::Repairable
        } else {
            Outcome::NotRepairable
        }
    }
}

/// CRC32 (IEEE) of each track's audio, fed the album's frames in order.
pub struct TrackCrcs {
    bounds: Arc<[u64]>,
    crc: Crc32,
    pos: u64,
    /// The CRC of the frames before each bound reached.
    at: Vec<u32>,
}

impl TrackCrcs {
    pub fn new(bounds: Arc<[u64]>) -> TrackCrcs {
        TrackCrcs {
            bounds,
            crc: Crc32::new(),
            pos: 0,
            at: Vec::new(),
        }
    }

    pub fn push(&mut self, frames: &[u32]) {
        for &f in frames {
            self.mark();
            self.crc.update_frame(f);
            self.pos += 1;
        }
    }

    fn mark(&mut self) {
        while self.bounds.get(self.at.len()) == Some(&self.pos) {
            self.at.push(self.crc.value());
        }
    }

    /// Each track's CRC32 (`None` for any the album was too short for).
    pub fn finish(mut self) -> Vec<Option<u32>> {
        self.mark();
        (0..self.bounds.len() - 1)
            .map(|k| {
                let (a, b) = (*self.at.get(k)?, *self.at.get(k + 1)?);
                Some(b ^ crc32_shift(a, (self.bounds[k + 1] - self.bounds[k]) * 4))
            })
            .collect()
    }
}

/// CRC32 (IEEE) of every frame prefix `[0, p)` for `p` in `[start, end)`.
struct PrefixCrcs {
    start: u64,
    end: u64,
    crcs: Vec<u32>,
}

/// Decodes the album and checks it against CTDB's entries for `toc`.
pub fn analyze(
    job: &AlbumJob,
    toc: &str,
    db: &Db,
    others: Option<db::OtherLayouts>,
    progress: &mut dyn FnMut(f32),
) -> Result<Analysis> {
    let mut pass = Pass::new(job, toc, db)?.with_others(others);
    let notes = decode::decode_album(&job.tracks, false, |_, frames| {
        pass.push(frames);
        progress(pass.pos as f32 / pass.samples as f32);
    });
    pass.finish(&notes, db)
}

/// One decode's worth of CTDB checking: parity, plus prefix CRCs around both
/// ends of the CRC window and the tracks' starts, for every offset the
/// syndrome search can find (|offset| < stride / 2). Fed by [`analyze`], or
/// by AccurateRip's decode so that one decode serves both checks.
pub struct Pass {
    entries: Vec<CtdbEntry>,
    stride_frames: usize,
    geo: Geometry,
    windows: Vec<PrefixCrcs>,
    /// The first window that doesn't end before the current frame.
    next_window: usize,
    enc: ParityEncoder,
    crc: Crc32,
    pos: u64,
    samples: u64,
    bounds: Arc<[u64]>,
    /// The prefix CRCs at the `bounds` passed so far.
    bound_crcs: Vec<u32>,
    /// The other layouts' TOCs whose entries are compared too, looked up
    /// only if this one's settle nothing (see [`Pass::check`]).
    others: Option<db::OtherLayouts>,
}

impl Pass {
    /// Looks up CTDB's entries for `toc`, ready to be fed the album.
    pub fn new(job: &AlbumJob, toc: &str, db: &Db) -> Result<Pass> {
        Pass::with_stride(job, toc, db, None)
    }

    /// [`Pass::new`] for the entries with parity stride `stride_frames`, if
    /// given, rather than the first entry's that gives one.
    pub fn with_stride(
        job: &AlbumJob,
        toc: &str,
        db: &Db,
        stride_frames: Option<usize>,
    ) -> Result<Pass> {
        let bounds = track_bounds(job)?;
        let entries = db::ctdb_exact(db, toc).context("CTDB lookup")?;
        let stride_frames = stride_frames
            .unwrap_or_else(|| entries.iter().find_map(|e| e.stride).unwrap_or(OLD_STRIDE));
        Ok(Pass::from_entries(bounds, entries, stride_frames))
    }

    /// A pass over an album with track `bounds`, checking `entries` with
    /// parity stride `stride_frames`.
    fn from_entries(bounds: Arc<[u64]>, entries: Vec<CtdbEntry>, stride_frames: usize) -> Pass {
        let samples = bounds.last().copied().unwrap_or(0);
        let geo = Geometry::new(samples, stride_frames * 2);
        let reach = stride_frames as u64;
        let (a0, b0) = parity::crc_window(geo, 0);
        // Sorted and merged where they overlap (short tracks), so that one
        // frame needs one comparison.
        let mut centres = vec![a0, b0];
        centres.extend(bounds.iter().skip(1).take(bounds.len().saturating_sub(2)));
        centres.sort_unstable();
        let mut windows: Vec<PrefixCrcs> = Vec::new();
        for c in centres {
            let (start, end) = (c.saturating_sub(reach), c + reach + 1);
            match windows.last_mut() {
                Some(w) if start <= w.end => w.end = w.end.max(end),
                _ => windows.push(PrefixCrcs {
                    start,
                    end,
                    crcs: Vec::new(),
                }),
            }
        }
        Pass {
            entries,
            stride_frames,
            geo,
            windows,
            next_window: 0,
            enc: ParityEncoder::new(geo),
            crc: Crc32::new(),
            pos: 0,
            samples,
            bounds,
            bound_crcs: Vec::new(),
            others: None,
        }
    }

    /// Also compares the entries of `others` if the first layout's don't
    /// settle the check (see [`Pass::check`]).
    pub fn with_others(mut self, others: Option<db::OtherLayouts>) -> Pass {
        self.others = others;
        self
    }

    /// Feeds the album's next frames, in order from its first.
    pub fn push(&mut self, frames: &[u32]) {
        self.enc.push(frames);
        let mut rest = frames;
        while !rest.is_empty() {
            self.mark();
            self.mark_bound();
            // Up to where the next CRC is recorded, the frames go in a run.
            let n = self.unmarked().min(rest.len() as u64) as usize;
            let (run, after) = rest.split_at(n);
            self.crc.update_frames(run);
            self.pos += n as u64;
            rest = after;
        }
    }

    /// Frames from here before [`Self::mark`] or [`Self::mark_bound`] next
    /// records a CRC (at least 1). Only valid right after both ran.
    fn unmarked(&self) -> u64 {
        let window =
            self.windows
                .get(self.next_window)
                .map_or(u64::MAX, |w| match self.pos >= w.start {
                    true => 1,
                    false => w.start - self.pos,
                });
        let bound = (self.bounds.get(self.bound_crcs.len()))
            .map_or(u64::MAX, |&b| b.saturating_sub(self.pos));
        window.min(bound).max(1)
    }

    /// Records the CRC of the prefix ending here if a window wants it.
    fn mark(&mut self) {
        while self
            .windows
            .get(self.next_window)
            .is_some_and(|w| self.pos >= w.end)
        {
            self.next_window += 1;
        }
        if let Some(w) = self.windows.get_mut(self.next_window)
            && self.pos >= w.start
        {
            w.crcs.push(self.crc.value());
        }
    }

    /// Records the CRC of the prefix ending here at each track boundary.
    fn mark_bound(&mut self) {
        while self.bounds.get(self.bound_crcs.len()) == Some(&self.pos) {
            self.bound_crcs.push(self.crc.value());
        }
    }

    /// Checks the fed album against each entry, given the decode's notes on
    /// damaged tracks. An MD5 mismatch alone doesn't stop the check: the
    /// audio still decoded in full.
    pub fn finish(mut self, notes: &[Option<String>], db: &Db) -> Result<Analysis> {
        if let Some((k, note)) = notes.iter().enumerate().find_map(|(k, n)| {
            n.as_ref()
                .filter(|n| *n != decode::MD5_MISMATCH)
                .map(|n| (k, n))
        }) {
            bail!("track {}: {note}", k + 1);
        }
        self.mark();
        self.mark_bound();
        let mut analysis = self.check(db)?;
        analysis.md5_mismatch = notes.iter().any(Option::is_some);
        Ok(analysis)
    }

    fn check(self, db: &Db) -> Result<Analysis> {
        let Pass {
            mut entries,
            stride_frames,
            geo,
            windows,
            enc,
            bounds,
            bound_crcs,
            others,
            ..
        } = self;
        let prefix = |p: u64| -> Option<u32> {
            windows.iter().find_map(|w| {
                p.checked_sub(w.start)
                    .and_then(|i| w.crcs.get(i as usize).copied())
            })
        };
        // CRC32 of our rip's frames `[a, b)`, after those of `fixes` that
        // fall inside.
        let range_crc = |a: u64, b: u64, fixes: &[Fix]| -> Option<u32> {
            let len = b.checked_sub(a)?;
            let mut c = prefix(b)? ^ crc32_shift(prefix(a)?, len * 4);
            for f in fixes
                .iter()
                .filter(|f| (a..b).contains(&(f.word as u64 / 2)))
            {
                let end = (f.word as u64 + 1) * 2;
                let raw = crc32_raw(0, &f.diff.to_le_bytes());
                c ^= crc32_shift(raw, (b * 4).checked_sub(end)?);
            }
            Some(c)
        };
        // CRC32 of our rip over CTDB's window at `offset`, after `fixes`.
        // An album shorter than the window has nothing to check.
        let window_crc = |offset: i64, fixes: &[Fix]| -> Option<u32> {
            let (a, b) = parity::crc_window(geo, offset);
            range_crc(a, b, fixes)
        };
        // The same for track `k` (from 0): the window cut at the tracks'
        // starts, which lie `offset` frames earlier in our rip.
        let track_crc = |k: usize, offset: i64, fixes: &[Fix]| -> Option<u32> {
            let (a, b) = parity::crc_window(geo, offset);
            // An album shorter than the window has none (and clamp panics).
            if a > b {
                return None;
            }
            let at = |p: u64| (p as i64 - offset).clamp(a as i64, b as i64) as u64;
            range_crc(at(bounds[k]), at(bounds[k + 1]), fixes)
        };

        // An entry's status, where it lines up with the rip, and its repair.
        type Evaluated = (EntryStatus, Option<i64>, Option<Vec<Fix>>);
        // `bar`: the confidence of the best entry so far, which a less
        // confident one can't beat, so its repair data isn't downloaded.
        let evaluate = |e: &CtdbEntry, bar: u32| -> Result<Evaluated> {
            let conf = e.confidence;
            let not = |reason: Why| {
                let status = EntryStatus::NotRepairable {
                    confidence: conf,
                    reason,
                };
                (status, None, None)
            };
            if entry_stride(e) != stride_frames {
                return Ok(not(Why::DifferentStride));
            }
            // Without CTDB's CRC32 neither a match nor a repair can be confirmed.
            let Some(crc32) = e.crc32 else {
                return Ok(not(Why::NoCrc));
            };
            let Some(head) = entry_syndrome(e) else {
                return Ok(not(Why::NoSyndrome));
            };
            let Some((offset, exact)) = parity::find_offset(&enc, &head) else {
                return Ok(not(Why::TooDifferent));
            };
            let at = |(status, _, fixes)| (status, Some(offset), fixes);
            if exact && window_crc(offset, &[]) == Some(crc32) {
                let status = EntryStatus::Verified {
                    confidence: conf,
                    offset,
                    window: parity::crc_window(geo, offset),
                };
                return Ok((status, Some(offset), None));
            }
            if bar > conf {
                return Ok(at(not(Why::Outdone)));
            }
            let Some(url) = &e.parity_url else {
                return Ok(at(not(Why::NoRepairData)));
            };
            let npar = entry_npar(e);
            let bytes = db::fetch(db, url).context("downloading CTDB parity")?;
            let Some(full) = parity::bytes_to_syndrome(geo.stride, npar, &bytes) else {
                return Ok(at(not(Why::ParityTooShort)));
            };
            // An old entry's parity may give fewer syndrome words than the
            // file; the ones it gives must agree.
            if head.len() > npar || full[..head.len()] != head[..] {
                return Ok(at(not(Why::ParityMismatch)));
            }
            Ok(match parity::compute_fixes(&enc, &full, npar, offset) {
                None => at(not(Why::TooMuchDamage)),
                Some(fixes) if window_crc(offset, &fixes) != Some(crc32) => at(not(Why::CrcFails)),
                Some(fixes) => {
                    let status = EntryStatus::Repairable {
                        confidence: conf,
                        offset,
                        samples: fixes.len(),
                        tracks: affected_tracks(&bounds, &fixes),
                    };
                    (status, Some(offset), Some(fixes))
                }
            })
        };

        let mut statuses = Vec::new();
        let mut entry_tocs = Vec::new();
        let mut plan: Option<(u32, i64, Vec<Fix>)> = None;
        let mut plan_index = None;
        // The most confident entry the rip matches exactly.
        let mut verified_conf = 0;
        // Where each entry lines up with the rip, if it does.
        let mut offsets: Vec<Option<i64>> = vec![None; entries.len()];
        let mut others = others;
        let mut from = 0;
        loop {
            // Most confident first, so that repair data that can't win isn't
            // fetched (see `evaluate`).
            let mut order: Vec<usize> = (from..entries.len()).collect();
            order.sort_by_key(|&i| std::cmp::Reverse(entries[i].confidence));
            for i in order {
                let bar = verified_conf.max(plan.as_ref().map_or(0, |p| p.0));
                let (status, offset, fixes) = evaluate(&entries[i], bar)?;
                offsets[i] = offset;
                match (&status, fixes) {
                    (EntryStatus::Verified { confidence, .. }, _) => {
                        verified_conf = verified_conf.max(*confidence);
                    }
                    // The most confident entry, and of those the one this rip
                    // is closest to (as one would pick in CUETools).
                    (
                        EntryStatus::Repairable {
                            confidence, offset, ..
                        },
                        Some(fixes),
                    ) if plan.as_ref().is_none_or(|p| {
                        *confidence > p.0 || (*confidence == p.0 && fixes.len() < p.2.len())
                    }) =>
                    {
                        plan = Some((*confidence, *offset, fixes));
                        plan_index = Some(statuses.len());
                    }
                    _ => {}
                }
                statuses.push(status);
                entry_tocs.push(entries[i].toc.clone());
            }
            // CTDB files entries by TOC and may know the disc in more than one
            // layout (with or without a data track, a pregap); the most rips
            // aren't always under the layout this pressing's are. Unless an
            // exact match settles it (one trusted, see `OtherLayouts::trust`),
            // the other layouts' entries are compared too: the comparison
            // doesn't depend on the layout, so the same decode serves them. A
            // repair doesn't settle it: another layout may hold the rip's own
            // version of the disc, exactly.
            let Some(other) = others.take() else {
                break;
            };
            if verified_conf >= other.trust {
                break;
            }
            from = entries.len();
            // Best effort, like `OtherLayouts::tocs`: this layout's entries
            // are already compared, and a failed lookup of another's only
            // leaves it out.
            for toc in other.tocs(db) {
                entries.extend(db::ctdb_exact(db, &toc).unwrap_or_default());
            }
            offsets.resize(entries.len(), None);
            if from == entries.len() {
                break;
            }
        }
        // An exact match rules the plan out: see `Analysis::verified`.
        // Which tracks each entry's track CRCs match (see `Analysis::tracks`).
        let n = bounds.len() - 1;
        let fixes = plan.as_ref().map(|p| &p.2[..]);
        // The rip's track CRCs at an offset, ripped and repaired, worked out
        // once per offset: the entries of one pressing share it, and with a
        // repair each CRC costs a shift per fixed sample.
        type TrackCrcs = Vec<Option<u32>>;
        let mut at_offset: std::collections::HashMap<i64, (TrackCrcs, Option<TrackCrcs>)> =
            std::collections::HashMap::new();
        let matching = |ours: &[Option<u32>], crcs: &[u32]| -> Vec<bool> {
            ours.iter().zip(crcs).map(|(a, b)| *a == Some(*b)).collect()
        };
        let track_matches: Vec<TrackMatches> = entries
            .iter()
            .zip(&offsets)
            .filter_map(|(e, o)| Some((e, (*o)?, e.track_crcs.as_ref()?)))
            .filter(|(_, _, crcs)| crcs.len() == n)
            .map(|(e, o, crcs)| {
                let (ripped, repaired) = at_offset.entry(o).or_insert_with(|| {
                    let crcs = |f: &[Fix]| (0..n).map(|k| track_crc(k, o, f)).collect();
                    (crcs(&[]), fixes.map(crcs))
                });
                TrackMatches {
                    toc: e.toc.clone(),
                    confidence: e.confidence,
                    ripped: matching(ripped, crcs),
                    repaired: repaired.as_deref().map(|r| matching(r, crcs)),
                }
            })
            .collect();
        let mut track_crc_tocs: Vec<String> = Vec::new();
        for e in &entries {
            if e.track_crcs.as_ref().is_some_and(|t| t.len() == n)
                && !track_crc_tocs.contains(&e.toc)
            {
                track_crc_tocs.push(e.toc.clone());
            }
        }
        let mut toc_totals: Vec<(String, u32)> = Vec::new();
        for e in &entries {
            match toc_totals.iter_mut().find(|t| t.0 == e.toc) {
                Some(t) => t.1 += e.confidence,
                None => toc_totals.push((e.toc.clone(), e.confidence)),
            }
        }
        Ok(Analysis {
            statuses,
            entry_tocs,
            plan_index,
            md5_mismatch: false,
            plan,
            bounds,
            bound_crcs,
            distrust_below: 0,
            track_matches,
            toc_totals,
            track_crc_tocs,
        })
    }
}

/// Parity stride (in frames) of old CTDB entries, which don't give one.
const OLD_STRIDE: usize = 5880;

/// The entry's parity stride in frames. Entries without `stride` are old
/// ones, which always used [`OLD_STRIDE`].
pub fn entry_stride(e: &CtdbEntry) -> usize {
    e.stride.unwrap_or(OLD_STRIDE)
}

/// The entry's parity words per column. Entries without `npar` are old
/// ones, which always used 8.
pub fn entry_npar(e: &CtdbEntry) -> usize {
    e.npar.unwrap_or(8).min(MAX_NPAR)
}

/// The entry's first-column syndrome (`npar` words).
fn entry_syndrome(e: &CtdbEntry) -> Option<Vec<u16>> {
    match (&e.syndrome, &e.parity) {
        (Some(s), _) => parity::bytes_to_syndrome(1, entry_npar(e), &db::base64_decode(s)?),
        (None, Some(p)) => parity::parity_bytes_to_syndrome(entry_npar(e), &db::base64_decode(p)?),
        _ => None,
    }
}

pub fn track_bounds(job: &AlbumJob) -> Result<Arc<[u64]>> {
    let mut b = vec![0u64];
    let mut end = 0;
    for t in &job.tracks {
        let frames = t
            .frames
            .ok_or_else(|| anyhow!("unknown length: {}", t.path.display()))?;
        if frames % SECTOR_FRAMES != 0 {
            bail!("not whole CD sectors: {}", t.path.display());
        }
        end += frames;
        b.push(end);
    }
    Ok(b.into())
}

/// The tracks (numbered from 1 by position) that `fixes` change.
pub fn affected_tracks(bounds: &[u64], fixes: &[Fix]) -> Vec<u32> {
    let mut tracks: Vec<u32> = fixes
        .iter()
        .map(|f| bounds.partition_point(|&b| b <= (f.word / 2) as u64) as u32)
        .collect();
    tracks.dedup();
    tracks
}

/// Checks the album against CTDB's parity and, if it's repairable and `dest`
/// is given, writes corrected copies of the affected tracks there. Returns
/// the outcome and a one-line description.
/// An exact match below `distrust_below` doesn't stop a repair toward a more
/// confident entry (see [`Analysis::distrust_below`]).
/// With `slip`, a sample slip AccurateRip found, the album is realigned
/// first (see [`slip`](crate::slip)); failing that, with `realign`, its
/// mismatched tracks are realigned one by one.
#[expect(
    clippy::too_many_arguments,
    reason = "what AccurateRip found, passed through"
)]
pub fn run(
    job: &AlbumJob,
    toc: &str,
    db: &Db,
    slip: Option<Slip>,
    realign: Option<&Realign>,
    dest: Option<&Path>,
    distrust_below: u32,
    mismatched: &[(usize, i64)],
    progress: &mut dyn FnMut(f32),
) -> (Checked, Option<Vec<EntryResult>>) {
    // The entries, unless the outcome comes from realigning a sample slip.
    let mut entries = None;
    let first = match slip {
        Some(slip) => crate::slip::run(job, toc, db, slip, dest, progress),
        None => match analyze(
            job,
            toc,
            db,
            // Exact matches below the distrust threshold may be the rip's
            // own (2 if not given: see `verify::weak_ctdb_below`).
            Some(crate::verify::other_layouts(
                job,
                toc,
                distrust_below.max(2),
            )),
            progress,
        ) {
            Ok(mut a) => {
                a.distrust_below(distrust_below);
                // Only an entry too weak to trust (maybe this rip's own
                // submission) matches: realigned, it may match a better one.
                if let Some(plan) = realign
                    && a.verified().is_some_and(|(c, _)| c < distrust_below)
                {
                    let second = crate::slip::realign(job, toc, db, plan, dest, progress);
                    if matches!(second.0, Outcome::Repairable | Outcome::Repaired) {
                        return (second, None);
                    }
                }
                entries = Some(a.entries());
                finish(job, &a, dest, mismatched)
            }
            Err(e) => failed(&e),
        },
    };
    let checked = with_realign(first.clone(), job, toc, db, realign, dest, progress);
    let entries = entries.filter(|_| checked == first);
    (checked, entries)
}

/// An album found not repairable as it is (or as realigned at a single
/// slip), retried with its mismatched tracks realigned one by one, if
/// AccurateRip suggests how.
pub fn with_realign(
    first: Checked,
    job: &AlbumJob,
    toc: &str,
    db: &Db,
    realign: Option<&Realign>,
    dest: Option<&Path>,
    progress: &mut dyn FnMut(f32),
) -> Checked {
    let Some(plan) = realign.filter(|_| first.0 == Outcome::NotRepairable) else {
        return first;
    };
    match crate::slip::realign(job, toc, db, plan, dest, progress) {
        (Outcome::Failed, ..) => first,
        second => second,
    }
}

/// Track numbers as a list: "3, 12".
fn join_numbers(tracks: &[u32]) -> String {
    tracks
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The outcome of an [`analyze`] that failed.
pub fn failed(e: &anyhow::Error) -> Checked {
    (Outcome::Failed, format!("Repair check failed: {e:#}"), None)
}

/// The second half of [`run`]: writes repaired copies to `dest` if possible.
/// `mismatched` are the tracks AccurateRip finds don't match, as
/// `(index, offset)`: an exact match that can't vouch for them is
/// [`Outcome::Blind`].
pub fn finish(
    job: &AlbumJob,
    analysis: &Analysis,
    dest: Option<&Path>,
    mismatched: &[(usize, i64)],
) -> Checked {
    let blind = analysis.blind_tracks(mismatched);
    if let (Some((conf, offset)), Some((a, b)), false) = (
        analysis.verified(),
        analysis.verified_window(),
        blind.is_empty(),
    ) {
        let total = analysis.bounds.last().copied().unwrap_or(0);
        let entry = CtdbMatch::new(conf, offset);
        return (
            Outcome::Blind,
            format!(
                "Matches CTDB exactly (confidence {conf}, offset {:+}), but CTDB's \
                 checksum leaves out the first {a} and last {} frames of the disc, where \
                 AccurateRip still checks some: CTDB can't confirm track{} {}, where AccurateRip \
                 finds errors, or repair {}",
                entry.offset,
                total.saturating_sub(b),
                if blind.len() == 1 { "" } else { "s" },
                join_numbers(&blind),
                if blind.len() == 1 { "it" } else { "them" },
            ),
            Some(entry),
        );
    }
    let summary = analysis.summary();
    let entry = analysis.entry();
    let (outcome, msg) = match (dest, analysis.outcome()) {
        (Some(dest), Outcome::Repairable) => write(job, analysis, dest, &summary, &mut |_| {}),
        (None, Outcome::Repairable) => (
            Outcome::Repairable,
            format!("{summary}; press r to write a repaired copy"),
        ),
        (_, outcome) => (outcome, summary),
    };
    (outcome, msg, entry)
}

/// Writes the repaired copy an analysis plans, with its outcome and message.
fn write(
    job: &AlbumJob,
    analysis: &Analysis,
    dest: &Path,
    summary: &str,
    progress: &mut dyn FnMut(f32),
) -> (Outcome, String) {
    match write_repaired(job, analysis, dest, progress) {
        Ok((files, encoder)) => (
            Outcome::Repaired,
            format!(
                "{summary}. Wrote {} repaired file{} to {} ({encoder})",
                files.len(),
                if files.len() == 1 { "" } else { "s" },
                dest.display()
            ),
        ),
        Err(e) => (
            Outcome::Repairable,
            format!("{summary}. Writing failed: {e:#}"),
        ),
    }
}

/// Writes the repaired copy of an album from a plan an earlier check worked
/// out (its files unchanged since), without decoding it to work the
/// corrections out again.
pub fn write_planned(
    job: &AlbumJob,
    plan: &RepairPlan,
    dest: &Path,
    progress: &mut dyn FnMut(f32),
) -> Checked {
    let bounds = match track_bounds(job) {
        Ok(b) => b,
        Err(e) => return failed(&e),
    };
    let analysis = Analysis {
        entry_tocs: Vec::new(),
        plan_index: Some(0),
        track_matches: Vec::new(),
        toc_totals: Vec::new(),
        track_crc_tocs: Vec::new(),
        statuses: vec![EntryStatus::Repairable {
            confidence: plan.confidence,
            offset: plan.offset,
            samples: plan.fixes.len(),
            tracks: affected_tracks(&bounds, &plan.fixes),
        }],
        md5_mismatch: false,
        plan: Some((plan.confidence, plan.offset, plan.fixes.clone())),
        bounds,
        bound_crcs: plan.bound_crcs.clone(),
        distrust_below: 0,
    };
    let (outcome, msg) = write(job, &analysis, dest, &analysis.summary(), progress);
    (outcome, msg, analysis.entry())
}

/// Where repaired copies of an album in `dir` go: `out` mirrors the library.
pub fn destination(out: &Path, root: &Path, dir: &Path) -> PathBuf {
    out.join(dir.trim_prefix(root))
}

/// Default folder for repaired copies, if there's a home folder to put it in.
pub fn default_out() -> Option<PathBuf> {
    std::env::home_dir()
        .filter(|h| h.is_absolute())
        .map(|h| h.join("accuraterip-repaired"))
}

/// Writes corrected copies of the files holding the affected tracks (a
/// whole CD image, if that's what the album is) into `out_dir`. Returns the
/// files written and the encoder used.
pub fn write_repaired(
    job: &AlbumJob,
    analysis: &Analysis,
    out_dir: &Path,
    progress: &mut dyn FnMut(f32),
) -> Result<(Vec<PathBuf>, &'static str)> {
    let fixes = match analysis.fix_plan() {
        Some((_, _, fixes)) if !fixes.is_empty() => fixes,
        _ => bail!("nothing to repair"),
    };
    let bounds = &analysis.bounds;
    let tracks = affected_tracks(bounds, fixes);
    prepare_out_dir(job, out_dir)?;
    let files = file_ranges(job, tracks.iter().map(|&n| n as usize - 1));
    // Every file is written and checked before any is put in place, so a
    // failure part-way leaves no partial set behind.
    let mut staged = Vec::new();
    let mut encoder = "";
    for (n, &(first, last)) in files.iter().enumerate() {
        decode::writing(first, n, files.len());
        let track = &job.tracks[first];
        let (start, end) = (bounds[first], bounds[last]);
        // An image's pregap precedes the album's first frame.
        let skip = track.image_start.unwrap_or(0);
        // The whole file: an image can be a CD's worth (~850 MB).
        let expected = usize::try_from((skip + end - start) * 2)
            .context("file too large to repair in memory")?;
        let mut pcm: Vec<i16> = Vec::new();
        pcm.try_reserve_exact(expected)
            .context("not enough memory to repair this file")?;
        decode::decode(&track.path, false, |frames| {
            for &f in frames {
                pcm.push(f as u16 as i16);
                pcm.push((f >> 16) as u16 as i16);
            }
        })?;
        // A file that changed since it was checked mustn't be "repaired".
        if pcm.len() != expected {
            bail!(
                "{} decoded to a different length than when it was checked",
                track.path.display()
            );
        }
        let mut crc = Crc32::new();
        for &[l, r] in pcm[(skip * 2) as usize..].as_chunks::<2>().0 {
            crc.update_frame(l as u16 as u32 | (r as u16 as u32) << 16);
        }
        if analysis.range_crc(first, last) != Some(crc.value()) {
            bail!("{} changed since it was checked", track.path.display());
        }
        let first_word = (start * 2) as usize;
        for f in fixes
            .iter()
            .filter(|f| f.word >= first_word && f.word < (end * 2) as usize)
        {
            let i = f.word - first_word + (skip * 2) as usize;
            let s = pcm.get_mut(i).context("repaired file decoded short")?;
            *s = (*s as u16 ^ f.diff) as i16;
        }
        let name = track
            .path
            .file_name()
            .ok_or_else(|| anyhow!("bad file name"))?;
        let out = out_dir.join(name);
        let (file, enc) = flacout::stage_track(&track.path, &out, &pcm)?;
        encoder = enc;
        staged.push(file);
        progress((n + 1) as f32 / files.len() as f32);
    }
    let written = staged
        .into_iter()
        .map(flacout::Staged::commit)
        .collect::<Result<Vec<_>>>()?;
    Ok((written, encoder))
}

/// Creates `out_dir` for repaired copies of `job`'s files, refusing the
/// album's own folder: repaired copies must never replace the originals.
pub fn prepare_out_dir(job: &AlbumJob, out_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let out_canon = std::fs::canonicalize(out_dir)?;
    for t in &job.tracks {
        if let Some(parent) = t.path.parent()
            && std::fs::canonicalize(parent).is_ok_and(|p| p == out_canon)
        {
            bail!(
                "the output folder {} is the album's own folder; choose a different --repair folder",
                out_dir.display()
            );
        }
    }
    Ok(())
}

/// The files holding the tracks at indices `tracks`, as ranges of the
/// album's tracks they hold (a CD image holds several), in album order.
pub fn file_ranges(job: &AlbumJob, tracks: impl IntoIterator<Item = usize>) -> Vec<(usize, usize)> {
    let mut files: Vec<(usize, usize)> = Vec::new();
    for k in tracks {
        let same = |i: &usize| job.tracks[*i].path == job.tracks[k].path;
        let first = (0..=k).rev().take_while(same).last().unwrap_or(k);
        let last = (k..job.tracks.len()).take_while(same).last().unwrap_or(k);
        if !files.contains(&(first, last + 1)) {
            files.push((first, last + 1));
        }
    }
    files.sort_unstable();
    files
}

/// IEEE CRC32, as used by CTDB.
struct Crc32 {
    reg: u32,
    tables: &'static [[u32; 256]; 8],
}

/// Slice-by-8 tables: `[n][b]` is byte `b`'s CRC followed by `n` zero bytes.
/// `[0]` is the usual byte-at-a-time table.
fn crc_tables() -> &'static [[u32; 256]; 8] {
    static T: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for (i, v) in t[0].iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *v = c;
        }
        for n in 1..8 {
            for i in 0..256 {
                let prev = t[n - 1][i];
                t[n][i] = t[0][(prev & 0xff) as usize] ^ (prev >> 8);
            }
        }
        t
    })
}

fn crc_table() -> &'static [u32; 256] {
    &crc_tables()[0]
}

impl Crc32 {
    fn new() -> Crc32 {
        Crc32 {
            reg: 0xffff_ffff,
            tables: crc_tables(),
        }
    }

    #[cfg(test)]
    fn update(&mut self, bytes: &[u8]) {
        self.reg = crc32_raw(self.reg, bytes);
    }

    /// Adds a frame's 4 bytes (little-endian) in one step.
    fn update_frame(&mut self, frame: u32) {
        let t = self.tables;
        let r = self.reg ^ frame;
        self.reg = t[3][(r & 0xff) as usize]
            ^ t[2][((r >> 8) & 0xff) as usize]
            ^ t[1][((r >> 16) & 0xff) as usize]
            ^ t[0][(r >> 24) as usize];
    }

    /// Adds frames' bytes, two frames (8 bytes) per step.
    fn update_frames(&mut self, frames: &[u32]) {
        let t = self.tables;
        let (pairs, rest) = frames.as_chunks::<2>();
        for &[a, b] in pairs {
            let r = self.reg ^ a;
            self.reg = t[7][(r & 0xff) as usize]
                ^ t[6][((r >> 8) & 0xff) as usize]
                ^ t[5][((r >> 16) & 0xff) as usize]
                ^ t[4][(r >> 24) as usize]
                ^ t[3][(b & 0xff) as usize]
                ^ t[2][((b >> 8) & 0xff) as usize]
                ^ t[1][((b >> 16) & 0xff) as usize]
                ^ t[0][(b >> 24) as usize];
        }
        for &f in rest {
            self.update_frame(f);
        }
    }

    fn value(&self) -> u32 {
        !self.reg
    }
}

/// CRC register update without pre/post conditioning.
fn crc32_raw(mut reg: u32, bytes: &[u8]) -> u32 {
    let t = crc_table();
    for &b in bytes {
        reg = t[((reg ^ b as u32) & 0xff) as usize] ^ (reg >> 8);
    }
    reg
}

/// Advances a CRC as if `len` zero bytes followed (zlib's `crc32_combine`
/// with an all-zero second part).
fn crc32_shift(mut crc: u32, mut len: u64) -> u32 {
    fn times(mat: &[u32; 32], mut vec: u32) -> u32 {
        let mut sum = 0;
        let mut i = 0;
        while vec != 0 {
            if vec & 1 != 0 {
                sum ^= mat[i];
            }
            vec >>= 1;
            i += 1;
        }
        sum
    }
    fn square(mat: &[u32; 32]) -> [u32; 32] {
        let mut sq = [0u32; 32];
        for n in 0..32 {
            sq[n] = times(mat, mat[n]);
        }
        sq
    }
    if len == 0 {
        return crc;
    }
    let mut odd = [0u32; 32];
    odd[0] = 0xedb8_8320;
    for (n, v) in odd.iter_mut().enumerate().skip(1) {
        *v = 1 << (n - 1);
    }
    let mut even = square(&odd);
    odd = square(&even);
    loop {
        even = square(&odd);
        if len & 1 != 0 {
            crc = times(&even, crc);
        }
        len >>= 1;
        if len == 0 {
            break;
        }
        odd = square(&even);
        if len & 1 != 0 {
            crc = times(&odd, crc);
        }
        len >>= 1;
        if len == 0 {
            break;
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match_reads_summary() {
        let msg = format!("{EXACT_MATCH}4, offset -18): the rip is correct");
        assert_eq!(exact_match(&msg), Some((4, -18)));
        assert_eq!(
            exact_match("Matches CTDB exactly (confidence 7, offset +0)"),
            Some((7, 0))
        );
        assert_eq!(exact_match("Repairable: 5 samples differ"), None);
    }

    #[test]
    fn ctdb_match_offset_has_accuraterips_sign() {
        // David Ford's Let the Hard Times Roll: AccurateRip finds the rip at
        // pressing offset +18, CTDB's parity search at -18.
        let m = CtdbMatch::new(19, -18);
        assert_eq!(m.offset, 18);
        assert_eq!(m.confidence, 19);
    }

    /// An analysis whose rip matches one entry exactly, with that entry's
    /// CRC32 covering frames `window` of tracks starting at `bounds`.
    fn verified(bounds: &[u64], window: (u64, u64)) -> Analysis {
        Analysis {
            entry_tocs: Vec::new(),
            statuses: vec![EntryStatus::Verified {
                confidence: 10,
                offset: 0,
                window,
            }],
            md5_mismatch: false,
            plan: None,
            bounds: bounds.into(),
            bound_crcs: Vec::new(),
            distrust_below: 0,
            plan_index: None,
            track_matches: Vec::new(),
            toc_totals: Vec::new(),
            track_crc_tocs: Vec::new(),
        }
    }

    #[test]
    fn track_counts_need_track_crcs_in_the_layout_that_settles_the_check() {
        // Settled by an entry under "0:100:200"; only the other layout's
        // entry gives track CRCs.
        let analysis = Analysis {
            entry_tocs: vec!["0:100:200".into()],
            toc_totals: vec![("0:100:200".into(), 10), ("0:100:-300:400".into(), 5)],
            track_matches: vec![TrackMatches {
                toc: "0:100:-300:400".into(),
                confidence: 5,
                ripped: vec![true, true],
                repaired: None,
            }],
            track_crc_tocs: vec!["0:100:-300:400".into()],
            ..verified(&[0, 100, 200], (0, 200))
        };
        assert_eq!(analysis.toc(), Some("0:100:200"));
        // Unknown, not "no submission has this audio".
        assert!(analysis.tracks().is_empty());
        // With track CRCs of its own that don't line up, nothing matches.
        let analysis = Analysis {
            track_crc_tocs: vec!["0:100:200".into()],
            ..analysis
        };
        let counts: Vec<_> = analysis
            .tracks()
            .iter()
            .map(|t| (t.confidence, t.total))
            .collect();
        assert_eq!(counts, [(0, 10), (0, 10)]);
    }

    #[test]
    fn summary_and_toc_follow_the_entry_settling_the_check() {
        let rep = |confidence, samples| EntryStatus::Repairable {
            confidence,
            offset: 0,
            samples,
            tracks: vec![5],
        };
        let weak = EntryStatus::Verified {
            confidence: 1,
            offset: 0,
            window: (0, 1),
        };
        // A weak exact match under the audio-only TOC; the repair the check
        // planned (see `Pass::check`) goes to the closest of two confidence-2
        // entries under the TOC with a data track.
        let mut analysis = Analysis {
            statuses: vec![weak.clone(), rep(2, 900), rep(2, 32), rep(1, 3)],
            entry_tocs: ["0:100:200", "0:100:-300:400", "0:100:-300:400", "0:100:200"]
                .map(String::from)
                .to_vec(),
            plan_index: Some(2),
            md5_mismatch: false,
            plan: Some((2, 0, Vec::new())),
            bounds: vec![0, 100].into(),
            bound_crcs: Vec::new(),
            distrust_below: 0,
            track_matches: Vec::new(),
            toc_totals: Vec::new(),
            track_crc_tocs: Vec::new(),
        };
        assert_eq!(analysis.toc(), Some("0:100:200"));
        assert!(
            analysis
                .summary()
                .starts_with("Matches CTDB exactly (confidence 1")
        );
        // Distrusted, the weak match gives way to the repair.
        analysis.distrust_below(2);
        assert_eq!(analysis.toc(), Some("0:100:-300:400"));
        assert!(
            analysis
                .summary()
                .starts_with("Repairable: 32 samples differ in track 5 (CTDB confidence 2)")
        );
        // Two exact matches as confident: the rip's own layout, compared
        // first, settles it.
        let analysis = Analysis {
            statuses: vec![weak.clone(), weak],
            entry_tocs: ["0:100:200", "0:100:-300:400"].map(String::from).to_vec(),
            plan_index: None,
            plan: None,
            ..analysis
        };
        assert_eq!(analysis.toc(), Some("0:100:200"));
    }

    #[test]
    fn a_repair_needs_more_than_one_rip() {
        let rep = |confidence| EntryStatus::Repairable {
            confidence,
            offset: 0,
            samples: 957,
            tracks: vec![3, 4],
        };
        let other = EntryStatus::NotRepairable {
            confidence: 4,
            reason: Why::TooDifferent,
        };
        // Only one rip has audio close enough to repair to: nothing says it
        // is right rather than this one.
        let weak = Analysis {
            statuses: vec![other.clone(), rep(1)],
            entry_tocs: ["0:100:200"; 2].map(String::from).to_vec(),
            plan_index: Some(1),
            md5_mismatch: false,
            plan: Some((1, 0, Vec::new())),
            bounds: vec![0, 100].into(),
            bound_crcs: Vec::new(),
            distrust_below: 0,
            track_matches: Vec::new(),
            toc_totals: Vec::new(),
            track_crc_tocs: Vec::new(),
        };
        assert_eq!(weak.outcome(), Outcome::NotRepairable);
        assert_eq!(weak.entry(), None);
        assert!(weak.repair_plan().is_none());
        assert_eq!(
            weak.summary(),
            "Not repairable: too different from this rip (confidence 4); 957 samples differ in \
             tracks 3, 4, but too few rips have that audio to trust (confidence 1)"
        );
        let weak_entries = weak.entries();
        // Two rips are enough, as for an exact match.
        let two = Analysis {
            statuses: vec![other, rep(2)],
            plan: Some((2, 0, Vec::new())),
            ..weak
        };
        assert_eq!(two.outcome(), Outcome::Repairable);
        assert_eq!(two.entry(), Some(CtdbMatch::new(2, 0)));
        // The entries as reported: the weak one isn't trusted, the other
        // settles the check.
        let not = EntryResult {
            status: EntryKind::NotRepairable,
            confidence: 4,
            offset: None,
            samples: None,
            tracks: None,
            reason: Some(Why::TooDifferent),
            left_out: None,
            settles: false,
        };
        let rep = |confidence, reason, settles| EntryResult {
            status: EntryKind::Repairable,
            confidence,
            offset: Some(0),
            samples: Some(957),
            tracks: Some(vec![3, 4]),
            reason,
            settles,
            ..not.clone()
        };
        assert_eq!(
            weak_entries,
            [not.clone(), rep(1, Some(Why::TooFewRips), false)]
        );
        assert_eq!(two.entries(), [not.clone(), rep(2, None, true)]);
        assert_eq!(
            serde_json::to_value(&two.entries()[0]).unwrap(),
            serde_json::json!({
                "status": "not_repairable", "confidence": 4, "offset": null,
                "samples": null, "tracks": null, "reason": "too_different",
                "left_out": null, "settles": false,
            })
        );
    }

    #[test]
    fn exact_matches_dont_vouch_for_the_ends_of_the_disc() {
        // Three tracks; CTDB's CRC32 leaves out 5880 frames at the start
        // and 8232 at the end, AccurateRip 2940 at each end.
        let a = verified(&[0, 100_000, 200_000, 300_000], (5880, 300_000 - 8232));
        assert_eq!(a.entries()[0].left_out, Some((5880, 8232)));
        assert!(a.entries()[0].settles);
        // The last track reaches into the end CTDB doesn't check.
        assert_eq!(a.blind_tracks(&[(2, 0)]), vec![3]);
        assert_eq!(a.blind_tracks(&[(0, 0), (2, 0)]), vec![1, 3]);
        // A middle track is covered: CTDB vouches for audio AccurateRip
        // disputes, so the match stands.
        assert!(a.blind_tracks(&[(1, 0)]).is_empty());
        assert!(a.blind_tracks(&[(1, 0), (2, 0)]).is_empty());
        assert!(a.blind_tracks(&[]).is_empty());
        // A first track AccurateRip checks at an offset past CTDB's window.
        let a = verified(&[0, 100_000, 200_000], (2000, 200_000 - 8232));
        assert!(a.blind_tracks(&[(0, 0)]).is_empty());
        assert_eq!(a.blind_tracks(&[(0, -1000)]), vec![1]);
        // No exact match: nothing to weigh.
        let mut a = a;
        a.statuses.clear();
        assert!(a.blind_tracks(&[(0, -1000)]).is_empty());
    }

    fn crc(bytes: &[u8]) -> u32 {
        let mut c = Crc32::new();
        c.update(bytes);
        c.value()
    }

    #[test]
    fn crc_by_frames_matches_by_bytes() {
        let frames: Vec<u32> = (0..37u32)
            .map(|i| i.wrapping_mul(0x9e37_79b9) ^ 0x5bd1_e995)
            .collect();
        for len in [0, 1, 2, 3, 36, 37] {
            let bytes: Vec<u8> = frames[..len].iter().flat_map(|f| f.to_le_bytes()).collect();
            let mut c = Crc32::new();
            c.update_frames(&frames[..len]);
            assert_eq!(c.value(), crc(&bytes), "{len} frames");
        }
        assert_eq!(crc(b"123456789"), 0xcbf4_3926);
    }

    /// A 16-bit stereo 44.1 kHz WAV file of `pcm`.
    fn wav(path: &Path, pcm: &[i16]) {
        let data = (pcm.len() * 2) as u32;
        let mut out = b"RIFF".to_vec();
        out.extend((36 + data).to_le_bytes());
        out.extend(b"WAVEfmt ");
        for v in [16u32, 0x0002_0001, 44100, 44100 * 4, 0x0010_0004] {
            out.extend(v.to_le_bytes());
        }
        out.extend(b"data");
        out.extend(data.to_le_bytes());
        out.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn refuses_to_repair_a_changed_file() {
        let dir = std::env::temp_dir().join(format!("cdverify-repair-crc-{}", std::process::id()));
        let out = dir.join("out");
        std::fs::create_dir_all(&dir).unwrap();
        let tracks: Vec<PathBuf> = (1..=2).map(|n| dir.join(format!("{n:02}.wav"))).collect();
        let len = SECTOR_FRAMES as usize * 4 * 2;
        for (n, path) in tracks.iter().enumerate() {
            let pcm: Vec<i16> = (0..len).map(|i| (i * 31 + n * 7) as i16).collect();
            wav(path, &pcm);
        }
        let job = AlbumJob {
            dir: dir.clone(),
            title: String::new(),
            tracks: tracks.iter().map(|p| crate::scan::probe_track(p)).collect(),
            hidden: None,
        };
        let mut pass = Pass::from_entries(track_bounds(&job).unwrap(), Vec::new(), OLD_STRIDE);
        let notes = decode::decode_album(&job.tracks, false, |_, f| pass.push(f));
        let mut analysis = pass.finish(&notes, &Db::new()).unwrap();
        // A fix in track 2.
        let word = (analysis.bounds[1] * 2 + 5) as usize;
        analysis.plan = Some((2, 0, vec![Fix { word, diff: 1 }]));
        let (written, _) = write_repaired(&job, &analysis, &out, &mut |_| {}).unwrap();
        assert_eq!(written, [out.join("02.wav")]);

        // Same length, different audio.
        let pcm: Vec<i16> = (0..len).map(|i| (i * 31 + 8) as i16).collect();
        wav(&tracks[1], &pcm);
        let err = write_repaired(&job, &analysis, &out, &mut |_| {}).unwrap_err();
        assert!(
            err.to_string().contains("changed since it was checked"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crc32_known_value() {
        assert_eq!(crc(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn crc32_frames_match_bytes() {
        let frames: [u32; 5] = [
            0x0000_0000,
            0xdead_beef,
            0x0102_0304,
            0xffff_ffff,
            0x8000_7fff,
        ];
        let (mut a, mut b) = (Crc32::new(), Crc32::new());
        for f in frames {
            a.update(&f.to_le_bytes());
            b.update_frame(f);
            assert_eq!(a.value(), b.value());
        }
    }

    #[test]
    fn crc32_segment_from_prefixes() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let (a, b) = (123, 871);
        let seg = crc(&data[a..b]);
        let derived = crc(&data[..b]) ^ crc32_shift(crc(&data[..a]), (b - a) as u64);
        assert_eq!(derived, seg);
    }

    #[test]
    fn crc32_of_corrected_data() {
        let data: Vec<u8> = (0..400u32).map(|i| (i * 13) as u8).collect();
        let mut fixed = data.clone();
        fixed[100] ^= 0x5a;
        fixed[101] ^= 0x01;
        let diff = crc32_raw(0, &[0x5a, 0x01]);
        assert_eq!(
            crc(&fixed),
            crc(&data) ^ crc32_shift(diff, (400 - 102) as u64)
        );
    }
}
