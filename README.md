# ots-client

A small, standalone **OpenTimestamps** client in Rust — the official
[`opentimestamps`](https://github.com/opentimestamps) protocol with the
canonical calendar pool.

It can:

* **manually timestamp individual files** — `ots stamp <file>` writes
  `<file>.ots` next to the file;
* **keep completing any pending timestamps for as long as it runs** —
  `ots watch <file>...` polls each file's calendar and writes the upgraded
  `.ots` back to disk as soon as the commitment is anchored in Bitcoin;
* **keep directories' files timestamped and current** — `ots monitor <dir>`
  scans a directory for file changes since the last scan, verifies each
  changed file's timestamp, and makes a fresh one (retaining the old
  `.ots` as a backup) if verification fails.

Design notes
------------

The construction faithfully follows the official client
(`opentimestamps/opentimestamps-client`, Python) for the single-file case:

1. `sha256(file)` is recorded in the `.ots` header — the same digest the
   official `ots verify` compares.
2. A fresh **16-byte random nonce** is appended, then SHA-256'd — exactly
   like the official `nonce_timestamp()`, so identical files don't
   correlate. The commitment submitted to the calendars is
   `sha256(sha256(file) || nonce)`.
3. Calendars that accept the commitment are merged into the `.ots` as
   attestation branches — the file mirrors the calendar's merkle-tree
   structure byte-for-break (the `opentimestamps` crate does parsing and
   serialization, so files round-trip exactly as the reference
   implementation parses them).

Chain verification — checking the Bitcoin block header itself — is **not**
performed: the tool reports Bitcoin attestations structurally, like the
official client's `--no-bitcoin` mode. Use the official `ots verify` for a
full check against a Bitcoin node.

The wire format follows the reference implementation's construction, so files
created here parse in the official tools. Byte-for-byte identical output is
not guaranteed (branch ordering may differ); both files are valid `.ots`
files that verify the same way.

Build
-----

```sh
cargo build --release
```

The binary is `target/release/ots` (debug: `target/debug/ots`).

Commands
--------

```
ots stamp   <file> [--ots <path>] [--calendars <list>] [--force] [--json]
ots status  <file> [--ots <path>] [--json]
ots upgrade <file> [--ots <path>] [--json]
ots verify  <file> [--ots <path>] [--json]
ots watch   <path>... [--once] [--exit-when-complete] [--interval <secs>]
ots monitor <dir>... [--once] [--interval <secs>] [--calendars <list>]
```

### Manual timestamping

```sh
ots stamp report.pdf         # writes report.pdf.ots
ots status report.pdf        # shows digest match + pending calendars
ots upgrade report.pdf       # try to complete now (exit 3 while pending)
```

`stamp` refuses to overwrite an existing `.ots` unless `--force` is passed.
Default calendars: `https://a.pool.opentimestamps.org` and
`https://b.pool.opentimestamps.org`. Use `--calendars` to add or replace
them (comma-separated or repeated).

### Keep directories current (`monitor`)

```sh
ots monitor documents/          # scan recursively
ots monitor documents/ --once   # single pass, then exit
```

Each pass, every file in the watched directory is compared against the
last scan — by size and mtime first (unchanged files are never re-read),
then by content hash. For every file whose content changed (or that is
new, or whose `.ots` is missing/corrupt), the timestamp is verified and
if verification fails:

* the old `.ots` is renamed to `<file>.ots.bak.<UTC timestamp>` (retained,
  never deleted), and
* a fresh timestamp is created and installed as the file's `.ots`.

Files that were deleted are dropped from the state (their `.ots` files are
left in place). The state lives in a hidden `.ots-monitor-state.json` inside
the watched directory (skipped by all walks), updated atomically after each
pass. Exit codes: `0` = every watched file is verified or was
stamped/re-stamped; `1` = errors (read/stamp/write failures — the failed
file is kept in the state so the next pass retries it); `2` = nothing to
watch.

### Auto-complete while running (`watch`)

```sh
ots watch documents/          # watch a directory recursively
ots watch report.pdf notes/   # any mix of files, .ots files and directories
```

Each pass, every watched file's `.ots` is verified and re-queried against
its calendar. If a commitment has been anchored in Bitcoin, the `.ots` is
rewritten atomically and the file is reported complete.

* `--once` — run exactly one pass, then exit.
* `--exit-when-complete` — exit once every watched target is complete.
* `--interval <secs>` — seconds between passes (default 300).
* `--timeout <secs>` — per-request HTTP timeout (default 30).

Exit codes: `0` = all complete, `3` = still pending, `1` = errors,
`2` = nothing to watch, `4` is not used. `watch` runs forever until
interrupted (Ctrl-C) unless `--once` or `--exit-when-complete` is given.

*Hidden files and `.ots` files themselves are skipped during directory
walks* (including atomic-write temp files).

JSON output: `--json` on `stamp`, `status`, `upgrade`, and `verify` prints
a single JSON object on stdout for scripting.

Status / exit codes:

| Command  | 0                     | 3                  | 1                          |
| -------- | --------------------- | ------------------ | -------------------------- |
| `status` | digest matches        | —                  | mismatch / parse error     |
| `verify` | complete + match      | match, unconfirmed | mismatch / parse error     |
| `upgrade`| completed             | still pending      | error                      |
| `monitor`| all verified/stamped  | —                  | errors                     |

Tests
-----

```sh
cargo test                  # unit + end-to-end (mock calendar, offline)
./test/ots_test.sh          # offline CLI smoke tests (10 checks)
```

Monitor integration tests (new-file stamp, unchanged pass-through,
content-change re-stamp with backup retention, deletion, corrupt-`.ots`
repair) live in `tests/monitor_e2e.rs` and run against the same in-process
mock calendar.

The end-to-end tests spin up an in-process mock calendar and exercise the
real HTTP code paths — no network needed. Live verification against the
canonical calendars is manual: `ots stamp <file>` then `ots upgrade
<file>`.

Development layout
------------------

```
src/ots.rs      core protocol — stamp / inspect / upgrade
src/watch.rs    daemon loop — collect targets, run passes, write results
src/main.rs     clap CLI
tests/e2e.rs    mock-calendar end-to-end tests
test/ots_test.sh  offline CLI smoke tests
examples/       make-fixture (offline pending-stamp generator), dump-ots
```
