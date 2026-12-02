#!/usr/bin/env bash
# Offline smoke test for the ots CLI.
#
# Exercises the CLI's help, error handling and offline verification paths.
# Network-dependent flows (real stamps/upgrades against the live calendars)
# are covered by the Rust integration tests in tests/e2e.rs instead.
#
#   ./test/ots_test.sh
set -uo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OTS=${OTS:-$ROOT/target/debug/ots}

PASS=0
FAIL=0
ok()  { PASS=$((PASS + 1)); printf '  \033[32m✓\033[0m %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); printf '  \033[31m✗\033[0m %s\n' "$*"; }

TMP=$(mktemp -d "${TMPDIR:-/tmp}/ots-client-test.XXXXXX")
trap 'rm -rf "$TMP"' EXIT

echo "ots: $OTS"
echo

if [ ! -x "$OTS" ]; then
  echo "binary not found; run: cargo build" >&2
  exit 1
fi

# 1. Help works
"$OTS" --help >/dev/null 2>&1 && ok "--help exits 0" || bad "--help"
"$OTS" stamp --help >/dev/null 2>&1 && ok "stamp --help exits 0" || bad "stamp --help"
"$OTS" watch --help >/dev/null 2>&1 && ok "watch --help exits 0" || bad "watch --help"

# 2. Offline fixture + status
FIXDIR="$TMP/fixture"
mkdir -p "$FIXDIR"
echo "hello ots-client fixture" > "$FIXDIR/file.txt"
( cd "$ROOT" && cargo run -q --example make-fixture -- "$FIXDIR/file.txt" ) >/dev/null 2>&1

"$OTS" status "$FIXDIR/file.txt" >/dev/null 2>&1 \
  && ok "status accepts a pending .ots (digest matches)" \
  || bad "status on pending fixture"

"$OTS" status "$FIXDIR/file.txt" 2>&1 | grep -q "PENDING" \
  && ok "status reports PENDING" \
  || bad "status reports PENDING"

# 3. Verify exits 3 while unanchored, 0-ish only when complete
code=0
"$OTS" verify "$FIXDIR/file.txt" >/dev/null 2>&1 || code=$?
[ "$code" = "3" ] && ok "verify exits 3 while unanchored" || bad "verify exit code (got $code, want 3)"

# 4. Digest mismatch fails
echo "tampered" > "$FIXDIR/file.txt"
code=0
"$OTS" status "$FIXDIR/file.txt" >/dev/null 2>&1 || code=$?
[ "$code" != "0" ] && ok "status fails on tampered file" || bad "status should fail on tampered file"

# 5. Missing file: clear error, non-zero exit
code=0
"$OTS" status "$TMP/does-not-exist.txt" >/dev/null 2>&1 || code=$?
[ "$code" != "0" ] && ok "status fails on missing file" || bad "status should fail on missing file"

# 6. Watch: nothing to complete → exit 2
code=0
"$OTS" watch "$TMP/does-not-exist.txt" --once >/dev/null 2>&1 || code=$?
[ "$code" = "2" ] && ok "watch exits 2 when no targets found" || bad "watch exit code (got $code, want 2)"

# 6b. Monitor on a missing directory errors out clearly
code=0
"$OTS" monitor "$TMP/no-such-dir" --once >/dev/null 2>&1 || code=$?
[ "$code" != "0" ] && ok "monitor errors on missing directory" || bad "monitor should error on missing directory"

# 6c. Monitor passes through a file whose .ots is already valid (offline).
MONDIR="$TMP/monitor-pass"
mkdir -p "$MONDIR"
echo "monitor fixture" > "$MONDIR/fixture.txt"
( cd "$ROOT" && cargo run -q --example make-fixture -- "$MONDIR/fixture.txt" ) >/dev/null 2>&1
"$OTS" monitor "$MONDIR" --once 2>&1 | grep -q "verified" \
  && ok "monitor verifies an unchanged fixture file" \
  || bad "monitor should report verified for fixture"
code=0
"$OTS" monitor "$MONDIR" --once >/dev/null 2>&1 || code=$?
[ "$code" = "0" ] && ok "monitor exits 0 when everything is valid" || bad "monitor exit code (got $code, want 0)"

# 7. stamp refuses to overwrite an existing .ots without --force. This path
# must refuse *before* touching the network.
code=0
"$OTS" stamp "$FIXDIR/file.txt" --ots "$FIXDIR/file.txt.ots" >/dev/null 2>&1 || code=$?
[ "$code" != "0" ] && ok "stamp refuses to overwrite without --force" || bad "stamp should refuse overwrite"

echo
if [ "$FAIL" -eq 0 ]; then
  echo "ots-client offline test: $PASS passed, 0 failed"
  exit 0
else
  echo "ots-client offline test: $PASS passed, $FAIL failed"
  exit 1
fi
