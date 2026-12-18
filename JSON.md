# JSON output

`cdverify --json DIR` runs like `--headless`, but prints progress and results
on standard output as [JSON Lines](https://jsonlines.org/): one JSON object
per line, each with a `type` field. It's meant for programs that run
cdverify, such as a graphical front end. The report file (`--report`) is
written as usual at the end.

Lines appear as soon as there's something to say, so a program can show
progress while the run goes on. To cancel a run, end the process. The cache
is written when the run ends, so the results of a run that's ended aren't
kept: the next run checks those folders again.

## Versioning

The first line, `hello`, carries `schema`, the version of this format
(currently 1). It goes up when a field is removed or changes meaning. New
event types and new fields don't change it, so readers should ignore what
they don't know.

## Events

| `type` | When | Fields |
|---|---|---|
| `hello` | First line | `schema`, `version` (cdverify's), `root` (the library folder, canonicalized; with several, the folder they have in common), `dirs` (the folders given, canonicalized, without repeats and without folders inside another of them), `mode` (`ctdb-first`, `ar-first`, `ctdb-only` or `ar-only`), `repair` (the `--repair` folder or `null`) |
| `total` | Once the library has been scanned | `folders`: the number of folders to check |
| `started` | A worker starts checking a folder that isn't in the cache | `worker`, `dir`, `label` (`dir` relative to `root`) |
| `progress` | While a folder is checked, at most once per percent | `worker`, `dir`, `stage` (see below), `fraction` (0 to 1, for the whole folder) |
| `track` | While a folder is checked, each time decoding an album reaches a track, and each time writing a repaired copy starts on a file | `worker`, `dir`, `album` (its title), `phase` (`check` or `repair`), `number` (the track number), `index` (1-based) of `tracks`, `pass` (see below) |
| `album` | For each album found in a folder | `dir`, `from_cache`, `album` (see below), `other_mode` (the same album checked in the other mode, or `null`) |
| `folder` | A folder is done, after its `album` lines | `worker`, `dir`, `from_cache` |
| `warning` | Something went wrong that doesn't stop the run, such as a failed cache write | `message` |
| `finished` | Last line, once the report is written | `complete` (`false` if the workers stopped before every folder was checked), `folders`, `from_cache` (how many folders came from the cache), `report`, `text_report` (paths as given) |

In the `check` phase, `index` and `tracks` are the track's position in the
album, and `pass` counts the album's decodes: every check decodes it once
(pass 1); a second pass is rare (more pressing offsets to try, or a sample
slip to realign). To show which track is being read, follow pass 1.

In the `repair` phase, a repaired copy is being written: `index` and
`tracks` count the files to write (for separate tracks, the damaged
tracks), and `number` is the first track in the file. `pass` means
nothing there. A realigned repair decodes the album again to write it;
that decode isn't reported as `check` tracks. A file's line goes out when
work on it starts: decoding it, checking it's unchanged since the check, and
encoding the copy. The repair can still fail on that file (one edited since
the check, say); then no copy is put in place, and the album's result says
why. `progress` covers the whole folder.

`stage` is what the check of an album is doing: `check` (the first decode),
`offsets` (AccurateRip checksums at other pressings' offsets), `realign`
(realigning a sample slip) or `repair` (checking against CTDB's repair data,
or writing repaired copies). Each stage goes over the album's audio from the
start, so `fraction` goes back when one starts, or when a stage runs again.

Folders that come from the cache get no `started` or `progress` lines, only
their `album` lines and `folder`. With `--skip-non-cd`, albums that aren't
lossless 44.1 kHz/16-bit audio get no `album` line.

The exit status is 0 if every folder was checked and 1 otherwise. If the
reader closes standard output, the run stops: what was checked so far is
saved in the cache, and the exit status is 1 unless every folder was already
checked. If cdverify
can't start (a bad argument, a library folder that doesn't exist), or can't
write the report, it prints an error on standard error, without a `finished`
line.

## The other mode

Unless `--no-ctdb` or `--ctdb-only` is given, cdverify checks each album in
both modes (AccurateRip first, the default, and `--ctdb-first`) and caches both
results; see `--cache` in the README. `album` lines carry both: `album` is the
result in the run's mode (`hello`'s `mode`), `other_mode` the result in the
other one.

That matters most in CTDB-first mode (`--ctdb-first`): an album that matches
CTDB is accurate without AccurateRip's per-track results, which are in
`other_mode` (its tracks' `confidence` and `offset`, and `ar_offset`).

`other_mode` is `null` when the other mode wasn't checked: with `--no-ctdb`
or `--ctdb-only`, and for a folder whose other result isn't in the cache.

## Albums

`album` lines carry the same object as each entry of the JSON report:

| Field | Meaning |
|---|---|
| `title` | Album title (`Artist - Album`, from the tags or the folder name) |
| `album` | The album tag, or `null` |
| `album_artist` | The album artist tag, or `null`. `title` falls back to the track artist without it, which on a compilation is just one of many |
| `artist` | The track artist, if every track has the same one, else `null` (a compilation or a split release) |
| `dir` | The album's folder |
| `verdict` | `Accurate`, `RipErrors`, `Corrupted` (a file's audio doesn't match its FLAC MD5), `NotFound` or `CannotCheck` |
| `reason` | The verdict's explanation, in English, for people |
| `cannot_check` | Why the album can't be checked at all, for programs, or `null`: an object whose `code` says why (below), with that reason's fields. `reason` says the same in words |
| `disc_id`, `url` | The AccurateRip disc ID (`dBAR-….bin`) and its URL |
| `pressings` | Number of AccurateRip result blocks for the disc |
| `tracks` | Per-track results (see below) |
| `recheck` | The result may change on a later run, so it isn't cached |
| `cached` | Loaded from the results cache rather than checked this run |
| `mb_disc_id` | MusicBrainz disc ID of the reconstructed TOC |
| `mb_tag_mismatch` | A `MUSICBRAINZ_DISCID` tag that differs from `mb_disc_id` |
| `data_track` | Note on a data track or track 1 pregap, when one was found |
| `hidden_track` | The file of hidden track one audio (numbered 0, as whipper saves it), or `null`. It's left out of the album and not checked, since neither database covers it; its length is the pregap before track 1 |
| `ctdb_repair` | For rips with errors: whether CTDB knows the disc and has repair data |
| `ctdb_known` | CTDB has entries for this disc |
| `repair_outcome` | Result of the CTDB parity check, if one ran: `Verified` (matches a CTDB entry exactly), `Repairable`, `Repaired` (a repaired copy was written), `NotRepairable`, `Blind` (matches a CTDB entry exactly, but AccurateRip finds errors in tracks reaching into the start or end of the disc, which CTDB's checksum leaves out: CTDB can't confirm or repair them) or `Failed` |
| `ctdb_toc` | The disc's TOC in CTDB's notation |
| `repair` | What the CTDB check found, in English, for people |
| `diagnosis` | Explanation of a ripping error, such as a sample slip |
| `slip` | The sample slip `diagnosis` describes: `first` and `last` (0-based indexes of the affected tracks) and `shift` (samples) |
| `ctdb_first`, `ctdb_only`, `without_ctdb` | The mode the album was checked in |
| `offset_range` | `--offset-range` of the check |
| `ar_offset` | The pressing offset the tracks were judged at against AccurateRip, in samples (0 when no track matches at any offset), or `null` if this result's tracks weren't judged against AccurateRip. In CTDB-first mode, AccurateRip may still have been asked to back up a weak CTDB match (see `reason`); its per-track results are then in `other_mode` |
| `ctdb_match` | The CTDB entry the rip matches, or that its repair matches: `confidence` (how many submissions the entry has) and `offset` (where the rip lines up with it, in samples). `null` if the rip wasn't checked against CTDB's parity data or matches no entry |
| `ctdb_entries` | What the CTDB check found for each of the disc's CTDB entries, in any layout, in CTDB's order (see below). `null` if no check ran to the end, if the outcome comes from realigning a sample slip (the entries are for the audio as ripped), or if `--repair` wrote the copy from a cached plan without checking the album again |

Each entry of `tracks`:

| Field | Meaning |
|---|---|
| `number` | Track number |
| `path` | The track's file |
| `v1`, `v2` | AccurateRip v1 and v2 checksums of the track |
| `db_crc` | The matching AccurateRip checksum, or the most confident one if none matches |
| `confidence` | How many AccurateRip submissions match (v1 and v2 together) |
| `offset` | The pressing offset the track was judged at, in samples |
| `status` | `Accurate`, `AccurateTag` (from a dBpoweramp `ACCURATERIPRESULT` tag), `AccurateCtdb` (the whole rip matches CTDB), `LowConfidence`, `Mismatch`, `NotInDb`, `Corrupted` or `Unchecked` |
| `note` | A problem with the track, if any |
| `problem` | Why the track's file keeps the album from being checked, as in `cannot_check`, or `null` |
| `ctdb` | What CTDB says about the track, as CUETools shows it per track: `confidence` (how many of the disc's CTDB submissions have this track's audio: the confidence of each entry whose CRC32 for the track matches, at that entry's offset), `total` (all submissions for the disc), counted over the entries of the TOC that settles the check (see `ctdb_toc`; CTDB can know a disc in more than one layout), and for a repairable rip `repaired` (the same once the repair is applied, also before it's written) and `fixed` (samples the repair changes in this track; `repaired` is `null` and `fixed` 0 without a repair). `null` if the album wasn't checked against CTDB's parity data in CTDB-first mode, if no entry of that TOC gives track CRCs, or if the outcome comes from realigning a sample slip (the counts are for the audio as ripped) |

`cannot_check` codes, with their fields:

| `code` | Meaning |
|---|---|
| `lossy_format` | A lossy file (MP3, AAC, Opus, …) |
| `unsupported_format` | A lossless (or unknown) format cdverify can't decode, by its extension (APE, WavPack, TAK, …) |
| `cannot_decode` | A file that couldn't be opened; `error`: the decoder's error |
| `cue_misfit` | A CUE sheet (a file, or one in the audio's tags) doesn't fit the audio it describes |
| `not_cd_quality` | Not 44.1 kHz, 16-bit stereo: `sample_rate`, `bits`, `channels` (0 if it couldn't be read) |
| `unknown_length` | A track's length couldn't be read |
| `not_whole_sectors` | A track's length isn't whole CD sectors (588 samples) |
| `track_too_short` | A track is shorter than 5 CD sectors |
| `track_numbers` | The track numbers aren't 1 to the number of tracks |
| `incomplete` | Fewer tracks than the track total: `tracks`, `total` |
| `too_many_tracks` | More than 99 tracks |
| `too_long` | Longer than a CD can hold |

Each entry of `ctdb_entries`:

| Field | Meaning |
|---|---|
| `status` | `verified` (the rip matches the entry exactly), `repairable` (the rip can be corrected to match it) or `not_repairable` |
| `confidence` | How many submissions the entry has |
| `offset` | Where the rip lines up with the entry, in samples, as in `ctdb_match`; `null` when it doesn't line up |
| `samples`, `tracks` | For a repairable entry: how many samples a repair changes, and in which tracks (numbers) |
| `reason` | Why the rip isn't repaired to the entry, or `null`: `too_different` (it doesn't line up with the rip), `no_repair_data`, `outdone` (not looked at closely, as a more confident entry settles the check), `too_few_rips` (a repairable entry with fewer than 2 submissions, too few to trust over the rip), `too_much_damage`, `crc_fails` (the corrected audio doesn't match the entry's CRC32), `different_stride`, `no_crc`, `no_syndrome`, `parity_too_short` or `parity_mismatch` (unusable data from CTDB) |
| `left_out` | For an exact match: the frames at the start and at the end of the disc that the entry's CRC32 leaves out, so it can't vouch for them |
| `settles` | The check went by this entry: the one the rip matches, or the one its repair goes to (see `ctdb_match`) |

Checksums are unsigned 32-bit numbers. Missing values are `null`. Fields
added after a result was cached are `null` for that result until the album
is checked again (`--rescan`).

All offsets (`ar_offset`, `ctdb_match.offset`, each track's `offset`) have
the same sign: positive when the rip's audio is later than the database's,
as if it had been ripped with that many samples more read offset. A rip that
matches both databases has the same offset in both.
