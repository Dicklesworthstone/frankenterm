#!/usr/bin/env bash
# End-to-end verification script for FrankenOS #166 (Legacy Terminal Oracle
# Isolation & Portable VT Differential Fixtures).
#
# Verifies BOTH profiles completely separately:
#   1. Portable consumer (`frankenterm-vt-fixtures`):
#      - Zero host windowing, native text/font libraries, Lua, SSH, bundled
#        SQLite, image decoding, libc/nix/rustix, or frankenterm-term in
#        `cargo tree --locked -p frankenterm-vt-fixtures`.
#      - Unit tests, acceptance tests, clippy `-D warnings`, reproducible
#        public consumer example (`vt_fixture_consumer`), and failing negative
#        control (`--failing-control` exiting non-zero with exact divergence).
#   2. Real host legacy reference (`frankenterm-term`) run separately:
#      - `vt_oracle_replay` (replays all committed portable fixtures across
#        chunk boundaries & real `TerminalCheckpointV3` recovery on Legacy and
#        PageGrid engines, plus negative control).
#      - `conformance` (full 410-case `vttest 2.7` + `esctest` baseline:
#        397 PASS, 13 XFAIL, 0 FAIL).
#      - `engine_differential` (differential harness + ddmin self-tests).

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== 1. Portable consumer dependency isolation audit (cargo tree -p frankenterm-vt-fixtures) ==="
TREE_OUT="$(cargo tree --locked -p frankenterm-vt-fixtures)"
printf '%s\n' "$TREE_OUT"

FORBIDDEN_PATTERN='(^|[[:space:]├└─│]+)(window|frankenterm-font|freetype|harfbuzz|fontconfig|cairo-rs|cairo-sys-rs|mlua|frankenterm-ssh|rusqlite|libsqlite3-sys|image|rav1e|ravif|frankenterm-term|termwiz|frankenterm-escape-parser|frankenterm-surface|frankenterm-cell|vtparse|libc|nix|rustix|openssl|tokio|asupersync|smol) v'
if printf '%s\n' "$TREE_OUT" | grep -Eq "$FORBIDDEN_PATTERN"; then
  echo "FAIL: forbidden host/renderer/native dependency detected in frankenterm-vt-fixtures!" >&2
  printf '%s\n' "$TREE_OUT" | grep -En "$FORBIDDEN_PATTERN" >&2
  exit 1
fi
echo "PASS: 0 forbidden host windowing, native text, Lua, SSH, SQLite, or legacy-VT dependencies."

echo "=== 2. Portable consumer unit tests, acceptance tests & clippy (--locked) ==="
cargo test --locked -p frankenterm-vt-fixtures --lib
cargo test --locked -p frankenterm-vt-fixtures --test vt_portable_consumer_acceptance
cargo clippy --locked -p frankenterm-vt-fixtures --all-targets -- -D warnings

echo "=== 3. Portable consumer reproducible example (acceptance mode) ==="
CONSUMER_OUT="$(cargo run --locked -p frankenterm-vt-fixtures --example vt_fixture_consumer)"
printf '%s\n' "$CONSUMER_OUT"
printf '%s\n' "$CONSUMER_OUT" | grep -q '"failed_cases": 0'
printf '%s\n' "$CONSUMER_OUT" | grep -q '"unrun_cases": 0'
printf '%s\n' "$CONSUMER_OUT" | grep -q '"pinned_public_total": 410'

echo "=== 4. Portable consumer failing negative control ==="
set +e
NEG_OUT="$(cargo run --locked -p frankenterm-vt-fixtures --example vt_fixture_consumer -- --failing-control)"
NEG_RC=$?
set -e
printf '%s\n' "$NEG_OUT"
if [ "$NEG_RC" -eq 0 ]; then
  echo "FAIL: --failing-control exited 0; expected non-zero!" >&2
  exit 1
fi
printf '%s\n' "$NEG_OUT" | grep -q '"failed_cases": 1'
printf '%s\n' "$NEG_OUT" | grep -q 'state_digest_hex mismatch'
echo "PASS: failing negative control exited $NEG_RC with exact divergence."

echo "=== 5. Real host legacy reference oracle run separately (frankenterm-term) ==="
cargo test --locked -p frankenterm-term --features use_serde --test vt_oracle_replay
cargo test --locked -p frankenterm-term --test conformance
if [ "${FT_SKIP_LONG_DIFFERENTIAL:-0}" != "1" ]; then
  cargo test --locked -p frankenterm-term --test engine_differential
fi

echo "=== #166 VT ORACLE ISOLATION VERIFICATION COMPLETE ==="
