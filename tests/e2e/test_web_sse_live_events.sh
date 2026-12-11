#!/usr/bin/env bash
# Live SSE e2e (ft-xxfwy.19): a standalone `ft web` must republish a detection
# that a SEPARATE watcher process persisted, on /stream/events, within a few
# seconds. Reuses the headless observe smoke as the event producer so the event
# comes from the real capture -> detect pipeline, not a synthetic insert.
#
# This script is the acceptance test for ft-xxfwy.19 (both stream modes:
# /stream/events via the storage tail and /stream/deltas via DB scans). It was
# red until ft-xxfwy.38 landed: `ft web` answered no request at all (fastapi
# accept timeouts born expired), and then the first SSE client aborted the
# process (handler spawn from fastapi's own connection task). Both are fixed
# and regression-tested in frankenterm-core::web_framework; on the dev build
# this test checks both readiness frames before releasing the PTY payload.
#
# Usage: tests/e2e/test_web_sse_live_events.sh [BIN_DIR] [PORT]
#   BIN_DIR defaults to target/debug (needs ft + frankenterm-mux-server, built
#   with the `web` feature); PORT defaults to 18777.
# Writes a receipt, both raw SSE streams, and process logs. The PTY payload
# waits for both subscribers to acknowledge readiness.
set -euo pipefail
umask 077
BIN_DIR="${1:-target/debug}"
BIN_DIR=$(cd "$BIN_DIR" && pwd -P)
PORT="${2:-18777}"
FT="$BIN_DIR/ft"
[ -x "$FT" ] || { echo "missing binary: $FT" >&2; exit 2; }
HERE=$(cd "$(dirname "$0")/../.." && pwd)
SMOKE="$HERE/scripts/smoke/headless-mux-observe.sh"
[ -x "$SMOKE" ] || { echo "missing smoke script: $SMOKE" >&2; exit 2; }

D=$(mktemp -d "${TMPDIR:-/tmp}/ft-sse-XXXXXX")     # harness files
W=$(mktemp -d "${TMPDIR:-/tmp}/ft-sse-ws-XXXXXX")  # the producer's workspace
MARKER=$(python3 -c 'import secrets; print("SSE_" + secrets.token_hex(12))')
echo "harness: $D"
echo "workspace: $W"

FT_SMOKE_SSE_RELEASE="$D/release" FT_SMOKE_SSE_MARKER="$MARKER" \
  "$SMOKE" "$BIN_DIR" "$W" > "$D/producer.log" 2>&1 &
PRODUCER_JOB=$!
WEB=""; CURL=""; CURL_DELTAS=""
cleanup() {
  local pid
  for pid in $(jobs -pr); do
    case "$pid" in
      "$CURL"|"$CURL_DELTAS"|"$WEB"|"$PRODUCER_JOB")
        if kill "$pid" 2>/dev/null; then
          wait "$pid" 2>/dev/null || true
        fi
        ;;
    esac
  done
}
trap cleanup EXIT
for _ in $(seq 1 300); do
  if [ -f "$W/.ft/ft.db" ] || ! kill -0 "$PRODUCER_JOB" 2>/dev/null; then break; fi
  sleep 0.2
done
[ -f "$W/.ft/ft.db" ] || { echo "the producer never created its database: $(tail -3 "$D/producer.log")" >&2; exit 1; }

env -i PATH=/usr/bin:/bin HOME="$W/home" XDG_CONFIG_HOME="$W/config" \
  XDG_CACHE_HOME="$W/cache" XDG_DATA_HOME="$W/data" XDG_RUNTIME_DIR="$W/runtime" \
  TMPDIR="$W/tmp" "$FT" -c "$W/ft.toml" --workspace "$W" web --port "$PORT" > "$D/web.log" 2>&1 &
WEB=$!
# Readiness: the server logs "ft web listening on" once bound (a debug build can
# take several seconds to open storage first). Never probe with an unbounded curl.
for _ in $(seq 1 150); do grep -q 'ft web listening on' "$D/web.log" 2>/dev/null && break; sleep 0.2; done
grep -q 'ft web listening on' "$D/web.log" || { echo "ft web never listened: $(tail -3 "$D/web.log")" >&2; exit 1; }
# The tail republishes rows persisted after the server started.
curl --noproxy '*' -fsSN --max-time 60 "http://127.0.0.1:$PORT/stream/events" > "$D/stream.txt" 2> "$D/curl.err" &
CURL=$!
# Second mode: /stream/deltas is DB-backed (periodic segment scans, all panes
# when no pane_id is given), so the producer's captured output must show up as
# `delta` frames on a standalone ft web too.
curl --noproxy '*' -fsSN --max-time 60 "http://127.0.0.1:$PORT/stream/deltas" > "$D/deltas.txt" 2> "$D/curl-deltas.err" &
CURL_DELTAS=$!

if ! python3 - "$D" "$W" "$MARKER" <<'PY'
import json
import sys
import time
from pathlib import Path

harness, workspace = map(Path, sys.argv[1:3])
marker = sys.argv[3]
rule = "codex.usage.reached"


def frames(name):
    try:
        raw = (harness / name).read_bytes().replace(b"\r\n", b"\n")
    except FileNotFoundError:
        return []
    messages = []
    for block in raw.split(b"\n\n")[:-1]:
        fields = block.splitlines()
        event = next((field[6:].strip() for field in fields if field.startswith(b"event:")), b"")
        data = b"\n".join(field[5:].lstrip(b" ") for field in fields if field.startswith(b"data:"))
        if data:
            frame = json.loads(data)
            if event.decode("ascii") != frame["kind"]:
                raise ValueError(f"event name disagrees with payload in {name}")
            messages.append(frame)
    return messages


def wait_for(seconds, read, label):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = read()
        if value:
            return value
        time.sleep(0.1)
    raise RuntimeError(f"deadline exceeded waiting for {label}")


def det_ids(events):
    return {event["event_id"] for frame in events if frame["kind"] == "event"
            for event in [frame["data"]["event"]]
            if event.get("pane_id") == pane and event.get("detection", {}).get("rule_id") == rule}


def delta_ids(deltas, expected_marker):
    return {frame["data"]["segment_id"] for frame in deltas if frame["kind"] == "delta"
            and frame["data"]["pane_id"] == pane
            and expected_marker in frame["data"]["content"].splitlines()}


def ready_pair():
    return (any(frame["kind"] == "ready" and frame["data"]["durable_detections"]
                for frame in frames("stream.txt"))
            and any(frame["kind"] == "ready" for frame in frames("deltas.txt")))


def payloads():
    events, deltas = frames("stream.txt"), frames("deltas.txt")
    return (events, deltas) if det_ids(events) and delta_ids(deltas, marker) else None


def read_cli_result(name):
    try:
        return json.loads((workspace / name).read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        return None


def persisted():
    events = read_cli_result("events.json") or []
    return [event["id"] for event in events if event["pane_id"] == pane and event["rule_id"] == rule]


wait_for(25, ready_pair, "both complete SSE ready frames")
pane = wait_for(20, lambda: read_cli_result("list.json"), "owned pane listing")[0]["pane_id"]
if det_ids(frames("stream.txt")) or delta_ids(frames("deltas.txt"), marker):
    raise RuntimeError("fixture payload observed before the release barrier")
start = time.monotonic()
(harness / "release").touch(exist_ok=False)
events, deltas = wait_for(12, payloads, "live detection and uniquely marked pane output")
elapsed_ms = round((time.monotonic() - start) * 1000)
stored = wait_for(30, persisted, "independent ft events result")
if len(stored) != 1:
    raise RuntimeError(f"expected one durable fixture detection, got {stored}")


def matches(event_id, expected_marker):
    return event_id in det_ids(events), bool(delta_ids(deltas, expected_marker))


event_id = stored[0]
if matches(event_id, marker) != (True, True):
    raise RuntimeError(f"SSE payload mismatch for durable event {event_id} on pane {pane}")
wrong_event = matches(max(det_ids(events) | {event_id}) + 1, marker)
wrong_delta = matches(event_id, marker + "_missing")
if wrong_event != (False, True) or wrong_delta != (True, False):
    raise RuntimeError("an independent negative control did not reject the wrong payload")

proof = dict(pane_id=pane, event_id=event_id, output_marker=marker,
             segment_ids=sorted(delta_ids(deltas, marker)), elapsed_ms=elapsed_ms,
             both_ready=True, wrong_event_rejected=True, wrong_marker_rejected=True)
(harness / "proof.json").write_text(json.dumps(proof) + "\n")
PY
then
  tail -n 6 "$D/producer.log" "$D/web.log" "$D/curl.err" "$D/curl-deltas.err" >&2
  exit 1
fi

producer_status=0
wait "$PRODUCER_JOB" || producer_status=$?
PRODUCER_JOB=""
(( producer_status == 0 )) || { tail -n 8 "$D/producer.log" >&2; exit 1; }
jq -e --arg generated_at "$(date -u +%FT%TZ)" --slurpfile producer "$W/receipt.json" \
  '($producer | first | select(.status == "pass")) as $p |
   . + {schema:"ft.e2e.web-sse-live-events.v3",generated_at:$generated_at,
        commit:$p.commit,source_authority:$p.source_authority,cli_version:$p.cli_version,
        cli_sha256:$p.cli_sha256,mux_sha256:$p.mux_sha256,status:"pass",producer_exit:0}' \
  "$D/proof.json" \
  > "$D/receipt.json"
echo "receipt: $D/receipt.json"
echo "PASS: /stream/events matched the durable detection and /stream/deltas matched the owned pane output"
