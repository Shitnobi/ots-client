# ots-client

A small, standalone **OpenTimestamps** client in Rust — the official
[`opentimestamps`](https://github.com/opentimestamps) protocol with the
canonical calendar pool.

It can:

* **manually timestamp individual files** — `ots stamp <file>` writes the
  `.ots` next to the file (or, by default, in a shadow directory);
* **keep completing any pending timestamps for as long as it runs** —
  `ots watch <path>...` polls each file's calendar and writes the upgraded
  `.ots` back to disk as soon as the commitment is anchored in Bitcoin;
* **keep directories' files timestamped and current** — `ots monitor <dir>`
  scans a directory for file changes since the last scan, verifies each
  changed file's timestamp, and makes a fresh one (retaining the old
  `.ots` as a backup) if verification fails;
* **run that monitor as a daemon with a live status board** — `ots daemon
  start <dir>...` spawns a background daemon for the given directories and
  shows the status board (pass counts, current activity, recent log);
  closing the board detaches while the daemon keeps running; `ots daemon
  stop <dir>...` shuts the daemon down.

Design notes
------------

Concurrency: the monitor pass and the watch pass are built as bounded
parallel pipelines. Phase 1 walks the tree and skips files whose size +
mtime haven't changed (no hashing, no I/O). Phase 2 reads and hashes changed
files in parallel (rayon pool, `parallel_workers()` threads) and verifies
their `.ots`. Phase 3 stamps the failures, also in parallel — bounded by a
`Semaphore(parallel_workers())` across all files, so at most `parallel_workers()`
calendar submissions are in flight at once. `parallel_workers()` is
40% of available cores (strictly below 50%), capped at 8 — so the tool
leaves headroom for other work. State is only written after a pass, and
in atoms, including the `.ots` files themselves.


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
   structure (the `opentimestamps` crate does parsing and serialization,
   so files round-trip exactly as the reference implementation parses
   them).

Chain verification — checking the Bitcoin block header itself — is **not**
performed: the tool reports Bitcoin attestations structurally, like the
official client's `--no-bitcoin` mode. Use the official `ots verify` for a
full check against a Bitcoin node.

The wire format follows the reference implementation's construction, so
files created here parse in the official tools. Byte-for-byte identical
output is not guaranteed (branch ordering may differ); both files are
valid `.ots` files that verify the same way.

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
                                    [--no-shadow | --shadow-dir <name>]
ots status  <file> [--ots <path>] [--json] [--no-shadow | --shadow-dir <name>]
ots upgrade <file> [--ots <path>] [--json] [--no-shadow | --shadow-dir <name>]
ots verify  <file> [--ots <path>] [--json] [--no-shadow | --shadow-dir <name>]
ots watch   <path>... [--once] [--exit-when-complete] [--interval <secs>]
                                    [--no-shadow | --shadow-dir <name>]
ots monitor <dir>... [--once] [--interval <secs>] [--calendars <list>]
                                    [--no-shadow | --shadow-dir <name>]
ots daemon start <dir>... [--interval <secs>] [--timeout <secs>]
                                    [--calendars <list>]
                                    [--no-shadow | --shadow-dir <name>]
ots daemon status <dir>... [--no-shadow | --shadow-dir <name>]
ots daemon stop <dir>... [--no-shadow | --shadow-dir <name>]
ots batch  <dir>... [--once] [--interval <secs>] [--timeout <secs>]
                                    [--calendars <list>] [--threshold <n>]
                                    [--no-shadow | --shadow-dir <name>]
ots proof <file> [--output <path>] [--json] [--no-shadow | --shadow-dir <name>]
ots expand <dir>... [--yes] [--no-shadow | --shadow-dir <name>]
ots prune <dir>... --older-than <duration> --i-understand-proof-loss
                                    [--no-shadow | --shadow-dir <name>]
ots version <dir>... [--once] [--interval <secs>] [--keep-latest <n>]
                                    [--calendars <list>] [--no-shadow | --shadow-dir <name>]
```

### Shadow directories

By default every `.ots` file lives in a **shadow directory** inside the
managed directory — `<managed-root>/.ots-shadow/<relative-path>.ots` —
keeping the data directories clean. Hidden state files (`.ots-monitor-state.json`
for `monitor`, `.ots-daemon.json` / `.ots-daemon.log` for `daemon`) live in the
same shadow directory. `--no-shadow` disables the feature (beside-the-file);
`--shadow-dir <name>` changes the directory name (default `.ots-shadow`,
env: `OTS_SHADOW_DIR`). `--ots <path>` always overrides placement.

### Manual timestamping

```sh
ots stamp report.pdf         # shadow-mode: report.pdf.ots lands in
                             #  <parent>/.ots-shadow/report.pdf.ots
ots status report.pdf        # shows digest match + pending calendars
ots upgrade report.pdf       # try to complete now (exit 3 while pending)
```

`stamp` refuses to overwrite an existing `.ots` unless `--force` is passed.
Default calendars: `https://a.pool.opentimestamps.org` and
`https://b.pool.opentimestamps.org`. Use `--calendars` to add or replace them
(comma-separated or repeated).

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
`2` = nothing to watch. `watch` runs forever until interrupted (Ctrl-C)
unless `--once` or `--exit-when-complete` is given.

*Hidden files and `.ots` files themselves are skipped during directory
walks* (including atomic-write temp files and the shadow directory).

### Keep directories current (`monitor`) — batch mode by default

```sh
ots monitor documents/          # scan recursively (default: batch mode)
ots monitor documents/ --once   # single pass, then exit
ots monitor documents/ --no-batch   # force per-file stamping
```

**Batch mode is the default**: each pass collects new/changed files (same
cheap skip + parallel hash-verify as before). When the set of files
needing stamps reaches the `--threshold` (default 10), they are stamped
as ONE merkle-rooted batch — one calendar submission and one `.ots` for
the whole batch — exactly as described under `ots batch`
(see *Batch stamping* below). Below threshold (or with `--no-batch`),
files are stamped individually:

* the old `.ots` is renamed to `<file>.ots.bak.<UTC timestamp>` (retained), and
* a fresh timestamp is created and installed as the file's `.ots`.

`ots daemon start` uses the same logic by default (`--no-batch` to opt out).

Files that were deleted are dropped from the state (their `.ots` files are
left in place). The state lives in the shadow directory
(`<dir>/.ots-shadow/.ots-monitor-state.json`), rewritten atomically after
each pass. Exit codes: `0` = every watched file is verified or was
stamped/batched; `1` = errors; `2` = nothing to watch.

### Batch stamping (`ots batch` — alias for `ots monitor`)

`ots batch` is an alias for `ots monitor`. Batch-aware stamping is the
default in both, and in the `ots daemon` daemon. See *Keep directories
current (monitor) — batch mode by default* above.

With `--threshold <n>` (default 10), when the files needing stamps reach
**≥ n**, they are stamped as ONE merkle-rooted batch — one calendar
submission and one `.ots` for the whole batch — built
with no per-file nonces (the calendar only ever sees the batch root).
Below threshold, files are stamped individually (identical to
`ots monitor --no-batch`).

Every batch manifest records, per unique content:

- `msg0_hex` (sha256 of contents) + `leaf_hex` (sha256 of the msg0),
- `size`, `mtime_ns`,
- `paths` (all relative paths sharing that content — content-deduped).

Per-file proofs are NOT written during batching — they're extracted on
demand (`ots proof`) or in bulk (`ots expand`).

### Extracting proofs (`proof`)

```sh
ots proof path/to/file.txt             # writes <file>.ots (shadow dir)
ots proof path/to/file.txt --json
```

Looks up the file's content hash in the batch manifests, verifies the leaf
and root, and writes an ordinary per-file `.ots` — verifiable with the exact
same checks as everything else. Fails if the file is missing or its content
has changed since the batch was created.

### Expanding batches into per-file proofs (`expand`)

```sh
ots expand documents/                  # print estimate only
ots expand documents/ --yes            # write proofs
```

Iterates every manifest in the shadow directory, extracts a proof per unique
path, and prints the total proof bytes (and file count / stale-skip counts)
before doing anything. The `--yes` flag is REQUIRED to actually write.

### Pruning old batches (`prune`)

```sh
ots prune documents/ --older-than 30d  # prints a WARNING and aborts
ots prune documents/ --older-than 30d --i-understand-proof-loss
```

Batches are retained forever by default. `--older-than <dur>` selects which
batches to delete. **This requires `--i-understand-proof-loss`:** without it,
the CLI prints a danger banner (which batches will be deleted and the danger
of losing proofs) and refuses to proceed. Deleting old batches is irreversible —
files covered by them can be re-proven only by re-stamping (requires the files
to still exist and the calendars to work). Per-file `.ots` files written by
`ots expand` are NOT affected (they stand alone).

### Version tracking (`version`)

```sh
ots version documents/                  # scan recursively (foreground loop)
ots version documents/ --once           # single pass
ots version documents/ --keep-latest 5  # keep latest 5 versions (first always kept)
```

`ots version` is a content-addressed version store (git-annex style):

- **First copy is always retained** — no pruning window may drop the first
  version of any file. Only the latest N versions (default 10, flag
  `--keep-latest`) plus the first version of each file are kept.
- Content blobs are stored content-addressed under
  `<dir>/.ots-shadow/versions/<2-hex>/<sha256>` — shared across identical
  file contents, content-addressed.
- Each file's manifest entry (`.ots-shadow/versions.json`) records
  `path`, `first_version_recorded_unix`, and a list of `{msg0_hex, size,
  mtime_ns, recorded_unix}` per known version.
- **Static file types are excluded** entirely (archives, disk images,
  packages/binaries/fonts — see `src/version.rs` for the list).
- **Git repositories are excluded** from file versioning (git tracks the
  files); instead the current git reference (HEAD commit + tree + dirty
  flag) is written to `git-ref.json` and stamped as
  `.ots-shadow/git-ref.json.ots` — committing to the repo contents.
- **Versioned filesystems** (ZFS, Btrfs) stop ALL versioning for the
  directory — we print a banner and do nothing (detected via `stat -f`).
  Use the filesystem's native features for this. (Option `--no-versioned-fs-check`
  skips the check.)

Run with `--once` to do a single pass.

### Daemon mode (`daemon`)

```sh
ots daemon start <dir>...     # start (or re-attach) the daemon
ots daemon status <dir>...    # reattach to the live status board
ots daemon stop <dir>...      # shut the daemon down (TERM, then KILL)
```

`start` uses **batch mode by default** (same options as `ots monitor`).

`start` spawns the daemon as a detached background process (its state lives
in the shadow directory of the first watched directory: `.ots-daemon.json`
+ `.ots-daemon.log`) and attaches the **status board** showing the daemon's
current pass, activity, error/change counts and recent log lines.

* **Close the board**: `q`, `Esc` or `Ctrl-C` — detaches back to the shell
  while the daemon keeps running.
* **Re-attach**: run `ots daemon status <dir>` (the board comes back —
  it works only while the daemon is running; otherwise it reports the
  state and exits non-zero).
* **Shut down from the board**: press `s` — sends `TERM` to the daemon
  (falls back to `KILL` after 10 s), then detaches. `ots daemon stop <dir>`
  does the same from the shell.
* **Non-TTY environments** (pipes, cron, scripts): the board prints the
  current status once and exits — `status` prints the JSON-able summary
  and returns 0 when the daemon is running.

Exit codes: `start` = the board's code; `status` = 0 running, 3 not;
`stop` = 0 stopped, 3 not running.

JSON output: `--json` on `stamp`, `status`, `upgrade`, and `verify` prints
a single JSON object on stdout for scripting.

Status / exit codes:

| Command  | 0                     | 3                  | 1                          |
| -------- | --------------------- | ------------------ | -------------------------- |
| `status` | digest matches        | —                  | mismatch / parse error     |
| `verify` | complete + match      | match, unconfirmed | mismatch / parse error     |
| `upgrade`| completed             | still pending      | error                      |
| `monitor`| all verified/stamped  | —                  | errors                     |
| `daemon` | board detached/ready  | not running        | errors                     |

Tests
-----

```sh
cargo test                  # unit + end-to-end (mock calendar, offline)
./test/ots_test.sh          # offline CLI smoke tests (13 checks)
```

The end-to-end tests spin up an in-process mock calendar and exercise the
real HTTP code paths — no network needed. Live verification against the
canonical calendars is manual: `ots stamp <file>` then `ots upgrade
<file>`.

Development layout
------------------

```
src/ots.rs       core protocol — stamp / inspect / upgrade + shadow-path helpers
src/watch.rs     watch daemon — complete pending timestamps
src/monitor.rs   monitor — track file changes, re-stamp failures
src/daemon.rs    background daemon — status board + lifecycle
src/main.rs      clap CLI (global shadow flags)
tests/e2e.rs     stamp/upgrade e2e (mock calendar)
tests/monitor_e2e.rs  monitor e2e: new file, unchanged pass-through, change
                     re-stamp with backup retention, deletion, corrupt-.ots
                     repair, shadow-directory mode
tests/common/    shared mock calendar
test/ots_test.sh  offline CLI smoke tests
examples/       make-fixture (offline pending-stamp generator), dump-ots
```
