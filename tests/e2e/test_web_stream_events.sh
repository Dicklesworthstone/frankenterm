#!/usr/bin/env bash
# test_web_stream_events.sh — E2E: a real detection reaches GET /stream/events (ft-xxfwy.18/.19)
#
# Private frankenterm-mux-server + `ft watch`, hermetic, in two modes:
#   standalone  `ft web` in its own process, fed by the storage tail
#   inprocess   `ft watch --web`, sharing the watcher's live EventBus
# A zsh pane gets the title `codex` and prints the real Codex usage-limit line; the
# watcher detects codex.usage.reached, which must reach an SSE subscriber that
# connected before the trigger. A second subscriber filtered to another pane must
# receive nothing. A client reconnecting with Last-Event-ID resumes from persisted events.
#
# Needs native `ft` (built with the web feature) and `frankenterm-mux-server`:
# FT_BIN_DIR (default target/debug). WEB_STREAM_MODES narrows the modes.
# Artifacts: tests/e2e/artifacts/web-stream/<run>/<mode>.*
set -euo pipefail
umask 077

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BIN="${FT_BIN_DIR:-${REPO_ROOT}/target/debug}"
FT_BIN="${BIN}/ft"
MUX_BIN="${BIN}/frankenterm-mux-server"
OUT="${SCRIPT_DIR}/artifacts/web-stream/$(date +%Y%m%dT%H%M%S)"
for bin in "$FT_BIN" "$MUX_BIN"; do
    [[ -x "$bin" ]] || { echo "SKIP: $bin not built (set FT_BIN_DIR)" >&2; exit 2; }
done
mkdir -p "$OUT"

PASS=0
FAIL=0
# The EXIT trap can run after Bash unwinds run_mode's local variables.
PIDS=()
check() {
    local label="$1" detail="$2"
    shift 2
    if "$@"; then PASS=$((PASS + 1)); echo "PASS $label"
    else FAIL=$((FAIL + 1)); echo "FAIL $label: $detail"; fi
}
stop_children() {
    # Settle subscribers and watcher before taking the mux down.
    local i pid
    for ((i=${#PIDS[@]}-1; i>=0; i--)); do
        pid=${PIDS[i]}
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    PIDS=()
}
contains_without() {
    awk -v required="$2" -v forbidden="$3" '
        index($0,required) { found=1 }
        index($0,forbidden) { leaked=1 }
        END { exit !(found && !leaked) }
    ' "$1"
}
now() { python3 -c 'import time;print(time.time())'; }
# A fixture shape from redactor_coverage_matrix.rs (not a real credential).
FAKE_TOKEN="sk-ant-api03-FGHIJKLMNOPQRSTUVWXYZ1234567890ABCDEFGH"

run_mode() {
    local MODE="$1"
    local D SOCK PORT PANE MUXPID CURL CURL_OTHER TRIGGERED ARRIVED WEB_PID=
    D=$(mktemp -d /tmp/ftws-XXXXXX)
    mkdir -p "$D/.ft" "$D/home" "$D/config" "$D/cache" "$D/data" "$D/state" "$D/runtime" "$D/tmp"
    chmod 700 "$D" "$D/.ft" "$D/runtime"
    SOCK="$D/mux.sock"
    PORT=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')
    printf '[[unix_domains]]\nname = "ws"\nsocket_path = "%s"\nno_serve_automatically = true\n' "$SOCK" > "$D/frankenterm.toml"
    printf '[storage]\ndb_path = "ft.db"\n[vendored]\nmux_socket_path = "%s"\n' "$SOCK" > "$D/ft.toml"
    local ENVV=("PATH=$BIN:/usr/bin:/bin:/usr/sbin:/sbin" "LANG=C" "HOME=$D/home"
        "XDG_CONFIG_HOME=$D/config" "XDG_CACHE_HOME=$D/cache" "XDG_DATA_HOME=$D/data"
        "XDG_STATE_HOME=$D/state" "XDG_RUNTIME_DIR=$D/runtime" "TMPDIR=$D/tmp"
        "WEZTERM_UNIX_SOCKET=$SOCK" "FRANKENTERM_UNIX_SOCKET=$SOCK"
        "FRANKENTERM_CONFIG_FILE=$D/frankenterm.toml" "FT_WORKSPACE=$D"
        "FT_WEZTERM_CLI=$D/external-cli-disabled" "FT_METRICS_ENABLED=false")
    local cli=(env -i "${ENVV[@]}" "$FT_BIN" -c "$D/ft.toml")
    ft() { "${cli[@]}" "$@"; }

    env -i "${ENVV[@]}" "$MUX_BIN" --config-file "$D/frankenterm.toml" --daemonize=false --cwd "$D" -- /bin/zsh -f \
        > "$OUT/$MODE.mux.log" 2>&1 &
    MUXPID=$!; PIDS+=("$MUXPID")
    trap stop_children EXIT
    for _ in $(seq 1 150); do
        grep -q "pid=$MUXPID" "$SOCK.lock" 2> /dev/null && [[ -S "$SOCK" ]] && break
        sleep 0.2
    done
    PANE=$(ft list --json 2> /dev/null | python3 -c 'import json,sys;print(json.load(sys.stdin)[0]["pane_id"])')

    if [[ "$MODE" == inprocess ]]; then
        "${cli[@]}" watch --foreground --poll-interval 500 --web --web-port "$PORT" > "$OUT/$MODE.watch.log" 2>&1 &
        PIDS+=("$!")
    else
        "${cli[@]}" watch --foreground --poll-interval 500 > "$OUT/$MODE.watch.log" 2>&1 &
        PIDS+=("$!")
        "${cli[@]}" web --port "$PORT" > "$OUT/$MODE.web.log" 2>&1 &
        WEB_PID=$!; PIDS+=("$WEB_PID")
    fi
    for _ in $(seq 1 100); do
        curl -fs --max-time 2 -o /dev/null "http://127.0.0.1:$PORT/health" && break
        sleep 0.2
    done
    curl -fs --max-time 5 "http://127.0.0.1:$PORT/health" > "$OUT/$MODE.health.json" 2> /dev/null
    sleep 6

    # Subscribe first, then trigger, so the event can only arrive live.
    curl -sN --max-time 25 "http://127.0.0.1:$PORT/stream/events?channel=detections" \
        > "$OUT/$MODE.sse.txt" 2> "$OUT/$MODE.sse.err" &
    CURL=$!; PIDS+=("$CURL")
    curl -sN --max-time 25 "http://127.0.0.1:$PORT/stream/events?channel=detections&pane_id=$((PANE + 1000))" \
        > "$OUT/$MODE.sse-other-pane.txt" 2> /dev/null &
    CURL_OTHER=$!; PIDS+=("$CURL_OTHER")
    curl -sN --max-time 25 "http://127.0.0.1:$PORT/stream/deltas?pane_id=$PANE&max_hz=20" \
        > "$OUT/$MODE.deltas.txt" 2> /dev/null &
    PIDS+=("$!")
    # Record each frame's ARRIVAL time: ts_ms is stamped when a frame is built,
    # before the rate limiter waits.
    python3 -c '
import sys, time, urllib.request
out = open(sys.argv[2], "w")
try:
    with urllib.request.urlopen(sys.argv[1], timeout=25) as stream:
        deadline = time.time() + 25
        for raw in stream:
            line = raw.decode("utf-8", "replace").rstrip("\n")
            if line.startswith("event: "):
                out.write(f"{int(time.time() * 1000)} {line[7:]}\n"); out.flush()
            if time.time() > deadline:
                break
except Exception:
    pass
' "http://127.0.0.1:$PORT/stream/deltas?pane_id=$PANE&max_hz=2" "$OUT/$MODE.deltas-2hz.arrivals" &
    PIDS+=("$!")
    # The ready checkpoint defines the fresh subscription boundary. Wait for
    # that receipt rather than assuming the connection completed during a nap.
    local subscribe_deadline=$((SECONDS + 10))
    subscriptions_ready() {
        grep -q '"kind":"ready"' "$OUT/$MODE.sse.txt" &&
            grep -q '"kind":"ready"' "$OUT/$MODE.sse-other-pane.txt"
    }
    while (( SECONDS < subscribe_deadline )); do
        subscriptions_ready 2>/dev/null && break
        sleep 0.1
    done
    check "$MODE/both subscriptions establish a checkpoint before the trigger" "subscription not ready" subscriptions_ready
    ft send --no-paste "$PANE" 'printf "\033]2;codex\007"' > "$OUT/$MODE.send1.log" 2>&1
    sleep 1
    ft send --no-paste "$PANE" "echo \"You've reached your usage limit. try again at 3:00 PM.\"" > "$OUT/$MODE.send2.log" 2>&1
    TRIGGERED=$(now)
    # A leaked credential in pane output must never leave the server in clear.
    ft send --no-paste "$PANE" "echo auth=$FAKE_TOKEN status=ok" > "$OUT/$MODE.send3.log" 2>&1
    # A burst of output for the max_hz=2 subscriber.
    ft send --no-paste "$PANE" 'for i in {1..40}; do echo burst-$i; sleep 0.05; done' > "$OUT/$MODE.send4.log" 2>&1
    local deadline=$((SECONDS + 20))
    while (( SECONDS < deadline )); do
        grep -q "codex.usage.reached" "$OUT/$MODE.sse.txt" 2> /dev/null && break
        sleep 0.2
    done
    ARRIVED=$(now)
    sleep "${DELTA_SETTLE_SECS:-2}"

    # Resume from actual received checkpoints, including the initial ready
    # frame. A plain event ID cannot identify a database epoch or pane scope.
    local INITIAL_CURSOR EVENT_CURSOR EVENT_ID CURSOR_FIELDS cursor_status=0
    CURSOR_FIELDS=$(python3 - "$OUT/$MODE.sse.txt" << 'PY'
import json, re, sys
initial = None
for block in open(sys.argv[1], encoding="utf-8", errors="replace").read().split("\n\n"):
    fields = dict(line.split(": ", 1) for line in block.splitlines() if ": " in line)
    if "data" not in fields:
        continue
    frame = json.loads(fields["data"])
    cursor = fields.get("id", "")
    if frame.get("kind") == "ready":
        assert re.fullmatch(r"event-v1:[0-9a-f]{32}:all:[0-9]+", cursor), cursor
        assert frame["data"]["cursor"] == cursor
        initial = cursor
    event = frame.get("data", {}).get("event", {})
    if event.get("detection", {}).get("rule_id") == "codex.usage.reached":
        assert initial is not None, "detection arrived without a ready checkpoint"
        assert re.fullmatch(r"event-v1:[0-9a-f]{32}:all:[0-9]+", cursor), cursor
        assert cursor.rsplit(":", 1)[0] == initial.rsplit(":", 1)[0]
        event_id = event["event_id"]
        assert int(cursor.rsplit(":", 1)[1]) == event_id
        assert int(initial.rsplit(":", 1)[1]) < event_id
        print(initial, cursor, event_id, sep="\t")
        break
else:
    raise SystemExit("missing ready checkpoint or expected detection")
PY
) || cursor_status=$?
    check "$MODE/ready and detection carry epoch-bound ordered cursors" "invalid stream cursor" test "$cursor_status" -eq 0
    IFS=$'\t' read -r INITIAL_CURSOR EVENT_CURSOR EVENT_ID <<< "$CURSOR_FIELDS"
    # Invalid fixture output must remain a failing request, not silently turn
    # into a fresh subscription through an empty Last-Event-ID header.
    INITIAL_CURSOR=${INITIAL_CURSOR:-invalid}
    EVENT_CURSOR=${EVENT_CURSOR:-invalid}
    EVENT_ID=${EVENT_ID:-0}
    # A successful SSE subscription stays open until curl's deadline (28).
    resume_stream() {
        curl -sN --max-time 4 -H "Last-Event-ID: $1" \
            "http://127.0.0.1:$PORT/stream/events?channel=detections" > "$2" || [[ $? -eq 28 ]]
    }
    resume_stream "$INITIAL_CURSOR" "$OUT/$MODE.resume-before.txt"
    resume_stream "$EVENT_CURSOR" "$OUT/$MODE.resume-at.txt"
    local wrong_scope_status legacy_status
    wrong_scope_status=$(curl -s --max-time 4 -o "$OUT/$MODE.resume-wrong-scope.json" -w '%{http_code}' \
        -H "Last-Event-ID: $EVENT_CURSOR" \
        "http://127.0.0.1:$PORT/stream/events?channel=detections&pane_id=$PANE") || wrong_scope_status="curl exited $?"
    legacy_status=$(curl -s --max-time 4 -o "$OUT/$MODE.resume-legacy.json" -w '%{http_code}' \
        -H "Last-Event-ID: $EVENT_ID" \
        "http://127.0.0.1:$PORT/stream/events?channel=detections") || legacy_status="curl exited $?"
    check "$MODE/a cursor cannot change pane scope" "$wrong_scope_status" test "$wrong_scope_status" = 400
    check "$MODE/an ambiguous numeric cursor is refused" "$legacy_status" test "$legacy_status" = 400

    if [[ -n "$WEB_PID" ]]; then
        # Slow client: subscribes to the busiest stream and never reads, while
        # the pane floods. The server must stay bounded and responsive.
        local rss_before rss_after health
        rss_before=$(ps -o rss= -p "$WEB_PID" | tr -d ' ')
        python3 -c '
import socket, sys, time
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
s.sendall(f"GET /stream/deltas?pane_id={sys.argv[2]}&max_hz=100 HTTP/1.1\r\nHost: 127.0.0.1:{sys.argv[1]}\r\n\r\n".encode())
time.sleep(float(sys.argv[3]))
' "$PORT" "$PANE" 20 &
        PIDS+=("$!")
        ft send --no-paste "$PANE" 'for i in {1..20000}; do echo flood-$i-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; done' \
            > "$OUT/$MODE.send5.log" 2>&1
        sleep 15
        rss_after=$(ps -o rss= -p "$WEB_PID" | tr -d ' ')
        curl -s -o /dev/null -w '%{http_code}' --max-time 5 "http://127.0.0.1:$PORT/health" > "$OUT/$MODE.health-under-slow-client.txt"
        health=$(cat "$OUT/$MODE.health-under-slow-client.txt")
        echo "$MODE web RSS ${rss_before} KiB -> ${rss_after} KiB under a non-reading client"
        slow_client_ok() { [[ "$health" == 200 ]] && (( rss_after - rss_before < 51200 )); }
        check "$MODE/a non-reading client leaves the server bounded and responsive" \
            "rss ${rss_before}->${rss_after} KiB, health $health" slow_client_ok
    fi

    stop_children
    trap - EXIT
    cp -R "$D/.ft" "$OUT/$MODE.ft-state" 2> /dev/null

    local expected_source=storage_tail
    [[ "$MODE" == inprocess ]] && expected_source=bus
    check "$MODE//health reports event_source=$expected_source" "$(cat "$OUT/$MODE.health.json")" \
        grep -Fq "\"event_source\":\"$expected_source\"" "$OUT/$MODE.health.json"
    check "$MODE/detection reaches /stream/events" "$(head -c 400 "$OUT/$MODE.sse.txt")" \
        grep -Fq "codex.usage.reached" "$OUT/$MODE.sse.txt"
    check "$MODE/arrives within 10 s of the pane output" "too slow" \
        python3 -c "import sys; l=float(sys.argv[2])-float(sys.argv[1]); print(f'$MODE trigger-to-SSE latency {l:.2f}s'); sys.exit(0 if l < 10 else 1)" "$TRIGGERED" "$ARRIVED"
    check "$MODE/frames carry schema ft.stream.v1" "$(head -c 200 "$OUT/$MODE.sse.txt")" \
        grep -Fq '"schema":"ft.stream.v1"' "$OUT/$MODE.sse.txt"
    check "$MODE/pane_id filter excludes other panes' detections" "$(head -c 400 "$OUT/$MODE.sse-other-pane.txt")" \
        contains_without "$OUT/$MODE.sse-other-pane.txt" '"kind":"ready"' "codex.usage.reached"
    check "$MODE/output deltas stream redacts a leaked token" "see $OUT/$MODE.deltas.txt" \
        contains_without "$OUT/$MODE.deltas.txt" "status=ok" "$FAKE_TOKEN"
    check "$MODE/max_hz=2 spaces delta frames at least ~500 ms apart" "see $OUT/$MODE.deltas-2hz.arrivals" \
        python3 - "$OUT/$MODE.deltas-2hz.arrivals" <<'PY'
import sys
stamps = [int(line.split()[0]) for line in open(sys.argv[1]) if line.split()[1:] == ["delta"]]
gaps = [b - a for a, b in zip(stamps, stamps[1:])]
print(f"max_hz=2 delta frames: {len(stamps)}, min spacing {min(gaps) if gaps else 'n/a'} ms")
sys.exit(0 if len(stamps) >= 2 and min(gaps) >= 400 else 1)
PY
    local copies
    copies=$(awk '/codex\.usage\.reached/{n++} END{print n+0}' "$OUT/$MODE.sse.txt")
    check "$MODE/the detection is delivered exactly once" "$copies copies" test "$copies" = 1
    cursor_present() { [[ "$EVENT_CURSOR" != invalid ]] && grep -Fxq "id: $EVENT_CURSOR" "$OUT/$MODE.sse.txt"; }
    check "$MODE/the detection frame preserves its exact resume token" "missing detection cursor" cursor_present
    # Replayed frames' persisted ids, per resume point. Later detections (ids
    # above the codex one) may legitimately be replayed too.
    replayed_ids() {
        python3 - "$1" << 'PY'
import json, sys
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    if line.startswith("data: ") and '"replayed":true' in line:
        event = json.loads(line[6:])["data"]["event"]
        print(event.get("event_id"), event.get("detection", {}).get("rule_id"))
PY
    }
    replayed_ids "$OUT/$MODE.resume-before.txt" > "$OUT/$MODE.resume-before.ids"
    replayed_ids "$OUT/$MODE.resume-at.txt" > "$OUT/$MODE.resume-at.ids"
    check "$MODE/the initial checkpoint replays the detection once" "$(tr '\n' ' ' < "$OUT/$MODE.resume-before.ids")" \
        awk -v target="$EVENT_ID codex.usage.reached" '$0 == target {n++} END{exit n!=1}' "$OUT/$MODE.resume-before.ids"
    resume_after_cursor() {
        python3 -c 'import sys;ids=[int(l.split()[0]) for l in open(sys.argv[1]) if l.strip()];sys.exit(0 if all(i > int(sys.argv[2]) for i in ids) else 1)' \
            "$OUT/$MODE.resume-at.ids" "$EVENT_ID" && grep -q '"kind":"ready"' "$OUT/$MODE.resume-at.txt"
    }
    check "$MODE/Last-Event-ID at it replays nothing at or before it" \
        "$(tr '\n' ' ' < "$OUT/$MODE.resume-at.ids")" resume_after_cursor
    check "$MODE/only checkpoints and persisted events carry SSE ids" "invalid cursor authority" \
        python3 - "$OUT/$MODE.resume-at.txt" "$EVENT_CURSOR" <<'PY'
import json, sys
ready = 0
for block in open(sys.argv[1], encoding="utf-8", errors="replace").read().split("\n\n"):
    fields = dict(line.split(": ", 1) for line in block.splitlines() if ": " in line)
    if "data" not in fields:
        continue
    frame = json.loads(fields["data"])
    if frame.get("kind") == "ready":
        assert fields.get("id") == sys.argv[2]
        assert frame["data"]["cursor"] == sys.argv[2]
        ready += 1
    elif frame.get("data", {}).get("event", {}).get("event_id") is None:
        assert "id" not in fields, "a live signal or diagnostic overwrote the cursor"
assert ready == 1, "resume must acknowledge exactly one accepted checkpoint"
PY
}

for mode in ${WEB_STREAM_MODES:-standalone inprocess}; do
    run_mode "$mode"
done
echo "web stream e2e: $PASS passed, $FAIL failed (artifacts: $OUT)"
[[ "$FAIL" == 0 ]]
