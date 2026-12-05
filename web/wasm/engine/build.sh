#!/usr/bin/env bash
# Rebuilds web/static/wasm/ft-engine.wasm: FrankenTerm's shipped pattern engine,
# secret redactor and TOON encoder (see src/lib.rs) compiled for wasm32-wasip1,
# then shrunk with `wasm-opt -Oz`.
#
#   web/wasm/engine/build.sh            build and optimise
#   web/wasm/engine/build.sh --check    also run the native corpus parity test
#                                       and the wasm-vs-native parity script
#
# Memory guard: each cargo run starts only while mem-watch's seg_pct is under 80,
# and is stopped if seg_pct passes 90 while it runs. Without a mem-watch log
# (another machine) the guard is skipped.
#
# Written for /bin/bash 3.2 as well as newer bash.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
web="$(cd "$here/../.." && pwd)"
target="${FT_SITE_ENGINE_TARGET:-$HOME/ft-build/site-wasm-engine-target}"
out_dir="$web/static/wasm"
out="$out_dir/ft-engine.wasm"
wasm_opt="${WASM_OPT:-/opt/homebrew/bin/wasm-opt}"
check=0
[ "${1:-}" = "--check" ] && check=1

seg_pct() {
  local log
  log="$HOME/Library/Logs/mem-watch/$(date +%F).jsonl"
  [ -f "$log" ] || return 0
  tail -1 "$log" | sed -n 's/.*"seg_pct":\([0-9.]*\).*/\1/p'
}

above() { # above <value> <limit>
  awk -v v="$1" -v l="$2" 'BEGIN { exit !(v + 0 >= l + 0) }'
}

# Run a cargo command in its own process group under the memory guard.
guarded() {
  local seg
  seg="$(seg_pct)"
  if [ -n "$seg" ] && above "$seg" 80; then
    echo "build.sh: seg_pct is $seg (>= 80); not starting: $*" >&2
    exit 75
  fi
  echo "build.sh: seg_pct ${seg:-n/a}; running: $*" >&2
  set -m
  "$@" &
  local pid=$!
  set +m
  # Its own process group gets no Ctrl-C from the terminal: if this script is
  # interrupted or killed, stop cargo too rather than leave it running unwatched.
  trap "kill -TERM -- -$pid 2>/dev/null; exit 130" INT TERM HUP
  local stopped=0
  while kill -0 "$pid" 2>/dev/null; do
    seg="$(seg_pct)"
    if [ -n "$seg" ] && above "$seg" 90; then
      echo "build.sh: seg_pct is $seg (> 90); stopping cargo" >&2
      kill -TERM -- "-$pid" 2>/dev/null || true
      stopped=1
      break
    fi
    sleep 5
  done
  local status=0
  wait "$pid" || status=$?
  trap - INT TERM HUP
  if [ "$stopped" = 1 ]; then
    exit 75
  fi
  return "$status"
}

cd "$here"

# The repository's rust-toolchain.toml (found from this directory) pins the
# nightly; wasm32-wasip1 must be installed for it.
guarded env RCH_CARGO_WRAPPER_BYPASS=1 RCH_REQUIRE_REMOTE=0 CARGO_TARGET_DIR="$target" \
  cargo build --release --target wasm32-wasip1 -j 2 --locked

raw="$target/wasm32-wasip1/release/ft_site_engine.wasm"
mkdir -p "$out_dir"
# Exactly the features rustc enables for wasm32-wasip1 (rustc --print cfg).
"$wasm_opt" -Oz \
  --enable-bulk-memory --enable-bulk-memory-opt --enable-call-indirect-overlong \
  --enable-multivalue --enable-mutable-globals --enable-nontrapping-float-to-int \
  --enable-reference-types --enable-sign-ext \
  --strip-debug --strip-producers --strip-target-features \
  "$raw" -o "$out"

size() { wc -c <"$1" | tr -d ' '; }
echo "rustc output:  $(size "$raw") bytes"
echo "ft-engine.wasm: $(size "$out") bytes, gzip -9 $(gzip -9 -c "$out" | wc -c | tr -d ' ') bytes$(command -v brotli >/dev/null 2>&1 && printf ', brotli %s bytes' "$(brotli -c -q 11 "$out" | wc -c | tr -d ' ')")"
if command -v wasm-objdump >/dev/null 2>&1; then
  echo "imports:"
  wasm-objdump -x -j Import "$out" | sed -n 's/.*<- \(.*\)$/  \1/p'
  echo "exports:"
  wasm-objdump -x -j Export "$out" | sed -n 's/.*-> "\(.*\)"$/  \1/p'
fi

if [ "$check" = 1 ]; then
  guarded env -u FT_GRID_ENGINE RCH_CARGO_WRAPPER_BYPASS=1 RCH_REQUIRE_REMOTE=0 CARGO_TARGET_DIR="$target" \
    cargo test --test corpus_parity -j 2 --locked -- --nocapture --test-threads 1
  guarded env RCH_CARGO_WRAPPER_BYPASS=1 RCH_REQUIRE_REMOTE=0 CARGO_TARGET_DIR="$target" \
    cargo build --release --features cli --bin ft-site-engine-native -j 2 --locked
  bun "$here/parity.ts" "$out" "$target/release/ft-site-engine-native"
fi
