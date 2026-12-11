// SPDX-License-Identifier: GPL-3.0-or-later

//! `--json`: progress and results as JSON Lines on standard output, for
//! programs that run cdverify. The format is described in JSON.md.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use crate::app::Event;
use crate::verify::{AlbumResult, Stage};

/// Version of the event and album format. It goes up when a field is
/// removed or changes meaning; new fields don't change it.
pub const SCHEMA: u32 = 1;

/// Turns worker events into JSON lines.
#[derive(Default)]
pub struct Emitter {
    /// Per worker: the folder it's checking and the last progress sent
    /// (stage, percent). Progress arrives per decoded packet; one line per
    /// percent is plenty.
    active: HashMap<usize, (String, Option<(Stage, u32)>)>,
}

/// Set once standard output's reader has gone away (a closed pipe).
static READER_GONE: AtomicBool = AtomicBool::new(false);

/// Whether the reader has gone away: nothing more is printed, and the run
/// should stop (see `run_headless`).
pub fn reader_gone() -> bool {
    READER_GONE.load(Ordering::Relaxed)
}

/// Prints one event line. Standard output is line buffered, so each line
/// goes out as soon as it's complete.
pub fn emit(event: Value) {
    print(event);
}

/// Prints one line to standard output, as [`emit`] does, for --headless's
/// text output too.
pub fn print(line: impl std::fmt::Display) {
    use std::io::Write;
    if reader_gone() {
        return;
    }
    // A reader that has gone away wants nothing more: stop printing rather
    // than panic, as println! would.
    let mut out = std::io::stdout().lock();
    if let Err(e) = writeln!(out, "{line}").and_then(|()| out.flush())
        && e.kind() == std::io::ErrorKind::BrokenPipe
    {
        READER_GONE.store(true, Ordering::Relaxed);
    }
}

/// A stage's name in `progress` lines.
fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Check => "check",
        Stage::Offsets => "offsets",
        Stage::Realign => "realign",
        Stage::Repair => "repair",
    }
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The first line of every run.
pub fn hello(root: &Path, dirs: &[PathBuf], mode: &str, repair: Option<&Path>) -> Value {
    json!({
        "type": "hello",
        "schema": SCHEMA,
        "version": env!("CARGO_PKG_VERSION"),
        "root": path(root),
        "dirs": dirs.iter().map(|d| path(d)).collect::<Vec<_>>(),
        "mode": mode,
        "repair": repair.map(path),
    })
}

/// The last line of a run that got as far as writing its report.
pub fn finished(
    complete: bool,
    folders: usize,
    cached: usize,
    report: &Path,
    text: &Path,
) -> Value {
    json!({
        "type": "finished",
        "complete": complete,
        "folders": folders,
        "from_cache": cached,
        "report": path(report),
        "text_report": path(text),
    })
}

pub fn warning(message: &str) -> Value {
    json!({ "type": "warning", "message": message })
}

impl Emitter {
    /// The lines for `ev`, which is about to be handled by the app.
    /// `shown` filters albums the way the app's list does.
    pub fn lines(&mut self, ev: &Event, shown: impl Fn(&AlbumResult) -> bool) -> Vec<Value> {
        match ev {
            Event::Total(n) => vec![json!({ "type": "total", "folders": n })],
            Event::Started { worker, dir, label } => {
                self.active.insert(*worker, (path(dir), None));
                vec![json!({
                    "type": "started",
                    "worker": worker,
                    "dir": path(dir),
                    "label": label,
                })]
            }
            Event::Progress {
                worker,
                stage,
                frac,
            } => {
                let Some((dir, last)) = self.active.get_mut(worker) else {
                    return Vec::new();
                };
                // Each stage starts again from 0, and so can a stage that
                // runs again: a line for every change, not just rises.
                let pct = (frac.clamp(0.0, 1.0) * 100.0) as u32;
                if *last == Some((*stage, pct)) {
                    return Vec::new();
                }
                *last = Some((*stage, pct));
                vec![json!({
                    "type": "progress",
                    "worker": worker,
                    "dir": dir,
                    "stage": stage_name(*stage),
                    "fraction": f64::from(pct) / 100.0,
                })]
            }
            Event::Track {
                worker,
                dir,
                album,
                number,
                index,
                tracks,
                pass,
                phase,
            } => vec![json!({
                "type": "track",
                "worker": worker,
                "dir": path(dir),
                "album": album,
                "number": number,
                "index": index + 1,
                "tracks": tracks,
                "pass": pass,
                "phase": phase,
            })],
            // Only the TUI's `r` key starts these.
            Event::Repair { .. } => Vec::new(),
            Event::Done {
                worker,
                dir,
                from_cache,
                albums,
                other,
                ..
            } => {
                self.active.remove(worker);
                let dir = path(dir);
                // The same album checked in the other mode, if it was.
                let other_mode = |a: &AlbumResult| {
                    other
                        .iter()
                        .flatten()
                        .find(|o| o.title == a.title)
                        .and_then(|o| serde_json::to_value(o).ok())
                };
                let mut out: Vec<Value> = albums
                    .iter()
                    .filter(|a| shown(a))
                    .map(|a| match serde_json::to_value(a) {
                        Ok(album) => json!({
                            "type": "album",
                            "dir": dir,
                            "from_cache": from_cache,
                            "album": album,
                            "other_mode": other_mode(a),
                        }),
                        Err(e) => {
                            warning(&format!("{}: can't describe album {}: {e}", dir, a.title))
                        }
                    })
                    .collect();
                out.push(json!({
                    "type": "folder",
                    "worker": worker,
                    "dir": dir,
                    "from_cache": from_cache,
                }));
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn progress_is_sent_once_per_percent_and_stage_for_a_started_folder() {
        let mut e = Emitter::default();
        let all = |_: &AlbumResult| true;
        let progress = |stage, frac| Event::Progress {
            worker: 1,
            stage,
            frac,
        };
        // Not started yet: nothing to attach it to.
        assert!(e.lines(&progress(Stage::Check, 0.5), all).is_empty());
        e.lines(
            &Event::Started {
                worker: 1,
                dir: PathBuf::from("/music/a"),
                label: "a".into(),
            },
            all,
        );
        // A stage starting again from 0, like the next one, is sent too.
        let sent: Vec<_> = [
            (Stage::Check, 0.001),
            (Stage::Check, 0.004),
            (Stage::Check, 0.012),
            (Stage::Check, 0.0125),
            (Stage::Check, 1.0),
            (Stage::Check, 0.2),
            (Stage::Offsets, 0.2),
            (Stage::Offsets, 0.5),
        ]
        .into_iter()
        .flat_map(|(s, f)| e.lines(&progress(s, f), all))
        .map(|v| {
            let stage = v["stage"].as_str().unwrap_or("").to_owned();
            (stage, v["fraction"].as_f64().unwrap_or(-1.0))
        })
        .collect();
        let want = [
            ("check", 0.0),
            ("check", 0.01),
            ("check", 1.0),
            ("check", 0.2),
            ("offsets", 0.2),
            ("offsets", 0.5),
        ];
        assert_eq!(sent, want.map(|(s, f)| (s.to_owned(), f)));
    }

    #[test]
    fn done_lists_shown_albums_then_the_folder() {
        let mut e = Emitter::default();
        let dir = PathBuf::from("/music/a");
        let album = |title: &str| crate::verify::internal_error(&dir, title.into(), &"test");
        let done = Event::Done {
            worker: 0,
            dir: dir.clone(),
            stamps: None,
            from_cache: true,
            albums: vec![album("One"), album("Two")],
            other: Some(vec![album("Two"), album("One")]),
        };
        let lines = e.lines(&done, |a| a.title != "Two");
        let types: Vec<_> = lines
            .iter()
            .map(|v| v["type"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(types, ["album", "folder"]);
        assert_eq!(lines[0]["album"]["title"], "One");
        assert_eq!(lines[0]["other_mode"]["title"], "One");
        assert_eq!(lines[0]["from_cache"], true);
        assert_eq!(lines[1]["dir"], "/music/a");
    }
}
