#!/usr/bin/env bash
set -euo pipefail

# Reproducible end-to-end verification script for Dicklesworthstone/frankenterm#162
# ([FrankenOS UCR-17] Export portable robot, wait and redaction contracts).
#
# Verifies:
# 1. Embedded dependency graph closure (`cargo tree --locked -p frankenterm-robot-contracts -e normal`):
#    - Zero bundled C SQLite (`rusqlite`, `libsqlite3-sys`)
#    - Zero host session discovery (`frankenterm-core`, `frankenterm-client`, `mux`, `portable-pty`, `procinfo`, `wezterm-*`)
#    - Single unified `asupersync v0.6.2` version in closure
# 2. Pure no-default-features embedded build (`--no-default-features`)
# 3. Default feature build (`frankensqlite-journal`): unit + acceptance tests + clippy `-D warnings`
# 4. Reproducible consumer example (`ucr17_consumer`): pass (exit 0) + `--failing-control` (exit 1)
# 5. Real pinned `ft` CLI vs portable library parity (`crates/frankenterm/tests/ucr17_cli_parity.rs`)

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "=== [1/5] Embedded dependency graph & asupersync closure ==="
TREE_OUT="$(cargo tree --locked -p frankenterm-robot-contracts -e normal)"
for forbidden in rusqlite libsqlite3-sys frankenterm-core frankenterm-client frankenterm-mux portable-pty procinfo wezterm-; do
    if printf '%s\n' "$TREE_OUT" | grep -qE "(^|[[:space:]])${forbidden}"; then
        echo "FAIL: forbidden dependency '${forbidden}' found in frankenterm-robot-contracts closure!" >&2
        exit 1
    fi
done
ASUPERSYNC_VERSIONS="$(printf '%s\n' "$TREE_OUT" | grep -oE 'asupersync v[0-9]+\.[0-9]+\.[0-9]+' | sort -u || true)"
if [ "$ASUPERSYNC_VERSIONS" != "asupersync v0.6.2" ]; then
    echo "FAIL: expected single unified 'asupersync v0.6.2', got: ${ASUPERSYNC_VERSIONS:-<none>}" >&2
    exit 1
fi
echo "OK: 0 forbidden host/C-SQLite edges; unified closure = ${ASUPERSYNC_VERSIONS}"

echo "=== [2/5] Pure no-default-features embedded library test ==="
cargo test --locked -p frankenterm-robot-contracts --no-default-features --lib

echo "=== [3/5] Default features (frankensqlite-journal) tests & clippy ==="
cargo test --locked -p frankenterm-robot-contracts --all-targets
cargo clippy --locked -p frankenterm-robot-contracts --all-targets -- -D warnings

echo "=== [4/5] Reproducible consumer example (normal + --failing-control) ==="
CONSUMER_OUT="$(cargo run --locked -p frankenterm-robot-contracts --example ucr17_consumer)"
printf '%s\n' "$CONSUMER_OUT"
printf '%s\n' "$CONSUMER_OUT" | grep -q '"passed": 5'
printf '%s\n' "$CONSUMER_OUT" | grep -q '"failed": 0'
printf '%s\n' "$CONSUMER_OUT" | grep -q '"unrun": 0'

set +e
FAIL_OUT="$(cargo run --locked -p frankenterm-robot-contracts --example ucr17_consumer -- --failing-control)"
FAIL_RC=$?
set -e
if [ "$FAIL_RC" -eq 0 ]; then
    echo "FAIL: --failing-control unexpectedly exited 0!" >&2
    exit 1
fi
printf '%s\n' "$FAIL_OUT" | grep -q '"failed": 1'
printf '%s\n' "$FAIL_OUT" | grep -q 'elapsed_ms mismatch'
echo "OK: --failing-control exited ${FAIL_RC} with expected first_divergence"

echo "=== [5/5] Real pinned ft CLI vs portable library parity ==="
cargo test --locked -p frankenterm --test ucr17_cli_parity -- --nocapture
cargo clippy --locked -p frankenterm --test ucr17_cli_parity --no-deps -- -D warnings

echo "=== UCR-17 VERIFICATION COMPLETE (ALL CHECKS PASSED) ==="
