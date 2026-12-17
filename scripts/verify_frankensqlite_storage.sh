#!/usr/bin/env bash
# Reproducible verification harness for Dicklesworthstone/frankenterm#164:
#   1. Clean embedded graph check for `frankenterm-frankensqlite`:
#      - Zero bundled C SQLite (`rusqlite` / `libsqlite3-sys`)
#      - Single unified `asupersync` version (`0.6.2`)
#   2. Pure-Rust `frankenterm-frankensqlite` unit tests + clippy `-D warnings`
#   3. Live `frankenterm-core` FrankenSQLite backend + recorder unit tests
#   4. Shipped `ft` binary E2E acceptance suite (AT1, AT2, AT3)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

echo "=== 1. Embedded dependency graph check (zero bundled C SQLite, single asupersync) ==="
TREE_OUT="$(cargo tree --locked -p frankenterm-frankensqlite -e normal)"
if printf '%s\n' "$TREE_OUT" | grep -Eq '\b(rusqlite|libsqlite3-sys)\b'; then
  echo "FAIL: forbidden C SQLite crate found in frankenterm-frankensqlite normal dependency graph!" >&2
  printf '%s\n' "$TREE_OUT" | grep -E '\b(rusqlite|libsqlite3-sys)\b' >&2
  exit 1
fi
echo "PASS: 0 rusqlite / libsqlite3-sys edges in frankenterm-frankensqlite"

ASUPERSYNC_VERSIONS="$(cargo tree --locked -p frankenterm-frankensqlite -e normal -i asupersync | grep -E '^asupersync v' | sort -u)"
ASUPERSYNC_COUNT="$(printf '%s\n' "$ASUPERSYNC_VERSIONS" | sed '/^$/d' | wc -l | tr -d ' ')"
if [ "$ASUPERSYNC_COUNT" != "1" ]; then
  echo "FAIL: expected exactly 1 asupersync version in frankenterm-frankensqlite graph, got $ASUPERSYNC_COUNT:" >&2
  printf '%s\n' "$ASUPERSYNC_VERSIONS" >&2
  exit 1
fi
echo "PASS: single unified asupersync closure: $ASUPERSYNC_VERSIONS"

echo "=== 2. Pure-Rust frankenterm-frankensqlite unit tests + clippy ==="
cargo test --locked -p frankenterm-frankensqlite --lib
cargo clippy --locked -p frankenterm-frankensqlite --all-targets -- -D warnings

echo "=== 3. frankenterm-core live FrankenSQLite backend & recorder tests ==="
cargo test --locked -p frankenterm-core --no-default-features --features "vendored,frankensqlite-backend,frankensqlite-recorder" --lib storage_backend_frankensqlite_stub::tests
cargo test --locked -p frankenterm-core --no-default-features --features "vendored,frankensqlite-backend,frankensqlite-recorder" --lib bootstrap_opens_live_frankensqlite_and_refuses_corrupt_file_without_mutation
cargo test --locked -p frankenterm-core --no-default-features --features "vendored,frankensqlite-backend,frankensqlite-recorder" --lib storage_recorder_backend_toml_accepts_frankensqlite_when_wired

echo "=== 4. Shipped ft binary E2E acceptance suite (AT1, AT2, AT3) ==="
cargo test --locked -p frankenterm --test frankensqlite_live_e2e -- --nocapture

echo "=== ALL #164 VERIFICATION CHECKS PASSED ==="
