# cdverify

A simplified, terminal version of PerfectTUNES' AccurateRip checker. It scans a
music library, groups tracks into albums and verifies each album against the
[AccurateRip](http://www.accuraterip.com) database and the CUETools database
(CTDB), which can also repair rips with errors.

Results are grouped into the same four lists as PerfectTUNES, plus one for discs AccurateRip doesn't know:

| List | Meaning |
|------|---------|
| Tracks Corrupted | A file failed to decode or its FLAC MD5 doesn't match the audio |
| Ripping Errors | The disc is in AccurateRip but one or more tracks don't match |
| Accurately Ripped | Every track matches with at least `--min-confidence` |
| Not Found | The disc isn't in the AccurateRip database |
| Cannot Check | Lossy/unsupported/non-CD audio, incomplete album, tracks below `--min-confidence`, or a failed lookup |

## Install

Each [release](../../releases) has static binaries (no dependencies):

| Archive | For |
|---------|-----|
| `linux-amd64` | 64-bit x86 PCs |
| `linux-armv6` | Raspberry Pi 1 / Zero |
| `linux-armv7` | 32-bit ARMv7 with NEON (Raspberry Pi 2, 32-bit OS on Pi 3/4, most 32-bit ARM boards and NASes) |
| `linux-aarch64` | 64-bit ARM (Raspberry Pi 3/4/5, ARM servers) |
| `windows-x64` | 64-bit Windows 10/11 (`.zip`) |

```
tar xzf cdverify-*-linux-amd64.tar.gz
./cdverify-*-linux-amd64/cdverify ~/Music
```

Or build from source with `cargo build --release`. Repairs use the `flac`
command when it's installed, for the best compression; otherwise the built-in
encoder.

Releases are built by GitHub Actions when a `v*` tag is pushed
(`git tag v0.1.0 && git push origin v0.1.0`).

## Usage

```
cargo run --release -- ~/Music
```

Several folders can be given at once (`cdverify ~/Music /mnt/share/Music`); one
run checks them all, sharing its worker threads. Labels in the lists and the
layout under `--repair` are then relative to the folder they have in common.

Keys: `←/→`, `Tab` or `1`–`5` switch list · `↑/↓` select · `PgUp/PgDn` page through
albums · `c` copy the album's MusicBrainz URL · `r` repair · `e` export report ·
`q` or Ctrl+C quit. `Esc` only clears the status message.

Copying uses the Windows clipboard on Windows and `wl-copy` on Wayland,
otherwise the terminal's clipboard via OSC 52.
Omarchy's Super+C doesn't reach the app: in a terminal it becomes
Ctrl+Shift+C, which the terminal handles itself.

Mouse: click a list name or an album to select it. The wheel moves through albums over the album list and scrolls the tracks over the details pane. With mouse capture on, use Shift+drag to select text in most terminals.

Options:

- `--min-confidence N`: require confidence N (use 2 if you submit your own rips). This also applies to `ACCURATERIPRESULT` tags: an album whose tags report a lower confidence is decoded and checked.
- `--no-tag`: ignore dBpoweramp `ACCURATERIPRESULT` tags and always decode.
- `--offset-range N`: pressing-offset search range in samples (default 2939, 0 disables it).
- `--skip-non-cd`: hide lossy and non-44.1 kHz/16-bit albums.
- `--threads N`: number of worker threads (default: number of CPUs).
- `--report PATH`: report path (JSON plus a `.txt` summary).
- `--headless`: no TUI. Prints one line per album and writes the report at the end. Exits with status 1 if the run stopped before every folder was checked.
- `--json`: like `--headless`, but prints progress and results as JSON Lines, for programs that run cdverify. See [JSON.md](JSON.md).
- `--no-ctdb`: don't contact the CUETools database (no layout lookups or repair-data checks).
- `--ctdb-first`: use CTDB as the primary source. By default AccurateRip comes first: every album AccurateRip knows gets its verdict, and only albums it doesn't know (or can't be reached for) get CTDB's. With `--ctdb-first`, albums whose audio matches a CTDB entry exactly are accurate; only the rest are checked against AccurateRip, and those that match neither land in Ripping Errors (with CTDB's repair verdict). Albums CTDB doesn't know (or can't be reached for) get AccurateRip's verdict. Either way, an album is only in Ripping Errors if the database deciding it says so. `--no-ctdb` implies AccurateRip only.
- `--ctdb-only`: check against CTDB alone, never asking AccurateRip. Albums matching a CTDB entry are accurate, those that don't are Ripping Errors (with CTDB's repair verdict), and albums CTDB doesn't know are Not Found. CTDB judges whole discs, so there are no per-track results (tracks a repair would change are marked) and no sample slip detection, which needs AccurateRip's per-track offsets. Its results are cached in place of the default mode's.
- `--repair DIR`: write repaired copies of every repairable album under `DIR` during the scan, mirroring the library's folders (see Repair below). The library itself is never modified. An album checked earlier without `--repair` (and unchanged since) is repaired from the corrections that check worked out, which are kept in the results cache, so it isn't decoded again to work them out. In the default mode, an album found repairable during the same run is usually written from its corrections too, rather than checked a second time. Albums repairable only once a sample slip is realigned are checked again.
- `--rescan`: re-verify every folder and ignore cached results (the cache is still updated).
- `--cache PATH`: results cache location (default `~/.cache/cdverify/cache.json`, or `%LOCALAPPDATA%\cdverify\cache.json` on Windows). Each run caches results for both the default (AccurateRip first) and `--ctdb-first` mode (unless `--no-ctdb` is given), so switching modes doesn't re-verify. The AccurateRip and CTDB checks are shared between the two, costing at most one extra decode per album, but every run asks CTDB about each album and computes its parity, and downloads CTDB's repair data (up to a few MB) for albums that differ from a CTDB entry. Use `--no-ctdb` to skip all of that. Entries for folders that are gone from the scanned folders are dropped at the end of a complete run.

## How it works

- **Albums.** Each folder of audio files is split into albums by its ALBUM and DISCNUMBER tags. Tracks are ordered by TRACKNUMBER, or by file name when that tag is missing. An album must be complete: tracks numbered 1..n, matching TRACKTOTAL when present. A track 0 of whole CD sectors before track 1 is hidden track one audio in a file of its own (as whipper saves it): it isn't checked, since neither database covers it, but its length places track 1 on the disc.
- **CD images.** A single file holding a whole disc is split into tracks by its CUE sheet: a FLAC `CUESHEET` block, a `CUESHEET` tag (foobar2000, CUETools), or a `.cue` file next to it that names it or shares its name. The sheet also gives any pregap before track 1 (hidden track one audio), so the disc ID needs no guessing for it. Repair writes a corrected copy of the whole image, keeping its metadata; copy an external `.cue` alongside it yourself.
- **Disc ID.** The TOC is rebuilt from the track lengths, with track 1 at LBA 0. That gives the AccurateRip disc IDs and the `dBAR-…bin` URL.
- **Checksums.** Each track's v1 and v2 checksums are computed and compared with every pressing in the database response.
- **MusicBrainz.** The same TOC gives the MusicBrainz disc ID, shown as a `musicbrainz.org/cdtoc/…` link listing the releases with that TOC. A `MUSICBRAINZ_DISCID` tag that disagrees with it is flagged, which usually means a wrong or incomplete album grouping. A CD can be in AccurateRip but have no disc ID submitted to MusicBrainz.
- **Discs whose TOC the files don't reveal.** On Enhanced CDs (data after the audio) and mixed-mode game CDs (data track 1), AccurateRip's ID depends on the data track, which the audio files don't contain. The same goes for discs whose track 1 starts after a pregap that rippers leave out. If the audio-only ID is unknown or doesn't fully match, the tool asks the [CUETools database](http://db.cuetools.net) for full TOCs of discs with the same audio tracks. It retries with each layout found and keeps the best fit. Only the TOC is sent. On a data-first disc, AccurateRip numbers its entries by disc track, so the last audio track has no entry and can't be verified. Such an album still counts as accurate if every other track matches.
- **Repair.** Albums with ripping errors are checked against CTDB automatically during the scan. The tool notes whether CTDB has the disc, then compares the rip with CTDB's parity data. The verdict then says whether the rip *matches CTDB exactly* (it's fine; AccurateRip just lacks that version of the disc), is *repairable*, or isn't. An exact match outvotes AccurateRip when its confidence is at least 2 and higher than that of every AccurateRip checksum the rip disagrees with: the album is then accurate, as when a lone AccurateRip submission had read errors of its own. Its tracks show as accurate by CTDB, and the reason keeps what AccurateRip found. Press `r` on a repairable album to write a repaired copy, or pass `--repair DIR` to write them for every repairable album during the scan. The check works like this:
  1. Recomputes CTDB's Reed-Solomon parity for your rip (a port of CUETools' code, bit-compatible with CTDB).
  2. Finds the offset, downloads the repair data and works out the corrected samples.
  3. Accepts the fix only if the corrected audio's CRC32 matches CTDB's.
  4. Writes corrected copies of just the damaged tracks to `DIR` (default `~/accuraterip-repaired`), mirroring the library's folders. FLAC tags and pictures are kept.

  Repaired copies can be written for FLAC and WAV files only; AIFF and ALAC albums can be checked against CTDB, but not repaired. A repaired WAV file holds the audio only: chunks such as `LIST`/`INFO` or BWF metadata aren't carried over.

  Your library is never modified. It encodes with `flac` if installed, otherwise with the built-in encoder. Each written file is decoded again and compared before it's kept. Repair can fix damaged samples (up to about a second of damage in total). A *sample slip*, where the drive lost sync and added or dropped a few samples, shifts everything after it, which is far more than that; it shows up as accurate tracks on either side matching at different offsets. For a single slip, the tool finds where in the track it happened from CTDB's repair data, realigns the audio on the side with fewer tracks, and repairs the samples around the slip, writing the realigned tracks. It does the same for two slips around a stretch that lines up at yet another offset (seen by a track's frame-450 checksum), searching for both slip points together. That includes a track ripped on its own at a different offset from the rest of the disc, whose "slips" are at its start and end; the tool then reports it as such. A drive that loses sync over and over can leave several tracks shifted by a few samples, each as a whole or up to or from a point inside it. Then each mismatched track is tried at the shifts AccurateRip sees at 0:06: a track's AccurateRip checksum is a sum over its samples, so one pass gives it for every possible slip point, and a slip that lost no audio matches exactly. A track whose slip lost samples (so no checksum matches) is located with CTDB's repair data once the others are realigned, which also repairs the lost samples. The album realigned so must then match CTDB, or be repairable to it, and only tracks whose audio changes are written. If that fails, it points out the tracks to re-rip.
- **Pressing offsets.** If some tracks don't match, the tool computes the frame-450 checksum at every offset within ±range. Offsets where it matches the database get the full checksums recomputed at that offset. This finds rips of a different pressing of the same CD. A rip in one piece lines up at a single offset, so every track is judged at the offset most of them match at; a track that matches only at another offset is a mismatch (and, between accurate tracks, a sample slip). A disc can be in AccurateRip as several pressings at different offsets, so where tracks line up is only compared within a pressing.
- **Formats.** Decoding uses [Symphonia](https://github.com/pdeljanov/Symphonia): FLAC, WAV, AIFF, and ALAC in `.m4a`/`.mp4`.

## Results cache

Like PerfectTUNES, results are cached per folder so later runs only check what
changed. A folder is reused when all of its audio files have the same names,
sizes and modification times. Only final results are cached:

- Accurately Ripped albums.
- Ripping errors, with their CTDB repair verdict.
- Cannot Check albums for permanent reasons: lossy, not CD quality, or incomplete.

Not Found albums, corrupted tracks and failed lookups (AccurateRip or CTDB) are checked again on every run. The database gains submissions over time, and a corruption seen over a network share may be a temporary read error. A cached result is also re-checked when an Accurate track no longer meets `--min-confidence`, when it came from a tag and `--no-tag` is given, when `--offset-range` changed, when it was made with `--no-ctdb` and CTDB is now in use, when CTDB decided an album AccurateRip doesn't know and `--no-ctdb` is now given, when a sample slip was diagnosed by an older version, or when a repaired copy isn't in the current `--repair` folder.

## Limitations

- **Data-track discs without a CTDB entry.** The data track's length can't be inferred from audio files, so such an album shows up as Not Found or as ripping errors.
- **Pregaps.** A pregap before track 1 (sometimes with hidden audio) shifts the whole TOC. It's recovered through CTDB when CTDB knows the disc. If the pregap audio was ripped into track 1, the tracks no longer line up and the album can't be verified.
- **WavPack, APE, TAK, WMA.** Reported as "Cannot Check" because Symphonia can't decode them.
- **Plain HTTP.** AccurateRip and CTDB are only served over HTTP, as with other rippers. A repair is accepted only if it matches CTDB's CRC32, but that CRC comes from the same unauthenticated response, so someone able to tamper with your traffic could feed you a consistent but wrong "repair". Repaired copies never replace the originals.

## Development

Building needs Rust 1.100 or later.

CI runs `cargo fmt --check`, `cargo clippy --all-targets` (with
`CARGO_BUILD_WARNINGS=deny`, which also covers Cargo's own lints such as
unused dependencies), `cargo test`, [`cargo deny check`](https://github.com/EmbarkStudios/cargo-deny)
(advisories and licenses, see `deny.toml`) and a short fuzzing run.
`.cargo/config.toml` makes the resolver skip crate versions published less
than a week ago, so a compromised release has time to be caught before
`cargo update` picks it up.

The fuzz targets in `fuzz/` cover the parsers of untrusted input (AccurateRip
responses, CTDB XML, CUE sheets) and the parity decoder that repairs rips.
With [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) and a nightly
toolchain:

```
cargo +nightly fuzz run parity
```

## License

Copyright (C) 2026 Rosen Penev

GPL-3.0-or-later; see [LICENSE](LICENSE).

The CTDB parity and repair code (`src/parity.rs`, `src/repair.rs`) is a port of
[CUETools](https://github.com/gchudov/cuetools.net) (Copyright (C) 2008-2025
Gregory S. Chudov), whose Reed-Solomon implementation is after Masayuki
Miyazaki. CUETools is licensed GPL-2.0-or-later, which allows this port to be
distributed under GPL-3.0-or-later. It has to stay compatible with CTDB's data,
so it follows CUETools closely.

## Acknowledgements

- [AccurateRip](http://www.accuraterip.com) (Illustrate) for the rip database.
- [CTDB / CUETools](http://cue.tools) for the TOC database, parity data and the
  repair algorithm.
- [MusicBrainz](https://musicbrainz.org) and libdiscid for disc IDs and test
  vectors.
- [ARver](https://github.com/arcctgx/ARver) for a clear reference of the
  AccurateRip checksums.
