// SPDX-License-Identifier: GPL-3.0-or-later

//! AccurateRip database lookup and response parsing.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::disc::DiscId;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Entry {
    pub confidence: u8,
    pub crc: u32,
    pub crc450: u32,
}

/// One block of the response: the results of one pressing/submission set.
#[derive(Debug, Clone, Serialize)]
pub struct Pressing {
    pub entries: Vec<Entry>,
}

pub type Pressings = Arc<Vec<Pressing>>;

/// Parses a `dBAR-*.bin` response. Blocks whose track count differs from the
/// queried disc are ignored.
pub fn parse(bytes: &[u8], ntracks: usize) -> Result<Vec<Pressing>> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < bytes.len() {
        if bytes.len() - p < 13 {
            bail!("truncated AccurateRip header");
        }
        let n = bytes[p] as usize;
        p += 13;
        if bytes.len() - p < n * 9 {
            bail!("truncated AccurateRip entries");
        }
        let (records, _) = bytes[p..p + n * 9].as_chunks::<9>();
        let entries = records
            .iter()
            .map(|&[confidence, c0, c1, c2, c3, d0, d1, d2, d3]| Entry {
                confidence,
                crc: u32::from_le_bytes([c0, c1, c2, c3]),
                crc450: u32::from_le_bytes([d0, d1, d2, d3]),
            })
            .collect();
        p += n * 9;
        if n == ntracks {
            out.push(Pressing { entries });
        }
    }
    Ok(out)
}

pub struct Db {
    pub(crate) agent: ureq::Agent,
    cache: Mutex<HashMap<String, Option<Pressings>>>,
    /// CTDB responses by URL; one album asks for the same TOC several times.
    ctdb: Mutex<HashMap<String, Vec<CtdbEntry>>>,
}

impl Db {
    pub fn new() -> Db {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .user_agent(concat!("cdverify/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Db {
            agent,
            cache: Mutex::new(HashMap::new()),
            ctdb: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `Ok(None)` when the disc is not in the database.
    pub fn lookup(&self, id: &DiscId) -> Result<Option<Pressings>> {
        let url = id.url();
        if let Some(hit) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&url)
        {
            return Ok(hit.clone());
        }
        let result = match self.agent.get(&url).call() {
            Ok(mut resp) => {
                let bytes = resp.body_mut().read_to_vec()?;
                Some(Arc::new(parse(&bytes, id.ntracks)?))
            }
            Err(ureq::Error::StatusCode(404)) => None,
            Err(e) => return Err(e.into()),
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(url, result.clone());
        Ok(result)
    }
}

/// A real disc layout that the audio files alone don't reveal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TocLayout {
    /// Enhanced CD: data track after the audio, at `start`; track 1 starts
    /// at `pregap` (0, or hidden track one audio before it).
    DataLast {
        pregap: u32,
        start: u32,
        leadout: u32,
    },
    /// Data track 1 (game CDs), with the audio starting at `audio_start`.
    DataFirst { audio_start: u32, leadout: u32 },
    /// Audio only, but track 1 starts at `start` after a pregap that wasn't ripped.
    Pregap { start: u32 },
}

/// Sectors on the longest disc worth considering (well past 99 minutes).
const MAX_SECTORS: u32 = 1 << 20;

/// Largest parity stride (in frames) accepted from CTDB; CTDB uses 5880.
pub const MAX_STRIDE: usize = 1 << 16;

/// One CTDB entry (a set of agreeing submissions) for a disc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtdbEntry {
    pub confidence: u32,
    pub toc: String,
    /// Has error-correction data that CUETools can use to repair a rip.
    pub has_parity: bool,
    /// CRC32 of the protected part of the disc audio.
    pub crc32: Option<u32>,
    /// Parity column width in frames.
    pub stride: Option<usize>,
    pub npar: Option<usize>,
    /// First column's syndrome (base64), used to find the offset.
    pub syndrome: Option<String>,
    /// Old entries: first column's parity (base64, npar 8).
    pub parity: Option<String>,
    /// Where the full parity file is.
    pub parity_url: Option<String>,
    /// CRC32 of each audio track over the same region as `crc32` (see
    /// [`crate::parity::crc_window`]), cut at the tracks' starts.
    pub track_crcs: Option<Vec<u32>>,
}

/// Queries CTDB by TOC (`start:start:…:leadout`, data tracks prefixed with
/// `-`). With `fuzzy`, discs with similar TOCs are returned too.
fn ctdb_lookup(db: &Db, toc: &str, fuzzy: bool) -> Result<Vec<CtdbEntry>> {
    let url = format!(
        "http://db.cuetools.net/lookup2.php?version=3&ctdb=1&fuzzy={}&metadata=none&toc={toc}",
        fuzzy as u8
    );
    if let Some(hit) = db.ctdb.lock().unwrap_or_else(|e| e.into_inner()).get(&url) {
        return Ok(hit.clone());
    }
    let entries = match db.agent.get(&url).call() {
        Ok(mut resp) => parse_ctdb_entries(&resp.body_mut().read_to_string()?),
        // An exact TOC CTDB doesn't know gets a 404 rather than an empty
        // document; treat it like an empty result.
        Err(ureq::Error::StatusCode(404)) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    db.ctdb
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(url, entries.clone());
    Ok(entries)
}

/// Pulls the attributes of each `<entry …>` tag out of a CTDB response. Not a
/// real XML parser: it relies on CTDB's fixed output (double-quoted attributes,
/// no `>` inside values), and a tag it can't read is skipped.
pub fn parse_ctdb_entries(xml: &str) -> Vec<CtdbEntry> {
    let mut out = Vec::new();
    for entry in xml.split("<entry").skip(1) {
        let entry = entry.split('>').next().unwrap_or_default();
        let attr = |name: &str| {
            let key = format!(" {name}=\"");
            let rest = &entry[entry.find(&key)? + key.len()..];
            Some(&rest[..rest.find('"')?])
        };
        let Some(toc) = attr("toc") else { continue };
        out.push(CtdbEntry {
            confidence: attr("confidence").and_then(|c| c.parse().ok()).unwrap_or(0),
            toc: toc.to_string(),
            has_parity: attr("hasparity").is_some_and(|p| !p.is_empty()),
            crc32: attr("crc32").and_then(|c| u32::from_str_radix(c, 16).ok()),
            track_crcs: attr("trackcrcs").and_then(|t| {
                t.split_whitespace()
                    .map(|c| u32::from_str_radix(c, 16).ok())
                    .collect()
            }),
            // These size the parity pass, so nonsense is dropped here.
            stride: attr("stride")
                .and_then(|s| s.parse().ok())
                .filter(|s| (1..=MAX_STRIDE).contains(s)),
            npar: attr("npar")
                .and_then(|s| s.parse().ok())
                .filter(|n| (1..=crate::parity::MAX_NPAR).contains(n)),
            syndrome: attr("syndrome").map(str::to_string),
            parity: attr("parity").map(str::to_string),
            parity_url: attr("hasparity").and_then(parity_url),
        });
    }
    out
}

/// Where to download an entry's `hasparity` from: a path on CTDB's server
/// or a URL on a CUETools host. Anything else (the response is plain HTTP)
/// is ignored rather than fetched.
pub fn parity_url(p: &str) -> Option<String> {
    if p.starts_with('/') && !p.starts_with("//") {
        return Some(format!("http://db.cuetools.net{p}"));
    }
    let rest = p
        .strip_prefix("http://")
        .or_else(|| p.strip_prefix("https://"))?;
    let host = rest.split(['/', '?', '#']).next()?;
    let ok = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        && (host == "cuetools.net" || host.ends_with(".cuetools.net"));
    ok.then(|| p.to_string())
}

/// The CTDB TOC string for our audio tracks laid out as `layout`.
pub fn ctdb_toc(offsets: &[u32], audio_end: u32, layout: Option<TocLayout>) -> String {
    let join = |base: u32| -> Vec<String> {
        offsets
            .iter()
            .chain(std::iter::once(&audio_end))
            .map(|o| (o + base).to_string())
            .collect()
    };
    let parts = match layout {
        None => join(0),
        Some(TocLayout::Pregap { start }) => join(start),
        Some(TocLayout::DataLast {
            pregap,
            start,
            leadout,
        }) => {
            let mut p = join(pregap);
            p.pop();
            p.extend([format!("-{start}"), leadout.to_string()]);
            p
        }
        Some(TocLayout::DataFirst {
            audio_start,
            leadout,
        }) => {
            let mut p = vec!["-0".to_string()];
            p.extend(join(audio_start));
            p.pop();
            p.push(leadout.to_string());
            p
        }
    };
    parts.join(":")
}

/// Asks CTDB for full TOCs of discs whose audio tracks start at `offsets`
/// (relative to the first) and end at `audio_end`, and returns each layout
/// other than the plain one, most confident first.
/// The layouts CTDB may know an album in besides the one a check looks up
/// first (`toc`), whose entries the check compares too if that one's don't
/// settle it (see `repair::Pass`).
#[derive(Debug, Clone)]
pub struct OtherLayouts {
    /// Where the album's tracks start, from 0, and where its audio ends.
    pub offsets: Vec<u32>,
    pub audio_end: u32,
    /// The layout an image's CUE sheet or a hidden track's file gives.
    pub known: Option<TocLayout>,
    pub toc: String,
    /// An exact match from at least this many submissions settles the
    /// check; a weaker one may be the rip's own submission.
    pub trust: u32,
}

impl OtherLayouts {
    /// The TOCs of the other layouts CTDB has entries for, at most four:
    /// the audio tracks alone, `known`, and those its entries show (a data
    /// track, a pregap, or both). Not a data track before the audio: its
    /// entries' audio sits elsewhere.
    pub fn tocs(&self, db: &Db) -> Vec<String> {
        let mut candidates: Vec<Option<TocLayout>> = vec![None, self.known];
        candidates.extend(
            ctdb_layouts(db, &self.offsets, self.audio_end)
                .unwrap_or_default()
                .into_iter()
                .map(Some),
        );
        let mut out: Vec<String> = Vec::new();
        for layout in candidates {
            if matches!(layout, Some(TocLayout::DataFirst { .. })) {
                continue;
            }
            let toc = ctdb_toc(&self.offsets, self.audio_end, layout);
            if toc == self.toc || out.contains(&toc) {
                continue;
            }
            if ctdb_repair_info(db, &toc).ok().flatten().is_some() {
                out.push(toc);
            }
            if out.len() == 4 {
                break;
            }
        }
        out
    }
}

pub fn ctdb_layouts(db: &Db, offsets: &[u32], audio_end: u32) -> Result<Vec<TocLayout>> {
    let entries = ctdb_lookup(db, &ctdb_toc(offsets, audio_end, None), true)?;
    Ok(layouts_from_entries(&entries, offsets, audio_end))
}

fn layouts_from_entries(entries: &[CtdbEntry], offsets: &[u32], audio_end: u32) -> Vec<TocLayout> {
    let mut found: Vec<(TocLayout, u32)> = Vec::new();
    for e in entries {
        if let Some(layout) = layout_from_toc(&e.toc, offsets, audio_end) {
            match found.iter_mut().find(|f| f.0 == layout) {
                // Confidences come unchecked off the network.
                Some(f) => f.1 = f.1.saturating_add(e.confidence),
                None => found.push((layout, e.confidence)),
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.1));
    found.into_iter().map(|f| f.0).collect()
}

/// CTDB's entries for exactly this TOC.
pub fn ctdb_exact(db: &Db, toc: &str) -> Result<Vec<CtdbEntry>> {
    Ok(ctdb_lookup(db, toc, false)?
        .into_iter()
        .filter(|e| e.toc == toc)
        .collect())
}

/// Downloads a CTDB parity file. These run to megabytes, so they get longer
/// than the agent's 20 s lookup timeout.
pub fn fetch(db: &Db, url: &str) -> Result<Vec<u8>> {
    Ok(db
        .agent
        .get(url)
        .config()
        .timeout_global(Some(Duration::from_secs(180)))
        .build()
        .call()?
        .body_mut()
        .with_config()
        .limit(16 << 20)
        .read_to_vec()?)
}

/// Standard base64 (CTDB attributes).
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|&c| c != b'=' && !c.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        // A lone trailing character can't encode a byte.
        if chunk.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= (val(c)? as u32) << (18 - 6 * i);
        }
        out.extend(n.to_be_bytes()[1..chunk.len()].iter());
    }
    Some(out)
}

/// CTDB's entries for exactly this TOC: total confidence and whether any
/// carries repair data. `None` if CTDB doesn't know the disc.
pub fn ctdb_repair_info(db: &Db, toc: &str) -> Result<Option<(u32, bool)>> {
    let entries: Vec<CtdbEntry> = ctdb_lookup(db, toc, false)?
        .into_iter()
        .filter(|e| e.toc == toc)
        .collect();
    Ok((!entries.is_empty()).then(|| {
        (
            entries
                .iter()
                .fold(0u32, |sum, e| sum.saturating_add(e.confidence)),
            entries.iter().any(|e| e.has_parity),
        )
    }))
}

/// Matches a CTDB TOC (`start:start:…:leadout`, data tracks prefixed with
/// `-`) against our audio tracks.
pub fn layout_from_toc(toc: &str, offsets: &[u32], audio_end: u32) -> Option<TocLayout> {
    let parts: Vec<&str> = toc.split(':').collect();
    let n = offsets.len();
    // Positions past any real disc are nonsense (and could overflow below).
    let num = |s: &str| s.parse::<u32>().ok().filter(|&v| v <= MAX_SECTORS);
    if audio_end > MAX_SECTORS {
        return None;
    }
    let audio_at = |parts: &[&str], base: u32| {
        parts
            .iter()
            .zip(offsets)
            .all(|(p, o)| num(p) == Some(o + base))
    };
    if parts.len() == n + 2 && parts[0] == "-0" {
        // Data track at 0, audio tracks, lead-out.
        let audio_start = num(parts[1])?;
        let leadout = num(parts[n + 1])?;
        (audio_at(&parts[1..], audio_start) && leadout == audio_start + audio_end).then_some(
            TocLayout::DataFirst {
                audio_start,
                leadout,
            },
        )
    } else if parts.len() == n + 2 {
        // Audio tracks (track 1 at 0, or after a pregap), data track, lead-out.
        let pregap = num(parts[0])?;
        let start = num(parts[n].strip_prefix('-')?)?;
        let leadout = num(parts[n + 1])?;
        (audio_at(&parts, pregap) && start >= pregap + audio_end && leadout > start).then_some(
            TocLayout::DataLast {
                pregap,
                start,
                leadout,
            },
        )
    } else if parts.len() == n + 1 {
        // Audio only: the same tracks shifted by a pregap before track 1.
        let start = num(parts[0])?;
        (start > 0 && audio_at(&parts, start) && num(parts[n])? == start + audio_end)
            .then_some(TocLayout::Pregap { start })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(n: u8, entries: &[(u8, u32, u32)]) -> Vec<u8> {
        let mut v = vec![n];
        v.extend_from_slice(&[0; 12]);
        for &(c, crc, f) in entries {
            v.push(c);
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&f.to_le_bytes());
        }
        v
    }

    #[test]
    fn parses_blocks() {
        let mut bytes = block(2, &[(5, 0x11223344, 0xaabbccdd), (3, 1, 2)]);
        bytes.extend(block(2, &[(1, 7, 8), (1, 9, 10)]));
        let p = parse(&bytes, 2).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].entries[0].confidence, 5);
        assert_eq!(p[0].entries[0].crc, 0x11223344);
        assert_eq!(p[0].entries[0].crc450, 0xaabbccdd);
        assert_eq!(p[1].entries[1].crc450, 10);
    }

    #[test]
    fn parses_ctdb_data_tracks() {
        let xml = r#"<ctdb>
 <entry confidence="16" crc32="1" toc="0:100:-11600:20000" trackcrcs="a b" />
 <entry confidence="1" toc="0:100:200" />
 <entry confidence="21" toc="0:100:-11600:20000" />
 <entry confidence="3" toc="0:100:-11600:19000" />
 <entry confidence="9" toc="0:150:-11600:20000" />
</ctdb>"#;
        assert_eq!(
            layouts_from_entries(&parse_ctdb_entries(xml), &[0, 100], 200),
            vec![
                TocLayout::DataLast {
                    pregap: 0,
                    start: 11600,
                    leadout: 20000
                },
                TocLayout::DataLast {
                    pregap: 0,
                    start: 11600,
                    leadout: 19000
                },
            ]
        );
    }

    #[test]
    fn parses_ctdb_track_crcs() {
        let xml = r#"<ctdb>
 <entry confidence="16" crc32="1" toc="0:100:200" trackcrcs="0a1b2c3d ffffffff" />
 <entry confidence="1" toc="0:100:200" trackcrcs="nonsense 1" />
 <entry confidence="2" toc="0:100:200" />
</ctdb>"#;
        let entries = parse_ctdb_entries(xml);
        assert_eq!(entries[0].track_crcs, Some(vec![0x0a1b2c3d, 0xffffffff]));
        assert_eq!(entries[1].track_crcs, None);
        assert_eq!(entries[2].track_crcs, None);
    }

    #[test]
    fn parses_ctdb_pregap() {
        let xml = r#"<ctdb>
 <entry confidence="1" toc="0:100:200" />
 <entry confidence="243" toc="37:137:237" />
 <entry confidence="2" toc="37:140:237" />
</ctdb>"#;
        assert_eq!(
            layouts_from_entries(&parse_ctdb_entries(xml), &[0, 100], 200),
            vec![TocLayout::Pregap { start: 37 }]
        );
    }

    #[test]
    fn parses_ctdb_leading_data_track() {
        let xml = r#"<ctdb>
 <entry confidence="10" toc="-0:5000:5100:5200" />
 <entry confidence="7" toc="-0:6000:6100:6200" />
 <entry confidence="9" toc="-0:6000:6150:6200" />
</ctdb>"#;
        assert_eq!(
            layouts_from_entries(&parse_ctdb_entries(xml), &[0, 100], 200),
            vec![
                TocLayout::DataFirst {
                    audio_start: 5000,
                    leadout: 5200
                },
                TocLayout::DataFirst {
                    audio_start: 6000,
                    leadout: 6200
                },
            ]
        );
    }

    #[test]
    fn parses_ctdb_parity() {
        let xml = r#"<ctdb>
 <entry confidence="483" hasparity="http://p.cuetools.net/11200" npar="16" toc="0:5:9" />
 <entry confidence="1" npar="8" parity="f/QC" toc="0:5:9" />
 <entry confidence="2" toc="0:5:9" />
</ctdb>"#;
        assert_eq!(base64_decode("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(base64_decode("Zm8=").unwrap(), b"fo");
        assert_eq!(base64_decode("Zm9vY"), None);
        let e = parse_ctdb_entries(xml);
        assert_eq!(
            e.iter()
                .map(|e| (e.confidence, e.has_parity))
                .collect::<Vec<_>>(),
            [(483, true), (1, false), (2, false)]
        );
    }

    #[test]
    fn parity_only_from_cuetools() {
        assert_eq!(
            parity_url("/parity/1").as_deref(),
            Some("http://db.cuetools.net/parity/1")
        );
        assert!(parity_url("http://p.cuetools.net/11200").is_some());
        assert!(parity_url("https://cuetools.net/x").is_some());
        assert!(parity_url("http://evil.example/x").is_none());
        assert!(parity_url("http://cuetools.net.evil.example/x").is_none());
        assert!(parity_url("http://evilcuetools.net/x").is_none());
        assert!(parity_url("http://x.cuetools.net@evil.example/").is_none());
        assert!(parity_url("//evil.example/x").is_none());
        assert!(parity_url("").is_none());
    }

    #[test]
    fn rejects_impossible_layouts() {
        let (offsets, end) = (&[0, 100][..], 200);
        // Data track before the audio ends, lead-out before the data track,
        // and positions past any disc.
        assert_eq!(layout_from_toc("0:100:-150:300", offsets, end), None);
        assert_eq!(layout_from_toc("0:100:-300:250", offsets, end), None);
        assert_eq!(layout_from_toc("0:100:-300:4294967295", offsets, end), None);
        assert_eq!(
            layout_from_toc("-0:4294967200:4294967300:99", offsets, end),
            None
        );
        assert_eq!(
            layout_from_toc("0:100:-300:400", offsets, end),
            Some(TocLayout::DataLast {
                pregap: 0,
                start: 300,
                leadout: 400
            })
        );
        // Hidden track one audio before track 1 and a data track after the
        // audio, both on one disc (Calexico, Feast of Wire).
        let both = TocLayout::DataLast {
            pregap: 50,
            start: 500,
            leadout: 600,
        };
        assert_eq!(layout_from_toc("50:150:-500:600", offsets, end), Some(both));
        assert_eq!(ctdb_toc(offsets, end, Some(both)), "50:150:-500:600");
        // The data track can't start inside the audio.
        assert_eq!(layout_from_toc("50:150:-200:600", offsets, end), None);
    }

    #[test]
    fn rejects_bad_ctdb_geometry() {
        let xml = r#"<ctdb>
 <entry confidence="1" stride="0" npar="0" toc="0:5:9" />
 <entry confidence="1" stride="5880" npar="99" toc="0:5:9" />
 <entry confidence="1" stride="5880" npar="16" toc="0:5:9" />
</ctdb>"#;
        let e = parse_ctdb_entries(xml);
        assert_eq!(
            e.iter().map(|e| (e.stride, e.npar)).collect::<Vec<_>>(),
            [(None, None), (Some(5880), None), (Some(5880), Some(16))]
        );
    }

    #[test]
    fn builds_ctdb_tocs() {
        let (offsets, end) = (&[0, 100][..], 200);
        assert_eq!(ctdb_toc(offsets, end, None), "0:100:200");
        assert_eq!(
            ctdb_toc(offsets, end, Some(TocLayout::Pregap { start: 37 })),
            "37:137:237"
        );
        assert_eq!(
            ctdb_toc(
                offsets,
                end,
                Some(TocLayout::DataLast {
                    pregap: 0,
                    start: 11600,
                    leadout: 20000
                })
            ),
            "0:100:-11600:20000"
        );
        assert_eq!(
            ctdb_toc(
                offsets,
                end,
                Some(TocLayout::DataFirst {
                    audio_start: 5000,
                    leadout: 5200
                })
            ),
            "-0:5000:5100:5200"
        );
        // Round trip through the parser.
        for layout in [
            TocLayout::Pregap { start: 37 },
            TocLayout::DataLast {
                pregap: 0,
                start: 11600,
                leadout: 20000,
            },
            TocLayout::DataFirst {
                audio_start: 5000,
                leadout: 5200,
            },
        ] {
            assert_eq!(
                layout_from_toc(&ctdb_toc(offsets, end, Some(layout)), offsets, end),
                Some(layout)
            );
        }
    }

    #[test]
    fn rejects_truncated() {
        let bytes = block(2, &[(5, 1, 2)]);
        assert!(parse(&bytes, 2).is_err());
    }
}
