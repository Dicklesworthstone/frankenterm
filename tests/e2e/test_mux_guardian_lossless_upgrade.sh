#!/usr/bin/env bash
# E2E: lossless mux upgrade through the PTY guardian (scripts/mux-guardian-host.sh).
#
#   test_mux_guardian_lossless_upgrade.sh <old family dir> <new family dir> [host script]
#
# Each family dir holds frankenterm-mux-server, frankenterm-pty-guardian and ft
# from one build. Runs in a NEW isolated sandbox (own HOME, XDG dirs, sockets,
# FTG_INSTANCE) with the `direct` service manager, so it never touches a live
# mux, systemd or launchd. Nothing is deleted; every started process is stopped.
#
# Pass criteria (all must hold):
#   1. install: a guardian-backed pane runs the test's tick loop.
#   2. upgrade old -> new: same pane process (pid), same pane ids, new mux
#      binary running, and every line printed before the upgrade readable
#      exactly once, with no gap and no duplicate.
#   3. rollback new -> old: same pane process, pane ids and history again.
#   4. mux crashes: after SIGKILL and a restart (a service manager's), the same
#      pane processes and history, and recovery publishes again.
#   5. power loss (everything killed) + install: a fresh pane comes up.
#
# SOAK_SECONDS=N adds a soak before the upgrade: the pane first prints a
# 3,000-line burst and then a line a second while recovery captures run
# every 2 s for N seconds. Recovery must publish by halfway and again
# after it, never disable itself, and keep the checkpoint stage at most
# 3 uploads per pane, each pane catalog at most 8 members (the guardian keeps
# the newest 8 so failed captures cannot reclaim a committed root's member),
# and each output journal at most a few segments. Keep N under ~180 so
# tick 0 stays in the tail.
#
# E2E_SYNC_FRAMES=1 with SOAK_SECONDS=N brackets pane 0's ticks in DEC 2026
# synchronized output. The opening and closing escapes arrive in separate
# writes, with the pane holding the frame for most of every second. Require
# fresh whole-mux publications in both halves of the soak (ft-xuy9mv).
#
# E2E_PANES=N (default 1) runs N panes; every one must keep its process,
# id and history across the upgrade and the rollback.
#
# E2E_IMAGES=1 (with E2E_PANES > 1) makes every odd pane show an iTerm2
# PNG and a Kitty image, and store a second Kitty image, before it ticks.
# Recovery must still publish (a pane showing an image refused capture
# before graphics checkpoints), and each restore after the upgrade and
# after the rollback must report the images it restored.
#
# E2E_PROTECTED=1 (with E2E_PANES > 2) makes every even pane from 2 up print
# a DECSCA-protected word before it ticks, which leaves the DEC protection
# mode on: recovery must still publish, as a pane holding protection refused
# capture before protection checkpoints.
#
# POST_UPGRADE_SOAK_SECONDS=N (default 0) keeps the upgraded mux running N
# seconds before the rollback; it must publish a recovery generation in
# that time, as a successor whose restore pinned the guardian's catalog
# once never did.
#
# E2E_INPUT_LINES=N (default 40; 0 skips it) types N lines into pane 0 through
# the mux before the upgrade, and one more after the upgrade and after the
# rollback. A reader in the pane records what reached its PTY: every line must
# arrive exactly once and in order, and recovery must go on publishing, as one
# input that met a busy guardian once stopped its pane's captures for good.
#
# E2E_MUX_CRASHES=N (default 2) kills the mux N times. A guardian serves every
# mux that ever owned a pane, so N of 2 is already more muxes than one used to
# outlive. Every third round dies with a line being typed at it, and every
# third round's successor dies too, part way through its restore. With more
# than three panes, the last one never prints and the one before it ends just
# before the first crash; with more than four, another ends while no mux runs.
# One pane ending must cost nothing but that pane.
#
# With more than five panes, one more pane ends after the crashes, while its
# mux runs. Within 300 s the broker must retire it, its Spawn and lease
# journals and every output-v3 file naming it must be gone, and after one
# more mux crash every other pane must come back with its history.
set -euo pipefail
# The guardian refuses group- or world-writable directories on its paths
# (a umask of 002 on some hosts); keep any stricter umask.
umask "$(printf '%04o' $(( 8#$(umask) | 8#022 )))"
SOAK=${SOAK_SECONDS:-0}
SYNC_FRAMES=${E2E_SYNC_FRAMES:-0}
if [ "$SYNC_FRAMES" = 1 ] && [ "$SOAK" -lt 2 ]; then
  echo "FAIL: E2E_SYNC_FRAMES requires a SOAK_SECONDS interval with two halves"
  exit 1
fi
POST_SOAK=${POST_UPGRADE_SOAK_SECONDS:-0}
OLD=${1:?old family dir}
NEW=${2:?new family dir}
TOOL=${3:-$(cd "$(dirname "$0")/../.." && pwd)/scripts/mux-guardian-host.sh}
[ -x "$TOOL" ] || { echo "FAIL: tool $TOOL not executable"; exit 1; }

case $(uname -s) in Darwin) ROOT=/private/tmp ;; *) ROOT=/tmp ;; esac
# E2E_ROOT=DIR puts the sandbox elsewhere: a shared tmpfs /tmp that fills
# up mid-run fails stores for reasons outside the code under test.
ROOT=${E2E_ROOT:-$ROOT}
S=$ROOT/ftgx-$$
mkdir -m 700 "$S" || { echo "FAIL: sandbox $S exists"; exit 1; }
export HOME=$S/h XDG_CONFIG_HOME=$S/h/.config XDG_DATA_HOME=$S/h/.local/share XDG_RUNTIME_DIR=$S/r
export TMPDIR=$S/h/tmp FTG_INSTANCE=e2e FTG_RECOVERY_INTERVAL=2
mkdir -p "$HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
chmod 700 "$HOME" "$XDG_RUNTIME_DIR" "$TMPDIR"
unset WEZTERM_UNIX_SOCKET WEZTERM_PANE FRANKENTERM_UNIX_SOCKET FT_WORKSPACE FT_GRID_ENGINE
unset FTG_BASE FTG_RUN FTG_STATE FTG_CONFIG_DIR FTG_MUX_TOML
export FTG_MANAGER=direct
# Services started directly inherit this shell's environment. An RCH
# worker's RUST_LOG hid the mux's capture-failure warnings, and the
# guardian logs only warnings by default while the retirement step reads
# its info line. So the services log at info unless E2E_RUST_LOG names a
# filter (say info,frankenterm_term::line_read=debug).
export RUST_LOG=${E2E_RUST_LOG:-info}
cd "$HOME" || exit 1

FAILS=0
step() { echo "== $*"; }
pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*"; FAILS=$((FAILS + 1)); }

# No match is a valid observation (e.g. no duplicated rows). A read or
# expression error must still fail the pipeline.
matching_lines() { grep "$@" || [ "$?" -eq 1 ]; }
matching_pids() { pgrep -f -- "$1" || [ "$?" -eq 1 ]; }

STATE=$HOME/.local/state/frankenterm-guardian-e2e
RUN=$XDG_RUNTIME_DIR/frankenterm-guardian-e2e
[ "$(uname -s)" = Darwin ] && RUN=$STATE/run
# Matched with the following " tick" everywhere, so run 123's pattern never
# matches run 1234's processes.
MARK="FTGX_MARK_$$"
# However the script ends, nothing it started may outlive it.
SENDER=""
RESTARTER=""
stop_helper() {
  local deadline=$((SECONDS + 5))
  if jobs -pr | grep -Fxq "$1"; then
    if ! kill "$1" 2>/dev/null && jobs -pr | grep -Fxq "$1"; then
      fail "could not stop helper $1"
      return
    fi
  fi
  while jobs -pr | grep -Fxq "$1"; do
    if (( SECONDS >= deadline )); then
      fail "helper $1 did not stop"
      return
    fi
    sleep 0.2
  done
  wait "$1" 2>/dev/null || true
}
cleanup() {
  [ -z "$SENDER" ] || stop_helper "$SENDER"
  [ -z "$RESTARTER" ] || stop_helper "$RESTARTER"
  "$TOOL" stop-all --i-accept-pane-loss >/dev/null 2>&1 || true
}
trap cleanup EXIT
mkdir -p "$XDG_CONFIG_HOME/frankenterm" "$HOME/.ssh"
# Real hosts have an SSH config, and the mux registers a domain per host in
# it; those domains must not stop recovery (they once disabled it for good).
printf 'Host ftgx-e2e-planted-host\n  HostName 127.0.0.1\n' > "$HOME/.ssh/config"
BURST=""
[ "$SOAK" -gt 0 ] && BURST="j=0; while [ \$j -lt 3000 ]; do echo burst \$j; j=\$((j+1)); sleep 0.002; done; "
# E2E_PANES=N runs N panes, as a fleet host does: pane 0 as below, pane k
# ticking "$MARK pk tick". The guardian's stage, catalog and replay limits
# are per guardian, so one pane alone never meets them.
PANES=${E2E_PANES:-1}
PANES_AT_START=$PANES
IMAGES=${E2E_IMAGES:-0}
INPUT_LINES=${E2E_INPUT_LINES:-40}
RECEIVED=$S/input-received
# Pane 0 reads what is typed at it without echoing it: the history checks
# compare its rows exactly.
READER=""
[ "$INPUT_LINES" -gt 0 ] \
  && READER="stty -echo; exec 3<&0; ( while IFS= read -r l <&3; do echo \$l >> $RECEIVED; done ) & "
# A 16x16 PNG; and 2x2 RGBA pixels, for Kitty.
PNG=iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAYAAAAf8/9hAAADpklEQVR42gXBC0AMBhzA4b8ep8fV5Vacyq10dFKkpRqXHjglIstql0iRmpbHNIWSpJgmLCF5tlqNZZEizwljWVbLGGtjNmOMMcZs9tv3iYjgYC64KQRfayFUKUxWCUlqYb6TkK8R1rsIu7TCZ+7CKZ3wtadww0v4w0eQnv2EPm498PQwI3CgOeMGWRDnbcmcoQoW+/WkeLgVm4Os+XikDc2jbPkiTMmVMXb8Os6eZ+NViP0IQRtsxpBQC0aNVhBttGJ6pA2ZE5TkTbJn3RQHdkxVUx/vyImE3rRP1/DDTGcezHLlvzlaxClOGGAyZ3iigrFJ1kxNUTI7VUVWuppVGU5smqeheqELh7K0nM125/JSHb/kefJ0hReWhT6I6yLBe7EFhiVWTMhVMi3fgYyVjiwr0lCyxpXKEjf2leo4tlHPxU3efL/Fl/vb/Pl3RxDK3QbEY4PwWpklozfb8EaFipTtjry7qy8rq7R8WONBVZ2eg/t8aN3vxzcHArl1yMCfh8MwP2rklRNRiFe9MKJBwfhGJaZmNW+3aFhyXMv7p3RUtHrxyTlfWi4E8OVFA9cuhfNbZwQvLkdjczUW5+smZFibENbek5gOe2Z2ObHgiisrrnmwoduL3TeG0XAriM9vh9Bx18jN+xN59DCWHo8T6PU0Gffn6UjQHSHinhXxDxxIe6Qh+4kbq5/p2fLCl9qXQRyWUM6bR3BVMZk71vE8VyZhpUpDo56P3ikbCbEUJllZM8NWzTx7F5b30lHq6MPOPgHsdw7hZL8ILrnF8KOHiYcDU2BQBirvLF4dmsdQv2LE2F94c4ANqXpH3huspWiInvJhftT4G2gKNHJuxGS+DTZxO3QWf43ORGHMpndkAQMnlBAwqRyZGCIkhtvyztje5Ea480GUN9ujA/k0JpzjsRP5Ki6eblMKvydm8jIpB7uUQvqlluKTXkFwRjUSO02YNUPJomQNhbN1lKX58tFcA42ZEZxZEEvXoiR+XpzBkyXZWOQW4pi/Ht3KSvyLahmzphFJyBHmLrNj6XJn1hZ4sm2VP3tXh3F0bTRt6xK4viGNe2VZ/LO5ANuKUly2VzJ4Vx0jq5qIqmlFksuFhVvtKah0ZeNOL/bsCeJAtZHTtbF07k3mp/r5PG7Iw6yxBHVzBf1bavE73kT4qTNMae1E0g8KOU0q1hzRsvWYD3UnDRw5HcWFsya+O5/O3bZs/m4vxrqjnL5d1Qy60sjr11qJ7O7krRs3+R/oey7fcMgA/AAAAABJRU5ErkJggg==
RGBA=AAECAwQFBgcICQoLDA0ODw==
# E2E_IMAGE_SCROLL=N (with E2E_IMAGES=1) makes image panes also show a
# 512x256 noise PNG (64 by 16 cells) and then print N lines, so its rows
# leave the 1000-line hot tier for durable storage: each such row, its 64
# cells repeating the half-megabyte image, used to exceed what a durable row
# may hold and stall the pane's durability.
SCROLL=${E2E_IMAGE_SCROLL:-0}
if [ "$IMAGES" = 1 ] && [ "$SCROLL" -gt 0 ]; then
  python3 -I -c '
import base64, random, struct, zlib
w, h = 512, 256
noise = random.Random(7)
rows = b"".join(b"\x00" + bytes(noise.getrandbits(8) for _ in range(w * 4)) for _ in range(h))
def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xffffffff)
png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows, 1)) + chunk(b"IEND", b"")
print(base64.b64encode(png).decode(), end="")
' > "$HOME/scroll-image.b64" || { echo "FAIL: generate the scroll image"; exit 1; }
fi
images() {  # -> shell commands showing and storing the images
  echo "printf '\\033]1337;File=inline=1:%s\\007\\n' $PNG; "
  echo "printf '\\033_Ga=T,f=32,s=2,v=2,i=31,q=2;%s\\033\\\\\\n' $RGBA; "
  echo "printf '\\033_Ga=t,f=32,s=2,v=2,i=32,q=2;%s\\033\\\\' $RGBA; "
  # After the pane's birth, as a shell's first output comes: the guardian
  # journals a pane's output a synced record at a time (ft-2pgul), so a
  # birth replaying the half-megabyte image waited for it 15-20 s on a Mac.
  if [ "$SCROLL" -gt 0 ]; then
    echo "sleep 3; printf '\\033]1337;File=inline=1:'; cat '$HOME/scroll-image.b64'; printf '\\007\\n'; j=0; while [ \$j -lt $SCROLL ]; do echo scroll \$j; j=\$((j+1)); done; "
  fi
}
PROTECTED=${E2E_PROTECTED:-0}
# With more than three panes the last one never prints, as a pane running
# sleep, ssh -N or a quiet server does, and the one before it ends part way
# through: its child dies just before the first mux crash.
SILENT=/bin/sleep\ 9$$
prog() {  # <pane index> -> its shell program
  local tag="" burst="" shown="" open_frame="" finish_tick="sleep 1"
  if [ "$PANES" -gt 3 ] && [ "$1" = $((PANES - 1)) ]; then
    echo "exec $SILENT"
    return
  fi
  [ "$1" -gt 0 ] && tag="p$1 "
  [ "$1" = 0 ] && burst=$READER$BURST
  [ "$IMAGES" = 1 ] && [ $(( $1 % 2 )) = 1 ] && shown=$(images | tr -d '\n')
  [ "$PROTECTED" = 1 ] && [ "$1" -ge 2 ] && [ $(( $1 % 2 )) = 0 ] \
    && shown="printf '\\033[1\"qprotected\\033[0\"q\\n'; "
  if [ "$SYNC_FRAMES" = 1 ] && [ "$1" = 0 ]; then
    open_frame="printf '\\033[?2026h'; "
    finish_tick="sleep 0.8; printf '\\033[?2026l'; sleep 0.2"
  fi
  printf '%s\n' "${burst}${shown}i=0; while :; do ${open_frame}echo \"$MARK ${tag}tick \$i\"; i=\$((i+1)); $finish_tick; done"
}
if [ "$PANES" -gt 1 ]; then
  # Only a Lua config can open more than one pane at startup (a mux-startup
  # hook, which a --recovery-restore start never runs).
  export FRANKENTERM_LUA_CONFIG=1
  export FTG_MUX_TOML=$XDG_CONFIG_HOME/frankenterm/mux-server-e2e.lua
  {
    echo "local wezterm = require 'wezterm'"
    echo "local progs = {"
    for k in $(seq 0 $((PANES - 1))); do echo "  [==[$(prog "$k")]==],"; done
    echo "}"
    echo "wezterm.on('mux-startup', function()"
    echo "  local _, _, window = wezterm.mux.spawn_window { args = { '/bin/bash', '-c', progs[1] } }"
    echo "  for k = 2, #progs do window:spawn_tab { args = { '/bin/bash', '-c', progs[k] } } end"
    echo "end)"
    echo "return { unix_domains = { { name = 'unix', socket_path = [==[$RUN/mux.sock]==] } } }"
  } > "$FTG_MUX_TOML"
else
  # JSON string quoting also produces a TOML basic string. Preserve the
  # program's literal backslashes through this second layer of parsing.
  SINGLE_PROG=$(prog 0 | python3 -c 'import json, sys; print(json.dumps(sys.stdin.read().rstrip("\n"), ensure_ascii=False))') || exit 1
  cat > "$XDG_CONFIG_HOME/frankenterm/mux-server-e2e.toml" <<TOML
default_prog = ["/bin/bash", "-c", $SINGLE_PROG]
${E2E_MUX_TOML_EXTRA:-}

[[unix_domains]]
name = "unix"
socket_path = "$RUN/mux.sock"
TOML
fi

ft_text() {  # <family dir> [pane id] -> that pane's text, whole history
  # The read's own diagnostics (attempts, chunk-layout and final-source
  # restarts) go to $S/get-text.err for a failure to quote.
  RUST_LOG=frankenterm::mux_text_diagnostics=trace WEZTERM_UNIX_SOCKET=$RUN/mux.sock \
    "$1/ft" robot get-text "${2:-0}" --tail 5000 2>"$S/get-text.err"
}
# The last text read's diagnostics summary, for a failure message.
text_read_diagnostics() {
  grep -h "text transaction ended" "$S/get-text.err" 2>/dev/null | tail -1 | cut -c1-500
}
pane_ids() {  # <family dir> -> the mux's pane ids, one per line
  WEZTERM_UNIX_SOCKET=$RUN/mux.sock "$1/ft" robot state 2>/dev/null | python3 -c 'import json,sys
for p in json.load(sys.stdin).get("data") or []: print(p["pane_id"])' 2>/dev/null
}
# <label> <family dir>: every pane but pane 0 (check_history's) shows its own
# ticks exactly once, from 0 with no gap.
check_other_panes() {
  [ "$PANES" -gt 1 ] || return 0
  local id ids text tag t n last dups good=0 silent=0
  ids=$(pane_ids "$2") || { fail "could not list panes after $1"; return; }
  for id in $ids; do
    text=$(ft_text "$2" "$id") || { fail "could not read pane $id after $1: $(text_read_diagnostics)"; continue; }
    tag=$(matching_lines -o "$MARK p[0-9]* tick" <<< "$text" | awk 'NR==1 {print $2}')
    if [ -z "$tag" ]; then
      # Pane 0 ticks untagged (check_history reads it); any other pane
      # without a tick row lost its history or could not be read.
      [[ "$text" == *"$MARK tick"* ]] && continue
      # The one silent pane: a read that worked and found nothing. A failed
      # read is empty too, and must not pass for it.
      if [ "$PANES_AT_START" -gt 3 ] && [ "$silent" = 0 ] \
        && [ "$(echo "$text" | python3 -c 'import json,sys
print("text" if json.load(sys.stdin)["data"]["text"].strip() else "empty")' 2>/dev/null)" = empty ]; then
        silent=1
        SEEN_SILENT=$(matching_pids "^$SILENT\$")
        if [ -n "$SEEN_SILENT" ] && [ "$SEEN_SILENT" = "$SILENT_PID" ]; then good=$((good + 1)); continue; fi
        fail "the silent pane's process changed after $1: ${SILENT_PID:-none} -> ${SEEN_SILENT:-none}"
        continue
      fi
      fail "pane $id shows no tick rows after $1 (get-text: $(echo "$text" | head -c 900); read: $(text_read_diagnostics))"
      continue
    fi
    t=$(matching_lines -o "$MARK $tag tick [0-9]*" <<< "$text" | awk '{print $4}' | sort -n)
    n=$(matching_lines -c . <<< "$t")
    last=$(tail -1 <<< "$t")
    dups=$(uniq -d <<< "$t" | matching_lines -c .)
    if [ "$(head -1 <<< "$t")" = 0 ] && [ "$n" = $((last + 1)) ] && [ "$dups" = 0 ]; then
      good=$((good + 1))
    else
      fail "pane $id ($tag) history after $1: rows=$n last=$last duplicated=$dups"
    fi
  done
  [ "$good" = $((PANES - 1)) ] && pass "all $good other panes' histories intact after $1" \
    || fail "only $good of $((PANES - 1)) other panes intact after $1"
}
# <label> <family dir>: every tick printed so far appears exactly once, from
# tick 0 with no gap, and any burst rows still in the history are unique and
# contiguous up to the last one. A restore that kept a stale durable row and
# replayed it again, or dropped one, fails here.
check_history() {
  local text t first last n dups b bn bdups bfirst
  text=$(ft_text "$2") || { fail "could not read history after $1: $(text_read_diagnostics)"; return; }
  t=$(matching_lines -o "$MARK tick [0-9]*" <<< "$text" | awk '{print $3}' | sort -n)
  first=$(head -1 <<< "$t")
  last=$(tail -1 <<< "$t")
  n=$(matching_lines -c . <<< "$t")
  dups=$(uniq -d <<< "$t" | matching_lines -c .)
  if [ "$first" = 0 ] && [ "$n" -ge 6 ] && [ "$n" = $((last + 1)) ] && [ "$dups" = 0 ]; then
    pass "history intact after $1: ticks 0..$last once each"
  else
    fail "history after $1: first=$first last=$last rows=$n duplicated=$dups (read: $(text_read_diagnostics))"
  fi
  [ "$SOAK" -gt 0 ] || return 0
  # get-text is JSON: rows are joined by escaped newlines, so match unanchored.
  b=$(matching_lines -o 'burst [0-9]*' <<< "$text" | awk '{print $2}' | sort -n)
  bn=$(matching_lines -c . <<< "$b")
  bdups=$(uniq -d <<< "$b" | matching_lines -c .)
  bfirst=$(head -1 <<< "$b")
  if [ "$bn" -ge 1 ] && [ "$bdups" = 0 ] && [ "$(tail -1 <<< "$b")" = 2999 ] \
    && [ "$bn" = $((3000 - bfirst)) ]; then
    pass "burst history intact after $1: rows $bfirst..2999 once each"
  else
    fail "burst history after $1: rows=$bn first=${bfirst:-none} duplicated=$bdups"
  fi
}
child_pid() { matching_pids "^/bin/bash -c .*echo \"$MARK tick" | sed -n '1p'; }
count() {  # <directory> <filename glob>
  local file pattern=$2 total=0
  [[ -d "$1" && -r "$1" && -x "$1" ]] || { echo "Cannot read $1" >&2; return 1; }
  for file in "$1"/*; do
    [[ -e "$file" || -L "$file" ]] || continue
    # shellcheck disable=SC2053 # Callers supply filename globs such as *.segment-*.ftgout.
    [[ ${file##*/} == $pattern ]] && total=$((total + 1))
  done
  echo "$total"
}
# Restores so far of a checkpoint holding images (the mux logs each one).
# An image pane's checkpoint holds its iTerm PNG and two Kitty images, and
# with E2E_IMAGE_SCROLL the scroll image, read back from durable storage.
SHOWN=3
[ "$SCROLL" -gt 0 ] && SHOWN=4
image_restores() {
  matching_lines -o "restoring a terminal checkpoint holding [0-9]* image" \
    "$STATE/logs/mux-server.log" 2>/dev/null | awk -v shown="$SHOWN" '$6 >= shown' | wc -l | tr -d ' '
}
# <label> <restores before it>: with E2E_IMAGES, every image pane restored its images.
check_image_restores() {
  [ "$IMAGES" = 1 ] || return 0
  local restored
  restored=$(image_restores)
  restored=$((restored - $2))
  [ "$restored" -ge $(( PANES / 2 )) ] \
    && pass "$1 restored images ($restored checkpoints holding $SHOWN images, $(( PANES / 2 )) image panes)" \
    || fail "$1 restored images from $restored checkpoints holding $SHOWN images for $(( PANES / 2 )) image panes"
}

# A private workspace, so a send needs no watcher, and no prompt requirement,
# as pane 0 runs a loop rather than a shell.
mkdir -m 700 "$S/ft-ws"
{
  printf '[storage]\ndb_path = "ft.db"\n\n[vendored]\nmux_socket_path = "%s"\n\n' "$RUN/mux.sock"
  printf '[safety]\nrate_limit_per_pane = 1000000\nrate_limit_global = 1000000\nrequire_prompt_active = false\n'
} > "$S/ft-ws/ft.toml"
chmod 600 "$S/ft-ws/ft.toml"
ft_send() {  # <family dir> <line>; true when the mux applied it
  local reply
  reply=$(env -u RUST_LOG WEZTERM_UNIX_SOCKET="$RUN/mux.sock" FRANKENTERM_UNIX_SOCKET="$RUN/mux.sock" \
    FT_WORKSPACE="$S/ft-ws" FT_WEZTERM_CLI="$S/external-cli-disabled" FT_METRICS_ENABLED=false \
    "$1/ft" -c "$S/ft-ws/ft.toml" send 0 "$2" --no-paste 2>>"$S/ft-send.err")
  case $reply in
    *'"status": "allowed"'*) return 0 ;;
    *) echo "$reply" | tee -a "$S/ft-send.refused" | grep -m1 '"error":' | cut -c1-200; return 1 ;;
  esac
}
# <label> <family dir>: one more line reaches pane 0 exactly once, and last.
check_one_input() {
  ft_send "$2" "e2e-input-$1" || fail "input after $1 was refused"
  sleep 1
  [ "$(tail -1 "$RECEIVED" 2>/dev/null)" = "e2e-input-$1" ] \
    && [ "$(grep -c "^e2e-input-$1\$" "$RECEIVED")" = 1 ] \
    && pass "input reached pane 0 once after $1" \
    || fail "input after $1 did not reach pane 0 exactly once"
}

step "install $(basename "$OLD")"
if "$TOOL" install --family "$OLD" --manager direct; then pass "install"; else fail "install"; fi
sleep 4
PID1=$(child_pid)
[ -n "$PID1" ] && pass "pane process $PID1 running" || fail "no pane process"
# Every later step counts panes: say plainly if the startup hook's spawns fell
# short, and go on with the panes that came up.
UP=0
for _ in $(seq 120); do
  UP=$(pane_ids "$OLD" | grep -c .) || UP=0
  [ "$UP" -ge "$PANES" ] && break
  sleep 1
done
if [ "$UP" = "$PANES" ]; then
  pass "all $PANES panes up"
else
  fail "only $UP of $PANES panes came up at startup"
  PANES=$UP
fi
SILENT_PID=$(matching_pids "^$SILENT\$")
# An operator may run status or upgrade from a workspace bound to a different
# mux. Its config and pane environment must not replace this instance's census.
mkdir -m 700 "$S/other-workspace"
printf '[vendored]\nmux_socket_path = "%s"\n' "$S/other.sock" > "$S/other-workspace/ft.toml"
expected_ids=$(pane_ids "$OLD" | sort -n | paste -sd ' ' -) || expected_ids=""
host_status=$(FT_WORKSPACE="$S/other-workspace" WEZTERM_UNIX_SOCKET="$S/other.sock" \
  FRANKENTERM_UNIX_SOCKET="$S/other.sock" "$TOOL" status) || fail "host status failed"
printf '%s\n' "$host_status"
if [ -n "$expected_ids" ] && printf '%s\n' "$host_status" | grep -Fxq "pane ids:        [$expected_ids]"; then
  pass "host inventory pinned to managed mux from another workspace"
else
  fail "host inventory from another workspace did not match managed pane ids [$expected_ids]"
fi

if [ "$SOAK" -gt 0 ]; then
  step "soak ${SOAK}s"
  LOG=$STATE/logs/mux-server.log
  BEFORE_SOAK=0
  if [ "$SYNC_FRAMES" = 1 ]; then
    # Startup and the initial 3,000-line burst can both publish roots before
    # the pane starts drawing frames. Start counting after its first ESU.
    for _ in $(seq 120); do
      frame_text=$(ft_text "$OLD" 0) || frame_text=""
      [[ "$frame_text" == *"$MARK tick 0"* ]] && break
      sleep 1
    done
    [[ "$frame_text" == *"$MARK tick 0"* ]] || { fail "no complete synchronized frame"; exit 1; }
    BEFORE_SOAK=$(matching_lines -c "published local generation" "$LOG")
  fi
  sleep $(( SOAK / 2 ))
  HALFWAY=$(matching_lines -c "published local generation" "$LOG")
  sleep $(( SOAK - SOAK / 2 ))
  PUBLISHED=$(matching_lines -c "published local generation" "$LOG")
  REJECTED=$(matching_lines -cE "capture_rejected|capture_stale|admission exhausted" "$LOG")
  DISABLED=$(matching_lines -cE "disabled=true|publication lane disabled" "$LOG")
  RECV=$STATE/receiver/guardian-output-v3
  BROK=$STATE/broker/guardian-output-v3
  UPLOADS=$(count "$RECV" 'checkpoint-pane-*candidate.ftgcp')
  GENESIS=$(count "$RECV" 'checkpoint-genesis-*candidate.ftgcp')
  MEMBERS=$(count "$RECV" 'checkpoint-catalog-pane-*.ftgccommit')
  RSEG=$(count "$RECV" '*.segment-*.ftgout')
  BSEG=$(count "$BROK" '*.segment-*.ftgout')
  echo "published=$PUBLISHED (halfway $HALFWAY) rejected=$REJECTED disabled=$DISABLED stage_pane_uploads=$UPLOADS stage_genesis=$GENESIS catalog_members=$MEMBERS guardian_segments=$RSEG broker_segments=$BSEG"
  # A busy guardian may refuse a round now and then; what matters is that
  # recovery keeps advancing and never disables itself.
  [ "$HALFWAY" -gt "$BEFORE_SOAK" ] && [ "$PUBLISHED" -gt "$HALFWAY" ] \
    && pass "recovery kept publishing ($HALFWAY generations by halfway, $PUBLISHED by the end)" \
    || fail "recovery stalled ($HALFWAY generations by halfway, $PUBLISHED by the end)"
  [ "$DISABLED" = 0 ] && pass "recovery never disabled itself" \
    || fail "recovery disabled itself $DISABLED time(s)"
  # Each pane holds at most its newest acknowledged upload, one in flight and
  # its Genesis upload (reclaimed only when the stage runs short of room); an
  # acknowledgement reclaims the pane's older uploads. Catalogs and journals
  # are per pane too.
  [ $((UPLOADS + GENESIS)) -le $((3 * PANES)) ] \
    && pass "stage bounded ($UPLOADS pane + $GENESIS genesis uploads, $PANES pane(s))" \
    || fail "stage holds $UPLOADS pane + $GENESIS genesis uploads for $PANES pane(s)"
  [ "$MEMBERS" -le $((8 * PANES)) ] && pass "catalogs bounded ($MEMBERS members, $PANES pane(s))" \
    || fail "catalogs hold $MEMBERS members for $PANES pane(s)"
  [ "$RSEG" -le $((4 * PANES)) ] && [ "$BSEG" -le $((4 * PANES)) ] \
    && pass "journals bounded (guardian $RSEG, broker $BSEG segments, $PANES pane(s))" \
    || fail "journal segments: guardian $RSEG, broker $BSEG for $PANES pane(s)"
fi

if [ "$INPUT_LINES" -gt 0 ]; then
  step "input: $INPUT_LINES lines into pane 0"
  LOG=$STATE/logs/mux-server.log
  REFUSED=0
  for k in $(seq "$INPUT_LINES"); do
    ft_send "$OLD" "e2e-input-$k" || REFUSED=$((REFUSED + 1))
  done
  sleep 2
  EXPECTED=$(for k in $(seq "$INPUT_LINES"); do echo "e2e-input-$k"; done)
  ARRIVED=$(matching_lines -c . "$RECEIVED") || ARRIVED=0
  [ "$REFUSED" = 0 ] && pass "the mux applied all $INPUT_LINES lines" \
    || fail "the mux refused $REFUSED of $INPUT_LINES lines"
  [ "$(cat "$RECEIVED")" = "$EXPECTED" ] \
    && pass "pane 0 received all $INPUT_LINES lines once each, in order" \
    || fail "pane 0 received $ARRIVED lines, not the $INPUT_LINES sent, once each and in order"
  # A capture of 60 panes takes tens of seconds, so allow several.
  BEFORE=$(matching_lines -c "published local generation" "$LOG")
  AFTER=$BEFORE
  for k in $(seq 150); do
    [ "$AFTER" -gt "$BEFORE" ] && break
    sleep 1
    AFTER=$(matching_lines -c "published local generation" "$LOG")
  done
  [ "$AFTER" -gt "$BEFORE" ] && pass "recovery kept publishing after the input" \
    || fail "recovery published nothing in the 150 s after the input"
fi

step "upgrade -> $(basename "$NEW")"
UPGRADE_FLAGS=()
# One available build: still prove a real lossless restart onto the same family.
[ "$(cd "$OLD" && pwd -P)" = "$(cd "$NEW" && pwd -P)" ] && UPGRADE_FLAGS=(--force)
# bash 3.2 (macOS /bin/bash) calls an empty "${a[@]}" unbound under set -u.
RESTORES=$(image_restores)
if "$TOOL" upgrade --family "$NEW" ${UPGRADE_FLAGS[@]+"${UPGRADE_FLAGS[@]}"}; then
  pass "upgrade reported success"
else
  fail "upgrade"
fi
PID2=$(child_pid)
[ -n "$PID1" ] && [ "$PID1" = "$PID2" ] && pass "same pane process after upgrade ($PID2)" \
  || fail "pane process changed across upgrade: $PID1 -> ${PID2:-none}"
check_history upgrade "$NEW"
check_other_panes upgrade "$NEW"
check_image_restores upgrade "$RESTORES"
[ "$INPUT_LINES" -gt 0 ] && check_one_input upgrade "$NEW"

if [ "$POST_SOAK" -gt 0 ]; then
  # The successor must go on publishing recovery generations: a catalog
  # member its replays pin once kept it from adopting any checkpoint.
  step "successor soak ${POST_SOAK}s"
  LOG=$STATE/logs/mux-server.log
  BEFORE=$(matching_lines -c "published local generation" "$LOG")
  sleep "$POST_SOAK"
  AFTER=$(matching_lines -c "published local generation" "$LOG")
  REFUSED=$(matching_lines -c "rejected with CapacityExhausted" "$LOG")
  echo "successor published=$((AFTER - BEFORE)) capacity_refusals=$REFUSED"
  [ "$AFTER" -gt "$BEFORE" ] \
    && pass "the successor kept publishing ($((AFTER - BEFORE)) generations in ${POST_SOAK}s)" \
    || fail "the successor published no recovery generation in ${POST_SOAK}s"
fi

step "rollback"
RESTORES=$(image_restores)
if "$TOOL" rollback; then pass "rollback reported success"; else fail "rollback"; fi
PID3=$(child_pid)
[ "$PID1" = "$PID3" ] && pass "same pane process after rollback" || fail "pane process changed across rollback"
check_history rollback "$OLD"
check_other_panes rollback "$OLD"
check_image_restores rollback "$RESTORES"
[ "$INPUT_LINES" -gt 0 ] && check_one_input rollback "$OLD"

end_pane() {  # <pane index>
  local child
  child=$(matching_pids "^/bin/bash -c .*echo \"$MARK p$1 tick" | sed -n '1p')
  if [ -z "$child" ]; then
    fail "pane p$1 has no child to end"
    return
  fi
  kill -KILL "$child" || { fail "could not stop pane p$1"; return; }
  pass "pane p$1's child killed"
  PANES=$((PANES - 1))
}
# The guardian's reason to exist: the mux dies at a moment nobody chose, here
# in the middle of a capture, and its service manager starts it again.
# Not seq: BSD seq counts down, so E2E_MUX_CRASHES=0 would crash it twice.
for (( round = 1; round <= ${E2E_MUX_CRASHES:-2}; round++ )); do
  step "mux crash $round"
  LOG=$STATE/logs/mux-server.log
  RESTORES=$(image_restores)
  # The second round of every three dies with a line being typed at it.
  SENDER=""
  if [ "$INPUT_LINES" -gt 0 ] && [ $(( round % 3 )) = 2 ]; then
    ( k=0; while :; do ft_send "$OLD" "e2e-race-$round-$k" > /dev/null || true; k=$((k + 1)); done ) &
    SENDER=$!
    sleep 2
  fi
  # A pane's child can die just after the last recovery root named the pane.
  if [ "$round" = 1 ] && [ "$PANES_AT_START" -gt 3 ]; then
    end_pane $((PANES_AT_START - 2))
    sleep 1
  fi
  MUX=$(cat "$STATE/run.mux-server.pid")
  ps -o pid=,command= -p "$MUX" | cut -c1-120
  kill -KILL "$MUX" || { fail "could not stop mux $MUX"; exit 1; }
  pass "mux $MUX killed"
  for _ in $(seq 40); do kill -0 "$MUX" 2>/dev/null || break; sleep 0.25; done
  if [ -n "$SENDER" ]; then
    stop_helper "$SENDER"
    SENDER=""
  fi
  # Or while no mux runs at all.
  [ "$round" = 2 ] && [ "$PANES_AT_START" -gt 4 ] && end_pane $((PANES_AT_START - 3))
  # Output printed while no mux runs must not be lost either.
  sleep 5
  # Every third round's successor dies too, part way through its restore.
  if [ $(( round % 3 )) = 0 ]; then
    "$TOOL" install --family "$OLD" --manager direct > /dev/null 2>&1 &
    RESTARTER=$!
    sleep $(( 1 + round / 3 ))
    MUX=$(cat "$STATE/run.mux-server.pid")
    matching_lines -c . "$LOG" | sed 's/^/log lines at the second kill: /'
    kill -KILL "$MUX" || { fail "could not stop restoring mux $MUX"; exit 1; }
    pass "restoring mux $MUX killed"
    for _ in $(seq 40); do kill -0 "$MUX" 2>/dev/null || break; sleep 0.25; done
    stop_helper "$RESTARTER"
    RESTARTER=""
    sleep 1
  fi
  CRASH_BEFORE=$(matching_lines -c "published local generation" "$LOG")
  CRASH_T0=$(date +%s)
  if "$TOOL" install --family "$OLD" --manager direct; then pass "the mux came back"; else fail "the mux did not come back"; fi
  IDS=""
  for _ in $(seq 120); do
    IDS=$(pane_ids "$OLD" | grep -c .) || IDS=0
    [ "$IDS" = "$PANES" ] && break
    sleep 1
  done
  echo "restored $IDS of $PANES panes in $(( $(date +%s) - CRASH_T0 )) s"
  [ "$IDS" = "$PANES" ] && pass "all $PANES panes back after crash $round" \
    || fail "only ${IDS:-0} of $PANES panes after crash $round"
  PIDC=$(child_pid)
  [ "$PID1" = "$PIDC" ] && pass "same pane process after crash $round" \
    || fail "pane process changed across crash $round: $PID1 -> ${PIDC:-none}"
  check_history "crash-$round" "$OLD"
  check_other_panes "crash-$round" "$OLD"
  check_image_restores "crash-$round" "$RESTORES"
  [ "$INPUT_LINES" -gt 0 ] && check_one_input "crash-$round" "$OLD"
  if [ "$INPUT_LINES" -gt 0 ]; then
    REPEATED=$(sort "$RECEIVED" | uniq -d | matching_lines -c .)
    [ "$REPEATED" = 0 ] && pass "no line reached pane 0 twice ($(grep -c . "$RECEIVED") so far)" \
      || fail "$REPEATED line(s) reached pane 0 twice after crash $round"
  fi
  AFTER=$CRASH_BEFORE
  for _ in $(seq 150); do
    [ "$AFTER" -gt "$CRASH_BEFORE" ] && break
    sleep 1
    AFTER=$(matching_lines -c "published local generation" "$LOG")
  done
  [ "$AFTER" -gt "$CRASH_BEFORE" ] && pass "recovery published again after crash $round" \
    || fail "recovery published nothing in the 150 s after crash $round"
done

# A pane whose child ends while its mux runs: once two recovery roots without
# it commit, the mux releases it, the guardian forgets it, and the broker
# retires it and deletes its Spawn and lease journals (ft-9ojeh).
if [ "$PANES_AT_START" -gt 5 ]; then
  step "a pane ends while the mux runs"
  GLOG=$STATE/logs/pty-guardian.log
  RETIRED=$(matching_lines -c "broker retired released pane" "$GLOG")
  SPAWN_FILES=$(count "$STATE/broker/spawn" '*')
  LEASE_FILES=$(count "$STATE/broker/lease" '*')
  end_pane $((PANES_AT_START - 4))
  T0=$(date +%s)
  for _ in $(seq 300); do
    [ "$(grep -c "broker retired released pane" "$GLOG")" -gt "$RETIRED" ] && break
    sleep 1
  done
  if [ "$(grep -c "broker retired released pane" "$GLOG")" -gt "$RETIRED" ]; then
    pass "the broker retired the ended pane $(( $(date +%s) - T0 )) s after it ended"
  else
    fail "no pane retired in the 300 s after one ended: $(grep "released pane" "$GLOG" | tail -2)"
  fi
  remaining_spawn=$(count "$STATE/broker/spawn" '*')
  remaining_lease=$(count "$STATE/broker/lease" '*')
  [ "$remaining_spawn" -lt "$SPAWN_FILES" ] \
    && [ "$remaining_lease" -lt "$LEASE_FILES" ] \
    && pass "its Spawn and lease journals are gone" \
    || fail "broker journals: spawn $SPAWN_FILES -> $remaining_spawn, lease $LEASE_FILES -> $remaining_lease"
  GONE=$(matching_lines "broker retired released pane" "$GLOG" | tail -1 | sed 's/.*released pane \([0-9a-f-]*\).*/\1/')
  if [ -z "$GONE" ]; then
    fail "the guardian log names no retired pane, so its files cannot be checked"
  else
    broker_files=$(count "$STATE/broker/guardian-output-v3" "*$GONE*")
    receiver_files=$(count "$STATE/receiver/guardian-output-v3" "*$GONE*")
    LEFT_FILES=$((broker_files + receiver_files))
    [ "$LEFT_FILES" = 0 ] && pass "no output, custody or checkpoint file names it" \
      || fail "$LEFT_FILES output-v3 file(s) still name retired pane $GONE"
  fi
  # A restart restores from the roots that let the pane go, and a root that
  # still named it would refuse to restore: every other pane must come back.
  MUX=$(cat "$STATE/run.mux-server.pid")
  kill -KILL "$MUX" || { fail "could not stop mux $MUX after retirement"; exit 1; }
  pass "mux $MUX killed after the retirement"
  for _ in $(seq 40); do kill -0 "$MUX" 2>/dev/null || break; sleep 0.25; done
  if "$TOOL" install --family "$OLD" --manager direct; then pass "the mux came back"; else fail "the mux did not come back after the retirement"; fi
  IDS=""
  for _ in $(seq 120); do
    IDS=$(pane_ids "$OLD" | grep -c .) || IDS=0
    [ "$IDS" = "$PANES" ] && break
    sleep 1
  done
  [ "$IDS" = "$PANES" ] && pass "all $PANES panes back after the retirement" \
    || fail "only ${IDS:-0} of $PANES panes after the retirement"
  check_history "the-retirement" "$OLD"
  check_other_panes "the retirement" "$OLD"
fi

step "power loss + reinstall"
for f in "$STATE"/run.*.pid; do
  [ -f "$f" ] || continue
  p=$(cat "$f")
  [[ "$p" =~ ^[1-9][0-9]*$ ]] || { fail "invalid service PID in $f"; exit 1; }
  kill -KILL "$p" 2>/dev/null || fail "could not stop service $p"
done
for p in $(matching_pids "$MARK "); do
  kill -KILL "$p" 2>/dev/null || { ! kill -0 "$p" 2>/dev/null || fail "pane $p still running"; }
done
sleep 1
if "$TOOL" install --family "$NEW" --manager direct; then pass "install after power loss"; else fail "install after power loss"; fi
sleep 4
PID4=$(child_pid)
[ -n "$PID4" ] && [ "$PID4" != "$PID1" ] && pass "fresh pane process $PID4 after power loss" \
  || fail "no fresh pane after power loss (${PID4:-none})"

step "teardown"
"$TOOL" stop-all --i-accept-pane-loss || fail "stop-all"
# Pane processes, and the broker, guardian and mux (their paths are in $S).
# stop-all waits for the services; a pane's shell learns its PTY closed
# (SIGHUP) only after the broker is gone, so give stragglers 10 s, and name
# whatever is still alive then.
LEFT=""
for _ in $(seq 20); do
  LEFT=$({ matching_pids "$MARK "; matching_pids "$S/"; } | sort -u | tr '\n' ' ')
  [ -z "$LEFT" ] && break
  sleep 0.5
done
if [ -z "$LEFT" ]; then
  pass "no leftover processes"
else
  fail "leftover processes: $LEFT"
  for p in $LEFT; do ps -o pid=,ppid=,etime=,command= -p "$p" 2>/dev/null || true; done
fi

echo "sandbox: $S"
if [ "$FAILS" = 0 ]; then echo "RESULT: PASS"; else echo "RESULT: FAIL ($FAILS)"; exit 1; fi
