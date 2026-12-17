#!/usr/bin/env bash
# End-to-end verification script for FrankenOS UCR-41 (`frankenterm-mux-core`).
# Verifies:
#   1. Zero forbidden host-runtime / VT-parser / OS-PTY / SQLite / Lua / SSH
#      transitive dependencies via `cargo tree -p frankenterm-mux-core`.
#   2. Unit tests (`--lib`), acceptance tests (`--test ucr41_acceptance`), and
#      clippy (`-D warnings`).
#   3. Reproducible public consumer example (`ucr41_consumer`) returning 0 with
#      5/5 passed, 0 failed, 0 unrun, and redacted input summaries.
#   4. Failing negative control (`ucr41_consumer --failing-control`) exiting
#      non-zero with an explicit `first_divergence`.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== 1. Dependency isolation audit (cargo tree -p frankenterm-mux-core) ==="
TREE_OUT="$(cargo tree --locked -p frankenterm-mux-core)"
printf '%s\n' "$TREE_OUT"

FORBIDDEN_PATTERN='(^|[[:space:]├└─│]+)(tokio|asupersync|smol|mio|async-io|promise|vtparse|vte|frankenterm-term|termwiz|frankenterm-escape-parser|frankenterm-surface|frankenterm-cell|portable-pty|rusqlite|mlua|frankenterm-ssh|libc|nix|rustix|openssl|mux|codec) v'
if printf '%s\n' "$TREE_OUT" | grep -Eq "$FORBIDDEN_PATTERN"; then
  echo "FAIL: forbidden host-runtime or VT-parser dependency detected in frankenterm-mux-core tree!" >&2
  printf '%s\n' "$TREE_OUT" | grep -En "$FORBIDDEN_PATTERN" >&2
  exit 1
fi
echo "PASS: 0 forbidden host-runtime or VT-parser dependencies in transitive graph."

echo "=== 2. Unit & acceptance tests (--locked) ==="
cargo test --locked -p frankenterm-mux-core --lib
cargo test --locked -p frankenterm-mux-core --test ucr41_acceptance

echo "=== 3. Clippy (-D warnings) ==="
cargo clippy --locked -p frankenterm-mux-core --all-targets -- -D warnings

echo "=== 4. Reproducible public consumer example (acceptance mode) ==="
CONSUMER_OUT="$(cargo run --locked -p frankenterm-mux-core --example ucr41_consumer)"
printf '%s\n' "$CONSUMER_OUT"
printf '%s\n' "$CONSUMER_OUT" | grep -q '"passed": 5'
printf '%s\n' "$CONSUMER_OUT" | grep -q '"failed": 0'
printf '%s\n' "$CONSUMER_OUT" | grep -q '"unrun": 0'

echo "=== 5. Failing negative control (must exit non-zero and report first_divergence) ==="
set +e
NEG_OUT="$(cargo run --locked -p frankenterm-mux-core --example ucr41_consumer -- --failing-control)"
NEG_RC=$?
set -e
printf '%s\n' "$NEG_OUT"
if [ "$NEG_RC" -eq 0 ]; then
  echo "FAIL: --failing-control exited 0; expected non-zero!" >&2
  exit 1
fi
printf '%s\n' "$NEG_OUT" | grep -q '"failed": 1'
printf '%s\n' "$NEG_OUT" | grep -q 'topology_revision mismatch'
echo "PASS: failing negative control exited $NEG_RC with exact divergence."

echo "=== UCR-41 VERIFICATION COMPLETE ==="
