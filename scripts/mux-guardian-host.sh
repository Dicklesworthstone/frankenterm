#!/usr/bin/env bash
# mux-guardian-host.sh — run a FrankenTerm mux whose panes survive mux upgrades.
#
# Panes are owned by a long-lived PTY broker + guardian pair
# (`frankenterm-pty-guardian broker-serve` / `serve`). The mux attaches to the
# guardian, publishes periodic encrypted recovery snapshots, and a replacement
# mux binary re-adopts every pane with `--recovery-restore`: same processes,
# same pane ids, same scrollback. Upgrading the mux therefore no longer kills
# the agents running in it.
#
# Usage (on the host):
#   mux-guardian-host.sh install  --family DIR [--accept-pane-loss] [--manager M]
#   mux-guardian-host.sh upgrade  --family DIR [--timeout SECS] [--force] [--recover]
#   mux-guardian-host.sh rollback
#   mux-guardian-host.sh status
#   mux-guardian-host.sh run-broker | run-guardian | run-mux     (service entry points)
#   mux-guardian-host.sh load-units          (launchd login loader: start what is not running)
#   mux-guardian-host.sh stop-all --i-accept-pane-loss            (tears everything down)
#
# DIR holds frankenterm-mux-server, frankenterm-pty-guardian and ft from ONE build.
# Manager M: systemd (Linux default), launchd (macOS default), direct (pid files;
# used by tests). FTG_INSTANCE=name runs an isolated instance (own paths, units,
# and mux socket) next to the default one, for testing on a live host.
# Re-running install rewrites the units with the current settings and starts
# whatever is not running; a running unit keeps its settings until it restarts
# (the mux: `upgrade --force` onto its current family). `upgrade --timeout`
# (default 90) bounds the new mux's restore, plus five seconds per guardian pane.
# `upgrade --recover` is for a mux that serves none of the panes the guardian
# still holds, as after an upgrade and its rollback both failed: it starts
# DIR's mux to restore them, where a stop-all would end them.
# Management operations on one FTG_BASE are serialized. A competing operation
# fails with exit 75; FTG_OPERATION_LOCK_TIMEOUT sets a bounded wait (0-60
# seconds, default 0). Status and the run-* service entry points remain usable.
# Mux inventory reads are limited to 16 MiB and FTG_INVENTORY_TIMEOUT seconds
# (1-60, default 10). An unreadable inventory is never an empty-pane receipt.
#
# Invariants:
#   * The broker owns every pane's child process. It is never restarted by this
#     tool except by `stop-all` or `install --accept-pane-loss`; a broker restart
#     ends every pane.
#   * The guardian and broker keep running the family pinned at install
#     (`guardian-family`); `upgrade` replaces only the mux (`mux-current`).
#   * A refused stale socket is retired by rename into a private .stale-*
#     directory alongside the endpoint. Indeterminate probes leave it in place.
set -euo pipefail
# The guardian refuses group- or world-writable directories on its paths, and
# a host umask of 002 creates exactly those. Keep any stricter umask.
umask "$(printf '%04o' $(( 8#$(umask) | 8#022 )))"

SELF=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
INSTANCE=${FTG_INSTANCE:-}
SUFFIX=${INSTANCE:+-$INSTANCE}
OS=$(uname -s)
BASE=${FTG_BASE:-$HOME/.local/lib/frankenterm-guardian$SUFFIX}
STATE=${FTG_STATE:-$HOME/.local/state/frankenterm-guardian$SUFFIX}
CONFIG_DIR=${FTG_CONFIG_DIR:-$HOME/.config/frankenterm}
MUX_TOML=${FTG_MUX_TOML:-$CONFIG_DIR/mux-server$SUFFIX.toml}
RECOVERY_INTERVAL=${FTG_RECOVERY_INTERVAL:-10}

if [ "$OS" = Linux ] && [ -n "${XDG_RUNTIME_DIR:-}" ]; then
  RUN=${FTG_RUN:-$XDG_RUNTIME_DIR/frankenterm-guardian$SUFFIX}
else
  RUN=${FTG_RUN:-$STATE/run}
fi
BROKER_SOCK=$RUN/broker.sock
GUARDIAN_SOCK=$RUN/guardian.sock
REC=$STATE/recovery

log() { printf '[%s] %s\n' "$(date '+%F %T')" "$*" >&2; }
die() { log "ERROR: $*"; exit 1; }

default_manager() {
  case "$OS" in
    Linux) echo systemd ;;
    Darwin) echo launchd ;;
    *) echo direct ;;
  esac
}
MANAGER=${FTG_MANAGER:-}

# ------------------------------------------------------- operation ownership ---
acquire_operation_lock() {  # <operation>; the calling shell owns descriptor 9
  # Family links, recorded launchers and service changes form one operation.
  # Lock their shared authority, BASE, even if callers choose different STATE
  # paths. Keep the lock inode permanently: unlinking a held lock lets a second
  # caller lock a different inode and enter the same critical section.
  local operation=$1 lock=$BASE/host-operation.lock saved_umask status
  command -v python3 >/dev/null 2>&1 \
    || die "operation_lock_unavailable: python3 with fcntl is required"
  mkdir -p "$BASE" || die "operation_lock_unavailable: cannot create $BASE"
  if [ -L "$lock" ] || { [ -e "$lock" ] && [ ! -f "$lock" ]; }; then
    die "operation_lock_invalid: $lock must be a regular file, not a symlink"
  fi
  saved_umask=$(umask)
  umask 077
  exec 9>> "$lock" || die "operation_lock_unavailable: cannot open $lock"
  umask "$saved_umask"
  # flock is attached to the shared open-file description on Linux/macOS.
  # Python acquires it; this shell keeps descriptor 9 open until the entire
  # operation exits. There is no PID file to go stale and no trap that can
  # release ownership before a synchronous child has finished mutating state.
  if python3 - "$operation" "$lock" "${FTG_OPERATION_LOCK_TIMEOUT:-0}" <<'PY'
import errno
import fcntl
import os
import re
import stat
import sys
import time

operation, path, timeout_text = sys.argv[1:]

def fail(code, message, status=73):
    print(f"ERROR: {code}: {message}", file=sys.stderr)
    sys.exit(status)

if re.fullmatch(r"[0-9]{1,2}", timeout_text) is None or int(timeout_text) > 60:
    fail("operation_lock_invalid", "FTG_OPERATION_LOCK_TIMEOUT must be whole seconds from 0 to 60")

def validate_lock():
    opened = os.fstat(9)
    named = os.stat(path, follow_symlinks=False)
    if (not stat.S_ISREG(opened.st_mode) or not stat.S_ISREG(named.st_mode)
            or (opened.st_dev, opened.st_ino) != (named.st_dev, named.st_ino)
            or opened.st_uid != os.geteuid() or opened.st_nlink != 1
            or opened.st_mode & 0o022):
        fail("operation_lock_invalid", "host lock must remain an owned regular file with one link and no group/other write access")

try:
    validate_lock()
    deadline = time.monotonic() + int(timeout_text)
    while True:
        try:
            fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
            break
        except OSError as error:
            if error.errno not in (errno.EACCES, errno.EAGAIN):
                raise
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                fail("operation_lock_busy",
                     f"{operation} refused: another host operation owns {path}; "
                     f"waited {timeout_text}s", 75)
            time.sleep(min(0.1, remaining))
    validate_lock()
except OSError as error:
    fail("operation_lock_unavailable", f"cannot acquire host operation lock: {error}")
PY
  then
    return 0
  else
    status=$?
    exec 9>&-
    return "$status"
  fi
}

# ---------------------------------------------------------------- families ---
family_component_version() {  # <dir> <binary> -> <package version> <revision or unknown>
  local d=$1 b=$2 output value version suffix revision=unknown
  # Do not pipe through head/awk: a failed probe must remain a failure even
  # when it printed a plausible version before exiting. publish_family runs
  # in a command substitution, where errexit alone cannot enforce that.
  output=$("$d/$b" --version) || die "cannot read $b version from $d"
  case "$output" in "$b "*) ;; *) die "family $d has invalid $b --version output" ;; esac
  value=${output#"$b "}
  version=${value%% *}
  suffix=${value#"$version"}
  local version_pattern='^[0-9]+[.][0-9]+[.][0-9]+(-[0-9A-Za-z-]+([.][0-9A-Za-z-]+)*)?([+][0-9A-Za-z-]+([.][0-9A-Za-z-]+)*)?$'
  [[ $version =~ $version_pattern ]] || die "family $d has invalid $b package version"
  if [ -n "$suffix" ]; then
    local revision_pattern='^ [(]([0-9a-f]{7,40}|unknown)([+]dirty)?[)]$'
    [[ $suffix =~ $revision_pattern ]] || die "family $d has invalid $b source revision"
    revision=${BASH_REMATCH[1]}
  fi
  printf '%s %s\n' "$version" "$revision"
}

family_tag() {  # <dir> -> <version>-<id7>, from the mux server's own --version
  local metadata ver rev
  metadata=$(family_component_version "$1" frankenterm-mux-server) || return 1
  ver=${metadata%% *}
  rev=${metadata#* }
  # "frankenterm-mux-server 0.15.21 (d2ec2d45aa2e...)"; builds without a git
  # checkout say "(unknown)", so fall back to the binary's content hash.
  if [ "$rev" = unknown ]; then
    rev=$(content_hash "$1/frankenterm-mux-server") || return 1
    rev=b$rev
  else
    rev=${rev:0:7}
  fi
  printf '%s-%s\n' "$ver" "$rev"
}

check_family() {  # <dir>
  local d=$1 b metadata version="" revision=unknown observed_version observed_revision
  for b in frankenterm-mux-server frankenterm-pty-guardian ft; do
    [ -x "$d/$b" ] || die "family $d lacks executable $b"
  done
  for b in frankenterm-mux-server frankenterm-pty-guardian ft; do
    metadata=$(family_component_version "$d" "$b") || return 1
    observed_version=${metadata%% *}
    observed_revision=${metadata#* }
    [ -z "$version" ] || [ "$version" = "$observed_version" ] \
      || die "family $d mixes versions ($version versus $observed_version from $b)"
    version=$observed_version
    # The guardian currently reports only its package version. Gitless and
    # unsealed developer builds remain usable: these are declared metadata
    # checks, not proof of a shared sealed build identity. Whenever sources
    # are known, reject a mismatch and retain the longest available revision
    # so two full hashes sharing a seven-character prefix are not conflated.
    [ "$observed_revision" != unknown ] || continue
    if [ "$revision" = unknown ] || [[ $observed_revision = "$revision"* ]]; then
      revision=$observed_revision
    elif [[ $revision != "$observed_revision"* ]]; then
      die "family $d mixes source revisions ($revision versus $observed_revision from $b)"
    fi
  done
  return 0
}

content_hash() {  # <file> -> first 6 hex of its sha256
  (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | cut -c1-6
}

same_family() {  # <dir> <dir>: the three binaries are byte-identical
  local b
  for b in frankenterm-mux-server frankenterm-pty-guardian ft; do
    cmp -s "$1/$b" "$2/$b" || return 1
  done
}

publish_family() {  # <src dir> -> echoes installed dir; immutable once published
  # Runs inside $(...), where bash suspends set -e: every step checks itself.
  local src=$1 tag dest b
  check_family "$src" || return 1
  tag=$(family_tag "$src") || die "cannot read family version from $src"
  dest=$BASE/families/$tag
  # The tag names a commit, not the bytes: a build from a dirty tree shares
  # its commit's tag. Never let it silently stand for another build.
  if [ -d "$dest" ] && ! same_family "$src" "$dest"; then
    tag=$tag-b$(content_hash "$src/frankenterm-mux-server")
    dest=$BASE/families/$tag
    if [ -d "$dest" ] && ! same_family "$src" "$dest"; then
      die "family $tag is already published with other binaries"
    fi
  fi
  if [ -d "$dest" ]; then
    log "family $tag already published"
  else
    # Only the three binaries: a family dir may be a whole cargo target dir
    # (gigabytes of build output) or an app bundle's MacOS dir.
    mkdir -p "$dest.partial.$$" || die "cannot create $dest.partial.$$"
    for b in frankenterm-mux-server frankenterm-pty-guardian ft; do
      cp -p "$src/$b" "$dest.partial.$$/$b" || die "copying $src/$b failed"
      chmod 0755 "$dest.partial.$$/$b" || die "cannot mark $b executable"
    done
    same_family "$src" "$dest.partial.$$" || die "the copy of $src does not match it"
    mv "$dest.partial.$$" "$dest" || die "cannot publish family $tag"
    log "published family $tag"
  fi
  echo "$dest"
}

link_target() { [ -L "$1" ] && readlink "$1" || true; }
set_link() {  # <link> <target>, replaced atomically
  ln -sfn "$2" "$1.new.$$"
  # Replace the link itself: a plain `mv` onto a link to a directory moves
  # the new link into that directory and leaves the old link in place.
  if [ "$OS" = Darwin ]; then
    mv -fh "$1.new.$$" "$1"
  else
    mv -fT "$1.new.$$" "$1"
  fi
}
guardian_bin() { echo "$BASE/guardian-family/frankenterm-pty-guardian"; }

# ------------------------------------------------------------------- state ---
private_dir() { mkdir -p "$1"; chmod 0700 "$1"; }

provision_state() {
  local g
  g=$(guardian_bin)
  private_dir "$STATE"; private_dir "$STATE/receiver"; private_dir "$STATE/broker"
  private_dir "$STATE/broker/spawn"; private_dir "$STATE/broker/lease"
  private_dir "$REC"; private_dir "$RUN"
  # Provision only a missing token. An existing one is what the services
  # validate on every request, and a pinned guardian whose provision-token
  # predates the lock-free existing-token check waits for a running guardian
  # to go idle, which it rarely does, and times out.
  local t
  for t in "$STATE/receiver/token" "$STATE/broker/token"; do
    [ -e "$t" ] || "$g" provision-token --token-path "$t" >/dev/null
  done

  local ft=$BASE/guardian-family/ft
  if [ ! -e "$REC/ids.env" ]; then
    (umask 077
     {
       echo "FTG_NAMESPACE=$(openssl rand -hex 32)"
       echo "FTG_POLICY=$(openssl rand -hex 32)"
       echo "FTG_ROOT_ID=$(openssl rand -hex 32)"
       echo "FTG_SESSION=$(hostname -s)$SUFFIX"
     } > "$REC/ids.env.partial" && mv "$REC/ids.env.partial" "$REC/ids.env")
    log "recovery identities created"
  fi
  # shellcheck disable=SC1091
  . "$REC/ids.env"
  if [ ! -e "$REC/kek" ]; then
    (umask 077; head -c 32 /dev/urandom > "$REC/kek.partial" && mv "$REC/kek.partial" "$REC/kek")
    log "recovery wrapping key created"
  fi
  prepare_recovery_store
  if [ ! -d "$REC/enroll" ]; then
    (cd "$STATE" && "$ft" snapshot enroll-recovery-key --root "$REC/enroll" --wrapping-key "$REC/kek" \
       --namespace-id "$FTG_NAMESPACE" --policy-id "$FTG_POLICY" --format json >/dev/null) \
      || die "recovery key enrollment failed"
    log "recovery key enrolled"
  fi
}

prepare_recovery_store() {
  [ -d "$REC/store" ] && return 0
  (cd "$STATE" && "$BASE/guardian-family/ft" snapshot prepare-recovery-store --root "$REC/store" \
     --format json >/dev/null) || die "recovery store preparation failed"
  log "recovery store prepared"
}

write_default_mux_toml() {
  [ -e "$MUX_TOML" ] && return 0
  mkdir -p "$CONFIG_DIR"
  local shell=${FTG_SHELL:-${SHELL:-/bin/bash}}
  {
    echo "# Written by mux-guardian-host.sh; edit freely. Panes are spawned by the guardian."
    echo "default_prog = [\"$shell\", \"-l\"]"
    echo "scrollback_lines = 100000"
    echo "mux_output_parser_buffer_size = 524288"
    echo "mux_output_parser_coalesce_delay_ms = 3"
    if [ -n "$INSTANCE" ] && [ -n "${XDG_DATA_HOME:-}" ]; then
      # service_env hands this instance's units XDG_DATA_HOME to keep its
      # scrollback store apart. The mux resolves its store first and then
      # removes these variables, so its panes keep the user's own XDG_DATA_HOME
      # (the first three are the mux's default removals). A top-level key, so
      # it precedes the unix_domains table below.
      echo "mux_env_remove = [\"SSH_AUTH_SOCK\", \"SSH_CLIENT\", \"SSH_CONNECTION\", \"XDG_DATA_HOME\"]"
    fi
    if [ -n "$INSTANCE" ]; then
      # An isolated instance must not take the default mux socket.
      echo ""
      echo "[[unix_domains]]"
      echo "name = \"unix\""
      echo "socket_path = \"$RUN/mux.sock\""
    fi
  } > "$MUX_TOML"
  log "wrote $MUX_TOML"
}

# ----------------------------------------------------------------- sockets ---
socket_has_listener() {  # <path>; readiness probe, never authority to retire
  python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.settimeout(1); s.connect(sys.argv[1])' "$1" 2>/dev/null
}

exec_socket_service() {  # <socket> <service executable> <args...>
  # Hold a per-endpoint POSIX record lock through exec. Forked pane children
  # do not inherit record locks. A second launcher cannot retire an endpoint
  # while the first is between removing the stale socket and listening.
  exec python3 - "$@" <<'PY'
import fcntl
import os
import socket
import stat
import sys
import tempfile

path = sys.argv[1]
try:
    lock = os.open(path + ".service-lock",
                   os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    opened = os.fstat(lock)
    if (not stat.S_ISREG(opened.st_mode) or opened.st_uid != os.geteuid()
            or opened.st_nlink != 1 or opened.st_mode & 0o022):
        sys.exit(f"invalid service lock for {path}")
    fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    os.set_inheritable(lock, True)
    try:
        before = os.lstat(path)
    except FileNotFoundError:
        before = None
    if before is not None:
        if not stat.S_ISSOCK(before.st_mode):
            sys.exit(f"refusing to move non-socket endpoint {path}")
        # A full backlog, timeout or permissions error cannot establish that
        # the owner of an endpoint (including an older family) has exited.
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
            probe.settimeout(1)
            try:
                probe.connect(path)
            except ConnectionRefusedError:
                pass
            else:
                sys.exit(f"{path} is live; refusing to start a second listener")
        # RUN may be a tmpfs while STATE is on disk. A same-filesystem rename
        # retains the exact socket, including on repeated recovery attempts.
        archive = tempfile.mkdtemp(prefix=".stale-", dir=os.path.dirname(path))
        try:
            if not os.path.samestat(before, os.lstat(path)):
                raise OSError("socket endpoint changed during probe")
            destination = os.path.join(archive, os.path.basename(path))
            os.rename(path, destination)
        except OSError:
            os.rmdir(archive)
            raise
        print(f"moved stale socket {path} to {destination}", file=sys.stderr)
    os.execv(sys.argv[2], sys.argv[2:])
except OSError as error:
    sys.exit(f"cannot start service on {path}: {error}")
PY
}

guardian_probe() {  # prints "ready <panes>" or "down"; logs why when down
  # One probe can lose its connection to a guardian busy with output; only
  # report the guardian down after several consecutive failures.
  local out attempt
  for attempt in 1 2 3 4 5; do
    if out=$("$(guardian_bin)" probe --socket-path "$GUARDIAN_SOCK" --token-path "$STATE/receiver/token" 2>&1); then
      echo "ready $(echo "$out" | sed -nE 's/.*panes=([0-9]+).*/\1/p')"
      return 0
    fi
    [ "$attempt" = 5 ] || sleep 0.5
  done
  log "guardian probe failed: $(echo "$out" | tr '\n' ' ' | cut -c1-300)"
  echo down
}

wait_guardian_ready() {  # <timeout secs>; prints the first "ready <panes>" probe
  # Callers use this probe's pane count: a second probe right after it can
  # meet the guardian busy again and fail.
  local deadline=$(( $(date +%s) + $1 )) probe
  while [ "$(date +%s)" -lt "$deadline" ]; do
    probe=$(guardian_probe)
    case $probe in ready*) echo "$probe"; return 0 ;; esac
    sleep 1
  done
  return 1
}

# ------------------------------------------------------- service entry points ---
run_broker() {
  private_dir "$RUN"
  exec_socket_service "$BROKER_SOCK" "$(guardian_bin)" broker-serve --socket-path "$BROKER_SOCK" --token-path "$STATE/broker/token" \
    --spawn-catalog-path "$STATE/broker/spawn" --lease-catalog-path "$STATE/broker/lease"
}

run_guardian() {
  for _ in $(seq 30); do [ -S "$BROKER_SOCK" ] && socket_has_listener "$BROKER_SOCK" && break; sleep 1; done
  exec_socket_service "$GUARDIAN_SOCK" "$(guardian_bin)" serve --socket-path "$GUARDIAN_SOCK" --token-path "$STATE/receiver/token" \
    --broker-socket-path "$BROKER_SOCK" --broker-token-path "$STATE/broker/token"
}

snapshot_published() { ls "$REC/store/roots/"*.root >/dev/null 2>&1; }

mux_args() {  # common mux flags, one per line
  # shellcheck disable=SC1091
  . "$REC/ids.env" || return 1
  printf '%s\n' --daemonize=false --config-file "$MUX_TOML" \
    --guardian-socket-path "$GUARDIAN_SOCK" --guardian-token-path "$STATE/receiver/token" \
    --recovery-store "$REC/store" --recovery-enrollment "$REC/enroll" --recovery-kek "$REC/kek" \
    --recovery-namespace "$FTG_NAMESPACE" --recovery-policy "$FTG_POLICY" \
    --recovery-session "$FTG_SESSION" --recovery-root-id "$FTG_ROOT_ID" \
    --recovery-interval-seconds "$RECOVERY_INTERVAL"
}

run_mux() {
  local probe panes children recovery_args args=()
  # The broker check below needs the manager that runs the broker.
  load_manager
  probe=$(wait_guardian_ready 60) || die "guardian not ready at $GUARDIAN_SOCK"
  case "$probe" in ready\ [0-9]*) ;; *) die "guardian not ready at $GUARDIAN_SOCK" ;; esac
  panes=$(echo "$probe" | awk '{print $2}')
  # Process substitution hides a failing mux_args status. Without the required
  # identities that could execute the mux with no guardian/recovery flags.
  recovery_args=$(mux_args) || die "cannot load the mux recovery configuration"
  while IFS= read -r a; do args+=("$a"); done <<< "$recovery_args"
  if [ "$panes" -gt 0 ]; then
    # The guardian's children outlived their mux. Fresh startup would run
    # hooks again and duplicate those panes: bring back the mux instead.
    if snapshot_published; then
      log "restoring $panes guardian pane(s) with $(readlink "$BASE/mux-current")"
      args+=(--recovery-restore)
    else
      # The mux ended before its first recovery root committed, so no root
      # names them: the mux adopts them as they are (ft-upal7). A mux too old
      # to adopt (its binary has no such flag) gets the earlier refusal.
      grep -a -q -F recovery-adopt "$BASE/mux-current/frankenterm-mux-server" \
        || die "guardian holds $panes live pane(s), but no committed recovery snapshot exists and $(readlink "$BASE/mux-current") cannot adopt them; refusing a fresh mux start"
      log "adopting $panes guardian pane(s) that no recovery snapshot names with $(readlink "$BASE/mux-current")"
      args+=(--recovery-adopt)
    fi
  else
    # A guardian may not yet know about children that survived in its broker.
    # Neither that state nor a failed census establishes a safe fresh start.
    children=$(broker_children) \
      || die "cannot verify that the broker is empty; refusing a fresh mux start"
    [ -z "$children" ] \
      || die "guardian reports no panes, but the broker still owns pane processes [$children]; refusing a fresh mux start"
    if snapshot_published; then
      # The snapshot's panes died with the broker (a reboot or a broker
      # restart), so its lineage cannot continue in a new mux incarnation:
      # periodic recovery would refuse its predecessor for good. Set it aside
      # (never deleted) and let recovery start a new lineage.
      local retired
      retired="$REC/store.retired-$(date +%Y%m%dT%H%M%S)"
      mv "$REC/store" "$retired" || die "cannot set aside the recovery store with no live panes"
      log "set aside recovery store whose panes are gone: $retired"
      prepare_recovery_store
    fi
    log "fresh mux start (snapshot=$(snapshot_published && echo yes || echo no), guardian panes=${panes:-0})"
  fi
  # The mux reads none of this script's FTG_* settings, and its panes must not
  # inherit them: in a pane of an isolated instance they would point every
  # host-tool command run there (for any instance) at this one.
  local name
  for name in $(compgen -e); do
    case $name in FTG_*) unset "$name" ;; esac
  done
  exec "$BASE/mux-current/frankenterm-mux-server" "${args[@]}"
}

# ------------------------------------------------------------ service layer ---
unit() {  # logical name -> manager-specific identifier
  case "$MANAGER" in
    systemd) echo "frankenterm-$1$SUFFIX.service" ;;
    launchd) echo "com.frankenterm.$1$SUFFIX" ;;
    direct) echo "$1" ;;
  esac
}

# launchd tears gui/<uid> down with the GUI login session (a WindowServer
# crash, a logout) and kills every job in it, so the units live in
# user/<uid>, which outlives that session and still reaches the pasteboard,
# keychain and AppleScript (it lacks only launchd's ssh-agent socket). Their
# plists say LimitLoadToSessionType Background, the session type launchd loads
# into user/<uid> when it creates that domain (as it does Apple's contactsd),
# and the login loader (load-units) starts any unit that is not running when
# a GUI session begins, so they come back after a teardown either way.
launchd_domain() { echo "user/$(id -u)"; }

launchd_target() {  # <label> -> domain/label: where it is loaded, user/ if nowhere
  # A unit an older install bootstrapped into gui/ stays there while it runs:
  # moving a running broker or guardian would end its panes.
  local domain
  for domain in "user/$(id -u)" "gui/$(id -u)"; do
    if launchctl print "$domain/$1" >/dev/null 2>&1; then
      echo "$domain/$1"
      return
    fi
  done
  echo "$(launchd_domain)/$1"
}

service_env() {  # NAME=value pairs, each ending in NUL: what a service needs to resolve these paths
  # NUL, not newline, so a value keeps every character a path can hold.
  printf '%s\0' "FTG_INSTANCE=$INSTANCE" "FTG_BASE=$BASE" "FTG_STATE=$STATE" "FTG_RUN=$RUN" \
    "FTG_CONFIG_DIR=$CONFIG_DIR" "FTG_MUX_TOML=$MUX_TOML" "FTG_RECOVERY_INTERVAL=$RECOVERY_INTERVAL"
  # launchd and systemd do not pass the installer's environment. The mux's
  # durable scrollback store follows XDG_DATA_HOME, so without it an isolated
  # instance's mux would write into the default instance's store (its default
  # mux TOML then keeps that XDG_DATA_HOME out of its panes), and
  # FT_GRID_ENGINE picks the mux's grid engine (a GUI login's `launchctl
  # setenv` reaches only gui/<uid>, never the user/<uid> the units run in).
  # Panes inherit the mux's locale, and launchd's user/<uid> sets none, so
  # without these every shell would start in the C locale.
  local name
  for name in XDG_DATA_HOME FT_GRID_ENGINE LANG LC_ALL LC_CTYPE; do
    if [ -n "${!name:-}" ]; then printf '%s\0' "$name=${!name}"; fi
  done
}

unit_safe_value() {  # <value>: whether this manager's unit files carry it verbatim
  # systemd expands % specifiers, $VARs and C escapes, and splits ExecStart on
  # whitespace and quotes, so such a path would silently run the services
  # elsewhere; a plist is XML. The host script and logs live under $BASE and
  # $STATE.
  case "$MANAGER" in
    systemd) case $1 in *[%\$\"\'\\[:space:]]*) return 1 ;; esac ;;
    launchd) case $1 in *[\&\<]*) return 1 ;; esac ;;
  esac
}

check_install_settings() {  # refuse, before install changes anything, what it cannot honor
  case "$MANAGER" in
    systemd|launchd|direct) ;;
    *) die "unknown manager '$MANAGER' (systemd, launchd or direct)" ;;
  esac
  case $INSTANCE in
    *[![:alnum:]_.-]*) die "FTG_INSTANCE=$INSTANCE names units and paths; use letters, digits, '.', '_' and '-'" ;;
  esac
  local pair unsafe
  case "$MANAGER" in
    systemd) unsafe="%, \$, quotes, backslashes or whitespace" ;;
    *) unsafe="& or <" ;;
  esac
  while IFS= read -r -d '' pair; do
    unit_safe_value "${pair#*=}" \
      || die "$MANAGER units would mangle ${pair%%=*}=${pair#*=}; use a value without $unsafe"
  done < <(service_env)
}

write_services() {
  local host_script=$BASE/bin/mux-guardian-host.sh pair
  case "$MANAGER" in
    systemd)
      local d=$HOME/.config/systemd/user
      mkdir -p "$d"
      # Every resolved path and the recovery interval, not just the instance:
      # an install with FTG_STATE or FTG_RUN set must run its services there.
      local env=""
      while IFS= read -r -d '' pair; do env="$env${env:+
}Environment=\"$pair\""; done < <(service_env)
      # The open-file headroom the launchd plists give (NumberOfFiles). The
      # broker holds 6 descriptors for every pane it has run (ft-9ojeh), so
      # under the binaries' own 2048 it hits EMFILE after ~330 panes. systemd
      # lowers a limit above the user manager's hard limit to that limit.
      local nofile=LimitNOFILE=65536:524288
      cat > "$d/$(unit pty-broker).partial" <<EOF
[Unit]
Description=FrankenTerm PTY broker$SUFFIX (owns guardian-backed panes; restarting it ends them)
[Service]
Type=simple
UMask=0077
$env
ExecStart=$host_script run-broker
Restart=no
KillMode=control-group
$nofile
[Install]
WantedBy=default.target
EOF
      cat > "$d/$(unit pty-guardian).partial" <<EOF
[Unit]
Description=FrankenTerm PTY guardian$SUFFIX
Wants=$(unit pty-broker)
After=$(unit pty-broker)
[Service]
Type=simple
UMask=0077
$env
ExecStart=$host_script run-guardian
Restart=no
$nofile
[Install]
WantedBy=default.target
EOF
      cat > "$d/$(unit mux-server).partial" <<EOF
[Unit]
Description=FrankenTerm mux server$SUFFIX (guardian-backed)
Wants=$(unit pty-guardian)
After=$(unit pty-guardian)
StartLimitIntervalSec=300
StartLimitBurst=5
[Service]
Type=simple
$env
ExecStart=$host_script run-mux
Restart=on-failure
RestartSec=5
KillMode=mixed
TimeoutStopSec=30
$nofile
[Install]
WantedBy=default.target
EOF
      local n
      for n in pty-broker pty-guardian mux-server; do mv "$d/$(unit $n).partial" "$d/$(unit $n)"; done
      systemctl --user daemon-reload
      systemctl --user enable "$(unit pty-broker)" "$(unit pty-guardian)" "$(unit mux-server)" >/dev/null 2>&1
      ;;
    launchd)
      local d=$HOME/Library/LaunchAgents n label keep sub env=""
      mkdir -p "$d" "$STATE/logs"
      while IFS= read -r -d '' pair; do
        env="$env<key>${pair%%=*}</key><string>${pair#*=}</string>"
      done < <(service_env)
      for n in pty-broker pty-guardian mux-server; do
        label=$(unit $n)
        # Only the mux restarts on failure. A broker or guardian restart cannot
        # recover live PTYs, so launchd must never restart them on its own.
        case $n in
          pty-broker) sub=run-broker; keep="" ;;
          pty-guardian) sub=run-guardian; keep="" ;;
          mux-server) sub=run-mux; keep="<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>" ;;
        esac
        cat > "$d/$label.plist.partial" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$host_script</string><string>$sub</string></array>
  <key>EnvironmentVariables</key><dict>$env</dict>
  <key>LimitLoadToSessionType</key><string>Background</string>
  <key>RunAtLoad</key><true/>
  $keep
  <key>ProcessType</key><string>Interactive</string>
  <key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>65536</integer></dict>
  <key>StandardOutPath</key><string>$STATE/logs/$n.log</string>
  <key>StandardErrorPath</key><string>$STATE/logs/$n.log</string>
</dict></plist>
EOF
        mv "$d/$label.plist.partial" "$d/$label.plist"
      done
      # launchd loads Background plists only when it creates user/<uid>, at
      # the first login after boot, so after a GUI teardown took units an
      # older install left in gui/ nothing would start them before a reboot.
      # This agent runs at each GUI login, starts whatever is not running (as
      # each login used to, loading the gui/ plists afresh), and exits.
      label=$(unit login-loader)
      cat > "$d/$label.plist.partial" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$host_script</string><string>load-units</string></array>
  <key>EnvironmentVariables</key><dict>$env</dict>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$STATE/logs/login-loader.log</string>
  <key>StandardErrorPath</key><string>$STATE/logs/login-loader.log</string>
</dict></plist>
EOF
      mv "$d/$label.plist.partial" "$d/$label.plist"
      ;;
    direct) mkdir -p "$STATE/logs" ;;
  esac
}

svc_active() {  # <logical name>
  case "$MANAGER" in
    systemd) systemctl --user is-active --quiet "$(unit "$1")" ;;
    launchd) launchctl print "$(launchd_target "$(unit "$1")")" 2>/dev/null | grep -q 'state = running' ;;
    direct) [ -n "$(direct_pid "$1")" ] ;;
  esac
}

svc_pid() {  # <logical name> -> main pid or empty
  case "$MANAGER" in
    systemd) systemctl --user show -p MainPID --value "$(unit "$1")" 2>/dev/null | grep -v '^0$' || true ;;
    launchd) launchctl print "$(launchd_target "$(unit "$1")")" 2>/dev/null | awk '/^\tpid = /{print $3}' || true ;;
    direct) direct_pid "$1" ;;
  esac
}

svc_start() {  # <logical name>
  case "$MANAGER" in
    systemd) systemctl --user start "$(unit "$1")" ;;
    launchd)
      local plist
      plist=$HOME/Library/LaunchAgents/$(unit "$1").plist
      # launchd reports a missing plist as "5: Input/output error".
      [ -f "$plist" ] || { log "$plist is missing; install writes it"; return 1; }
      # Only called when the unit is not running. Unload whatever launchd
      # still holds for it (stopped in user/, or left in gui/ by an older
      # install) so that what starts is the plist install wrote last, in
      # user/<uid>: a kickstart would rerun the definition loaded back then.
      svc_stop "$1"
      # Bootstrap's own error says why a unit cannot load (a malformed plist,
      # say); a unit another loader started meanwhile counts as started.
      launchctl bootstrap "$(launchd_domain)" "$plist" || svc_active "$1"
      ;;
    direct)
      local sub pair envs=()
      case $1 in pty-broker) sub=run-broker ;; pty-guardian) sub=run-guardian ;; mux-server) sub=run-mux ;; esac
      while IFS= read -r -d '' pair; do envs+=("$pair"); done < <(service_env)
      env "${envs[@]}" nohup "$BASE/bin/mux-guardian-host.sh" "$sub" \
        >> "$STATE/logs/$1.log" 2>&1 < /dev/null 9>&- &
      echo $! > "$STATE/run.$1.pid"
      ;;
  esac
}

direct_pid() {  # <logical name> -> the pid file's pid, if it still runs that service
  # A pid file outlives a reboot and pids are reused: trust it only while the
  # process is this instance's service (its host script, or the binary that
  # script execs, both under $BASE), so nothing here signals a stranger.
  local pid role cmd
  [ -f "$STATE/run.$1.pid" ] || return 0
  pid=$(cat "$STATE/run.$1.pid")
  case $1 in
    pty-broker) role='run-broker|broker-serve' ;;
    pty-guardian) role='run-guardian|pty-guardian serve' ;;
    mux-server) role='run-mux|frankenterm-mux-server' ;;
  esac
  cmd=$(ps -ww -o command= -p "$pid" 2>/dev/null) || return 0
  case $cmd in *"$BASE/"*) ;; *) return 0 ;; esac
  echo "$cmd" | grep -Eq -- "$role" && echo "$pid"
  return 0
}

wait_exit() {  # <logical name> <pid>: a grace period, then SIGKILL
  # Like systemd's stop. A replacement must never start beside a predecessor
  # that still holds the guardian's recovery custody (a mux mid-capture can
  # take half a minute to exit).
  for _ in $(seq 120); do kill -0 "$2" 2>/dev/null || return 0; sleep 0.5; done
  log "$1 (pid $2) ignored SIGTERM for 60s; sending SIGKILL"
  kill -KILL "$2" 2>/dev/null || true
  for _ in $(seq 20); do kill -0 "$2" 2>/dev/null || return 0; sleep 0.5; done
  die "$1 (pid $2) survived SIGKILL"
}

svc_stop() {  # <logical name>; returns once the unit's process has exited
  local pid
  case "$MANAGER" in
    systemd) systemctl --user stop "$(unit "$1")" ;;
    launchd)
      # bootout returns at once. launchd then signals the process, and keeps
      # the label loaded (refusing to bootstrap it: "5: Input/output error")
      # until the process exits.
      pid=$(svc_pid "$1")
      launchctl bootout "$(launchd_target "$(unit "$1")")" 2>/dev/null || true
      if [ -n "$pid" ]; then wait_exit "$1" "$pid"; fi
      ;;
    direct)
      pid=$(svc_pid "$1")
      [ -n "$pid" ] || return 0
      kill -TERM "$pid" 2>/dev/null || return 0
      wait_exit "$1" "$pid"
      ;;
  esac
}

svc_restart_mux() {  # returns non-zero, never exits, when the manager refuses
  case "$MANAGER" in
    systemd)
      # Manual restarts count against StartLimitBurst: a few swaps within
      # five minutes made systemd refuse the next one mid-upgrade.
      systemctl --user reset-failed "$(unit mux-server)" 2>/dev/null || true
      systemctl --user restart "$(unit mux-server)"
      ;;
    launchd)
      # Not kickstart -k, which reruns the definition launchd loaded at
      # bootstrap and ignores a plist install has rewritten since. Stopping
      # and starting loads the current plist (and moves a mux an older
      # install left in gui/ to user/); the guardian keeps the panes.
      if [ -f "$HOME/Library/LaunchAgents/$(unit mux-server).plist" ]; then
        svc_stop mux-server && svc_start mux-server
      else
        log "no mux plist to reload; restarting the loaded definition"
        launchctl kickstart -k "$(launchd_target "$(unit mux-server)")"
      fi
      ;;
    direct) svc_stop mux-server && svc_start mux-server ;;
  esac
}

# ------------------------------------------------------------- host script ---
# run-mux builds the mux's flags, so a mux family runs under the host script
# that installed it: each family keeps its own copy, and swapping the mux to
# a family installs that family's script, so a rollback never hands an old
# mux a newer script's flags.
family_script() { echo "$BASE/bin/host-$(basename "$1").sh"; }  # <family dir>
record_family_script() {  # <family dir> <script>: <script> goes with that family
  local f
  f=$(family_script "$1")
  mkdir -p "$BASE/bin"
  cp "$2" "$f.new.$$" && chmod 0755 "$f.new.$$" && mv -f "$f.new.$$" "$f" \
    || die "cannot record the host script of $(basename "$1")"
}
use_family_script() {  # <family dir>: install its recorded host script
  local f bin=$BASE/bin/mux-guardian-host.sh
  f=$(family_script "$1")
  [ -e "$f" ] || return 0
  [ -e "$bin" ] && cmp -s "$f" "$bin" && return 0
  cp -p "$f" "$bin.new.$$" && mv -f "$bin.new.$$" "$bin" || die "cannot install the host script"
}

# ------------------------------------------------------------------ checks ---
mux_socket() {
  if [ -n "$INSTANCE" ]; then echo "$RUN/mux.sock"; return; fi
  case "$OS" in
    Linux) echo "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/frankenterm/sock" ;;
    *) echo "$HOME/.local/share/frankenterm/sock" ;;
  esac
}

broker_children() {  # sorted pids of pane processes
  local b current children status
  b=$(svc_pid pty-broker) || return 1
  case "$b" in ''|*[!0-9]*|0) log "cannot identify the running PTY broker"; return 1 ;; esac
  kill -0 "$b" 2>/dev/null || { log "PTY broker pid $b is not running"; return 1; }
  if children=$(pgrep -P "$b"); then
    :
  else
    status=$?
    [ "$status" = 1 ] || { log "PTY broker child census failed (exit $status)"; return 1; }
    children=""
  fi
  # pgrep also returns 1 for a vanished parent. A restarted or uninspectable
  # broker must not authorize retiring its recovery store or verifying a swap.
  current=$(svc_pid pty-broker) || return 1
  if [ "$current" != "$b" ] || ! kill -0 "$b" 2>/dev/null; then
    log "PTY broker changed or exited during its child census"
    return 1
  fi
  if [ -n "$children" ]; then
    printf '%s\n' "$children" | sort -n | tr '\n' ' ' || return 1
  fi
  return 0
}

mux_pane_ids() {  # sorted pane ids reported by the running mux
  # Empty is a successful, explicitly empty inventory, never an RPC failure
  # or error envelope. Do not let malformed identities authorize a swap or
  # make a restoration look verified. Python preserves exact u64 identities.
  python3 - "$STATE" "$(mux_socket)" "$BASE/mux-current/ft" "${FTG_INVENTORY_TIMEOUT:-10}" <<'PY'
import json
import os
import re
import selectors
import signal
import stat
import subprocess
import sys
import tempfile
import time

state, socket_path, executable, timeout_text = sys.argv[1:]
def fail(code, reason, status):
    print(f"ERROR: {code}: {reason}", file=sys.stderr)
    sys.exit(status)
if re.fullmatch(r"[0-9]{1,2}", timeout_text) is None or not 1 <= int(timeout_text) <= 60:
    fail("mux_inventory_invalid", "FTG_INVENTORY_TIMEOUT must be whole seconds from 1 to 60", 65)

process = None
reader = None
config_file = None
finished = False
def interrupted(signum, _frame):
    # Default TERM/HUP handlers bypass finally and would leave the detached
    # probe group alive after its management command has been cancelled.
    raise SystemExit(128 + signum)
for signum in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
    signal.signal(signum, interrupted)
try:
    if not stat.S_ISSOCK(os.stat(socket_path).st_mode):
        fail("mux_inventory_unavailable", "the managed mux endpoint is not a socket", 69)
    # robot state normally honors a workspace's explicit socket ahead of the
    # environment, can aggregate shards, and can include distributed DB rows.
    # Recovery needs just the local panes of this family's managed endpoint.
    config_file = tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=state,
                                              prefix=".mux-inventory-", suffix=".toml")
    config_file.write("[vendored]\nmux_socket_path = " +
                      json.dumps(socket_path, ensure_ascii=False).replace("\x7f", "\\u007f") + "\n")
    config_file.flush()
    probe_env = dict(os.environ, FT_WORKSPACE=state, WEZTERM_UNIX_SOCKET=socket_path,
                     FRANKENTERM_UNIX_SOCKET=socket_path, FT_WEZTERM_CLI=os.devnull)
    process = subprocess.Popen([executable, "-c", config_file.name, "robot", "--format", "json", "state"],
        cwd=state, env=probe_env, stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, start_new_session=True)
    reader = selectors.DefaultSelector()
    reader.register(process.stdout, selectors.EVENT_READ)
    deadline = time.monotonic() + int(timeout_text)
    reply = bytearray()
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not reader.select(remaining):
            fail("mux_inventory_unavailable", "ft robot state exceeded its deadline", 69)
        chunk = os.read(process.stdout.fileno(), 65536)
        if not chunk:
            break
        if len(reply) + len(chunk) > 16 * 1024 * 1024:
            fail("mux_inventory_invalid", "ft robot state exceeded the response size limit", 65)
        reply.extend(chunk)
    result = process.wait(timeout=max(0, deadline - time.monotonic()))
    finished = True
    if result != 0:
        fail("mux_inventory_unavailable", "ft robot state did not complete successfully", 69)
except subprocess.TimeoutExpired:
    fail("mux_inventory_unavailable", "ft robot state exceeded its deadline", 69)
except OSError:
    fail("mux_inventory_unavailable", "ft robot state could not be read", 69)
finally:
    if reader is not None:
        reader.close()
    if process is not None:
        if not finished:
            # Kill only the probe group created above, including a child that
            # inherited its stdout after the CLI exited. Do not wait forever
            # on pipe EOF or let a stalled read retain management ownership.
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
        process.stdout.close()
    if config_file is not None:
        config_file.close()

def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate property")
        result[key] = value
    return result
def invalid_constant(value):
    raise ValueError("non-JSON constant")
try:
    response = json.loads(reply.decode("utf-8"), object_pairs_hook=unique_object, parse_constant=invalid_constant)
    if not isinstance(response, dict) or response.get("ok") is not True:
        raise ValueError("unsuccessful envelope")
    panes = response.get("data")
    if not isinstance(panes, list):
        raise ValueError("missing pane list")
    identities = set()
    for pane in panes:
        if not isinstance(pane, dict):
            raise ValueError("invalid pane")
        identity = pane.get("pane_id")
        if type(identity) is not int or not 0 <= identity <= 18446744073709551615:
            raise ValueError("invalid pane identity")
        if identity in identities:
            raise ValueError("duplicate pane identity")
        identities.add(identity)
    print(" ".join(str(identity) for identity in sorted(identities)))
except (ValueError, TypeError, RecursionError):
    print("ERROR: mux_inventory_invalid: expected a successful pane list with unique u64 identities", file=sys.stderr)
    sys.exit(65)
PY
}

mux_service_is_stopped() {  # positive manager evidence; query failure is not stopped
  local description state pid line key value domain label result
  case "$MANAGER" in
    systemd)
      description=$(systemctl --user show -p ActiveState -p MainPID "$(unit mux-server)" 2>/dev/null) \
        || return 1
      state=""; pid=""
      while IFS='=' read -r key value; do
        case "$key" in
          ActiveState) [ -z "$state" ] || return 1; state=$value ;;
          MainPID) [ -z "$pid" ] || return 1; pid=$value ;;
          *) return 1 ;;
        esac
      done <<< "$description"
      case "$state" in inactive|failed) [ "$pid" = 0 ] ;; *) return 1 ;; esac
      ;;
    launchd)
      # Older installs can still live in gui/<uid>; neither domain may have
      # a running mux. Refuse unfamiliar/debug-output shapes and transport
      # errors rather than treating a failed launchctl invocation as absence.
      label=$(unit mux-server)
      for domain in "user/$(id -u)" "gui/$(id -u)"; do
        if description=$(launchctl print "$domain/$label" 2>&1); then
          state=$(printf '%s\n' "$description" | sed -nE 's/^[[:space:]]*state = (.*)$/\1/p')
          pid=$(printf '%s\n' "$description" | sed -nE 's/^[[:space:]]*pid = (.*)$/\1/p')
          case "$state" in "not running"|waiting) ;; *) return 1 ;; esac
          [ -z "$pid" ] || [ "$pid" = 0 ] || return 1
        else
          result=$?
          [ "$result" = 113 ] || return 1
          case "$description" in
            *"Could not find service \"$label\" in domain"*) ;;
            *) return 1 ;;
          esac
        fi
      done
      ;;
    direct)
      # A stale PID file is normal after exit/reboot. A missing/invalid file,
      # failed process census or still-live PID cannot establish a stopped
      # service. Do not mistake permission/probe errors for an empty host.
      pid=$(cat "$STATE/run.mux-server.pid" 2>/dev/null) || return 1
      [[ "$pid" =~ ^[1-9][0-9]{0,9}$ ]] && [ "$pid" -le 2147483647 ] || return 1
      description=$(ps -e -o pid= 2>/dev/null) || return 1
      [ -n "$description" ] || return 1
      while IFS= read -r line; do
        value=${line//[[:space:]]/}
        case "$value" in ''|*[!0-9]*) return 1 ;; esac
        [ "$value" != "$pid" ] || return 1
      done <<< "$description"
      ;;
    *) return 1 ;;
  esac
}

newest_publication() {  # mtime (epoch) of the newest committed recovery root, or 0
  # A root slot is rewritten only when a publication commits. Its objects
  # land first and stay behind when a capture fails or is cancelled, so
  # judging freshness by them swapped muxes with no snapshot to restore:
  # run-mux then started the new mux fresh beside the guardian's live panes,
  # and its startup spawned a duplicate set (12, 24, 36 guardian panes).
  local f newest=0 t
  for f in "$REC/store/roots/"*.root; do
    [ -e "$f" ] || continue
    if [ "$OS" = Darwin ]; then t=$(stat -f %m "$f"); else t=$(stat -c %Y "$f"); fi
    [ "$t" -gt "$newest" ] && newest=$t
  done
  echo "$newest"
}

wait_fresh_publication() {  # <timeout seconds>
  # A commit just after this request can belong to a capture already in
  # progress. PeriodicRecovery starts one capture at a time and the store
  # atomically replaces the inactive root slot. Once *both* slots turn over,
  # the later capture started after the request, even if a poll missed one.
  python3 - "$REC/store/roots" "$1" <<'PY'
import contextlib
import os
import stat
import sys
import time

roots, timeout = sys.argv[1:]
deadline = time.monotonic() + int(timeout)
slots = ("slot_a.root", "slot_b.root")

def identity(metadata):
    if not stat.S_ISREG(metadata.st_mode):
        raise ValueError("recovery root slot is not a regular file")
    return metadata.st_dev, metadata.st_ino

try:
    with contextlib.ExitStack() as held:
        waiting_for_directory = False
        while True:
            try:
                directory = os.open(roots, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
                break
            except FileNotFoundError:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    sys.exit(1)
                if not waiting_for_directory:
                    print("waiting for recovery roots directory", file=sys.stderr, flush=True)
                    waiting_for_directory = True
                time.sleep(min(1, remaining))
        held.callback(os.close, directory)
        baseline = {}
        for slot in slots:
            try:
                fd = os.open(slot, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW, dir_fd=directory)
            except FileNotFoundError:
                baseline[slot] = None
            else:
                # Pin the old inode through the wait so an allocator cannot
                # reuse its number for a later publication in the same slot.
                held.callback(os.close, fd)
                baseline[slot] = identity(os.fstat(fd))

        print("waiting for two successive recovery root publications", file=sys.stderr, flush=True)
        while time.monotonic() < deadline:
            current = {}
            for slot in slots:
                try:
                    current[slot] = identity(os.stat(slot, dir_fd=directory, follow_symlinks=False))
                except FileNotFoundError:
                    current[slot] = None
            if all(current[s] is not None and current[s] != baseline[s] for s in slots):
                if not os.path.samestat(os.fstat(directory), os.stat(roots, follow_symlinks=False)):
                    raise ValueError("recovery roots directory changed during the wait")
                sys.exit(0)
            time.sleep(min(1, max(0, deadline - time.monotonic())))
except (OSError, ValueError) as error:
    print(f"cannot establish recovery publication freshness: {error}", file=sys.stderr)
sys.exit(1)
PY
}

verify_mux() {  # <expected family dir> <expected panes> <expected pane ids> <expected children> <timeout>
  local fam=$1 want_panes=$2 want_ids=$3 want_children=$4 deadline=$(( $(date +%s) + $5 ))
  local pid exe ids children panes
  while [ "$(date +%s)" -lt "$deadline" ]; do
    sleep 2
    svc_active mux-server || continue
    pid=$(svc_pid mux-server); [ -n "$pid" ] || continue
    if [ "$OS" = Linux ]; then exe=$(readlink "/proc/$pid/exe" 2>/dev/null || true)
    else exe=$(lsof -a -p "$pid" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | head -1 || true); fi
    case "$exe" in "$fam"/*|"$(cd "$fam" && pwd -P)"/*) ;; *) continue ;; esac
    panes=$(guardian_probe | awk '{print $2}')
    ids=$(mux_pane_ids) || continue
    children=$(broker_children) || continue
    # "*": no mux reported ids before, so any ids, one for each pane.
    local ids_match=0
    if [ "$want_ids" = "*" ]; then
      [ "$(echo $ids | wc -w | tr -d ' ')" = "$want_panes" ] && ids_match=1
    elif [ "$ids" = "$want_ids" ]; then
      ids_match=1
    fi
    if [ "$panes" = "$want_panes" ] && [ "$ids_match" = 1 ] && [ "$children" = "$want_children" ]; then
      log "verified: mux pid $pid from $fam, $panes guardian pane(s), pane ids [$ids], same pane processes"
      return 0
    fi
  done
  log "verification failed: mux exe=${exe:-?} panes=${panes:-?}/$want_panes ids=[${ids:-?}]/[$want_ids] children=[${children:-?}]/[$want_children]"
  return 1
}

# -------------------------------------------------------------- operations ---
cmd_install() {
  local family="" accept_loss=0
  while [ $# -gt 0 ]; do
    case $1 in
      --family) family=$2; shift 2 ;;
      --accept-pane-loss) accept_loss=1; shift ;;
      --manager) MANAGER=$2; shift 2 ;;
      *) die "install: unknown option $1" ;;
    esac
  done
  [ -n "$family" ] || die "install: --family DIR required"
  MANAGER=${MANAGER:-$(default_manager)}
  check_install_settings
  acquire_operation_lock install
  mkdir -p "$BASE/bin" "$STATE"
  chmod 0700 "$STATE"
  echo "$MANAGER" > "$STATE/manager"
  echo "$RECOVERY_INTERVAL" > "$STATE/recovery-interval"

  local dest
  dest=$(publish_family "$family")
  record_family_script "$dest" "$SELF"
  # The broker and guardian stay on the family pinned at first install, and
  # the mux changes only through upgrade; say so rather than ignore --family.
  if [ -L "$BASE/guardian-family" ]; then
    [ "$(link_target "$BASE/guardian-family")" = "$dest" ] \
      || log "keeping the pinned guardian family $(basename "$(link_target "$BASE/guardian-family")")"
  else
    set_link "$BASE/guardian-family" "$dest"
  fi
  if [ -L "$BASE/mux-current" ]; then
    [ "$(link_target "$BASE/mux-current")" = "$dest" ] \
      || log "keeping mux $(basename "$(link_target "$BASE/mux-current")"); use upgrade to change it"
  else
    set_link "$BASE/mux-current" "$dest"
  fi
  use_family_script "$(link_target "$BASE/mux-current")"
  [ -e "$BASE/bin/mux-guardian-host.sh" ] || use_family_script "$dest"
  provision_state
  write_default_mux_toml

  # An existing, unguarded mux (the pre-guardian unit, under the label this
  # install's mux takes) owns its panes directly: replacing it ends them. That
  # is the one-time cost of moving to the guardian. Every mux unit this script
  # writes runs run-mux, so a loaded one without it is that unit.
  local legacy_active=0 legacy_def=""
  case "$MANAGER" in
    systemd)
      legacy_def=$HOME/.config/systemd/user/$(unit mux-server)
      if systemctl --user is-active --quiet "$(unit mux-server)" && \
         ! systemctl --user cat "$(unit mux-server)" 2>/dev/null | grep -q 'run-mux'; then
        legacy_active=1
      fi ;;
    launchd)
      legacy_def=$HOME/Library/LaunchAgents/$(unit mux-server).plist
      if launchctl print "$(launchd_target "$(unit mux-server)")" >/dev/null 2>&1 && \
         ! grep -q run-mux "$legacy_def" 2>/dev/null; then
        legacy_active=1
      fi ;;
  esac
  if [ "$legacy_active" = 1 ] && [ "$accept_loss" != 1 ]; then
    die "an unguarded mux is running; converting it ends its panes. Re-run with --accept-pane-loss (a session dump is taken first)"
  fi
  if [ "$legacy_active" = 1 ]; then
    # The install writes its own unit at that path. Keep the old one (its
    # environment, limits and logs are the operator's), before anything stops.
    if [ -e "$legacy_def" ]; then
      local kept
      kept=$STATE/$(basename "$legacy_def").pre-guardian.$(date +%s)
      cp -p "$legacy_def" "$kept" || die "cannot keep a copy of $legacy_def; nothing was changed"
      log "kept the unguarded mux unit as $kept"
    fi
    local dump
    dump=$STATE/pre-guardian-dump-$(date +%Y%m%dT%H%M%S).json
    if (cd "$STATE" && "$dest/ft" session dump --allow-partial --output "$dump" >/dev/null 2>&1); then
      log "saved pre-conversion session dump: $dump"
    else
      log "session dump of the legacy mux failed; continuing (panes end either way)"
    fi
    # Wait for its process to exit: launchd refuses to load the label again
    # before that, and the new mux must not start beside it.
    svc_stop mux-server || true
  fi

  write_services
  svc_active pty-broker || svc_start pty-broker
  for _ in $(seq 30); do [ -S "$BROKER_SOCK" ] && break; sleep 1; done
  svc_active pty-guardian || svc_start pty-guardian
  local probe panes
  probe=$(wait_guardian_ready 60) || die "guardian did not become ready; see logs"
  panes=$(echo "$probe" | awk '{print $2}')
  case $panes in ''|*[!0-9]*) panes=0 ;; esac
  if svc_active mux-server; then
    log "mux already running"
  else
    svc_start mux-server
  fi
  # A mux restoring panes with long history takes seconds for each.
  local deadline=$(( $(date +%s) + 60 + 5 * panes )) ids=""
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if ids=$(mux_pane_ids) && [ -n "$ids" ]; then break; fi
    sleep 2
  done
  [ -n "$ids" ] || die "mux did not come up with a pane; see $STATE/logs or the service journal"
  log "install complete: mux $(readlink "$BASE/mux-current"), guardian $(readlink "$BASE/guardian-family"), panes [$ids]"
}

load_manager() {
  MANAGER=${MANAGER:-$(cat "$STATE/manager" 2>/dev/null || default_manager)}
  # The services run with the interval recorded at install; judge snapshot
  # freshness by that one, not by whatever this shell happens to set.
  if [ -z "${FTG_RECOVERY_INTERVAL:-}" ] && [ -s "$STATE/recovery-interval" ]; then
    RECOVERY_INTERVAL=$(cat "$STATE/recovery-interval")
  fi
}

# Replace the running mux with family <to> losslessly and verify it; when
# that fails, put back <from>, its links and its host script, and verify
# that.
recover_mux() {  # <from dir> <to dir> <timeout>: start <to> to serve the panes no mux serves
  local from=$1 to=$2 timeout=$3 previous probe panes ids children
  previous=$(link_target "$BASE/mux-previous")
  probe=$(wait_guardian_ready 60) || die "guardian is not ready; refusing"
  case "$probe" in ready\ [0-9]*) ;; *) die "guardian is not ready; refusing" ;; esac
  panes=$(echo "$probe" | awk '{print $2}')
  [ "${panes:-0}" -gt 0 ] || die "guardian holds no panes; nothing to recover (use install for a fresh start)"
  if ids=$(mux_pane_ids); then
    [ -z "$ids" ] || die "the mux serves panes [$ids]; --recover is for a mux that serves none (use upgrade)"
  elif mux_service_is_stopped; then
    log "mux service is confirmed stopped; recovering its guardian panes without an inventory RPC"
  else
    die "mux_inventory_unavailable: cannot verify an empty or stopped mux; refusing recovery (inspect the service and retry)"
  fi
  children=$(broker_children) || die "cannot verify the running broker's pane processes; refusing to recover"
  log "recover: no mux serves the guardian's $panes pane(s), pane processes [$children]"
  [ -e "$(family_script "$from")" ] \
    || record_family_script "$from" "$BASE/bin/mux-guardian-host.sh"
  use_family_script "$to"
  set_link "$BASE/mux-previous" "$from"
  set_link "$BASE/mux-current" "$to"
  log "starting mux $(basename "$to") to restore them"
  if svc_restart_mux && verify_mux "$to" "$panes" "*" "$children" "$(( timeout + 5 * panes ))"; then
    log "recover complete: mux $(basename "$to") serves the guardian's panes"
    return 0
  fi
  use_family_script "$from"
  set_link "$BASE/mux-current" "$from"
  if [ -n "$previous" ]; then set_link "$BASE/mux-previous" "$previous"; fi
  die "recover: mux $(basename "$to") did not restore the panes, which the guardian still holds; mux-current is $(basename "$from") again (see the mux log)"
}

# Populate the calling swap's mux_pid, panes, ids and children. The manager
# may restart the service independently of the host-operation lock.
read_swap_census() {
  local verb=$1 probe
  mux_pid=$(svc_pid mux-server)
  [[ "$mux_pid" =~ ^[1-9][0-9]*$ ]] || die "cannot identify the running mux; refusing to $verb"
  probe=$(wait_guardian_ready 60) || die "guardian is not ready; refusing"
  case "$probe" in ready\ [0-9]*) ;; *) die "guardian is not ready; refusing" ;; esac
  panes=${probe#ready }
  [[ "$panes" =~ ^[0-9]+$ ]] || die "invalid guardian pane count; refusing to $verb"
  ids=$(mux_pane_ids) || die "mux_inventory_unavailable: cannot verify the running mux pane ids; refusing to $verb"
  children=$(broker_children) || die "cannot verify the running broker's pane processes; refusing to $verb"
  [ "$mux_pid" = "$(svc_pid mux-server)" ] || die "mux changed during pane inventory; refusing to $verb"
  [ "$panes" -gt 0 ] || die "guardian holds no panes; nothing to preserve (use install for a fresh start)"
  [ -n "$ids" ] || die "cannot read the running mux's pane ids"
}

swap_mux() {  # <from dir> <to dir> <timeout> <verb>
  local from=$1 to=$2 timeout=$3 verb=$4 previous
  previous=$(link_target "$BASE/mux-previous")
  svc_active mux-server \
    || die "mux is not running; refusing to $verb a stopped mux (if the guardian still holds panes, upgrade --recover starts a family's mux to restore them)"
  local mux_pid panes ids children
  read_swap_census "$verb"
  log "before: $panes guardian pane(s), pane ids [$ids], pane processes [$children]"

  # The restored layout is the last published snapshot: wait for one taken
  # after this point so panes created moments ago are included.
  # A busy guardian can fail a few rounds in a row, so allow several. A mux
  # capture, and a restore, take seconds a pane when its panes hold long
  # history (ft-4wrv7), and a capture under way when this starts does not
  # count, so the waits grow with the panes.
  local fresh_within verify_within before deadline remaining
  # Six scheduled intervals leave room for retries. Sixty seconds covers
  # the base capture budgets for both slots, plus fleet-size allowance.
  fresh_within=$(( RECOVERY_INTERVAL * 6 + 60 + 4 * panes ))
  deadline=$(( $(python3 -c 'import time; print(int(time.monotonic()))') + fresh_within ))
  remaining=$fresh_within
  while [ "$remaining" -gt 0 ]; do
    before="$mux_pid|$panes|$ids|$children"
    wait_fresh_publication "$remaining" \
      || die "no fresh recovery snapshot within ${fresh_within}s; refusing (see the mux log)"
    read_swap_census "$verb"
    if [ "$before" = "$mux_pid|$panes|$ids|$children" ]; then break; fi
    # A pane opened, exited, or changed identity during the wait. The just
    # committed image might predate that change. Require a new capture and
    # verify the successor against this census, within the original budget.
    log "mux or pane inventory changed while checkpointing; waiting for a new capture"
    remaining=$(( deadline - $(python3 -c 'import time; print(int(time.monotonic()))') ))
  done
  [ "$remaining" -gt 0 ] || die "pane inventory did not settle before the checkpoint deadline; refusing to $verb"
  verify_within=$(( timeout + 5 * panes ))
  log "fresh recovery snapshot published"

  # A family installed before scripts were recorded keeps the one it runs.
  [ -e "$(family_script "$from")" ] \
    || record_family_script "$from" "$BASE/bin/mux-guardian-host.sh"
  use_family_script "$to"
  set_link "$BASE/mux-previous" "$from"
  set_link "$BASE/mux-current" "$to"
  log "switching mux $(basename "$from") -> $(basename "$to")"
  if svc_restart_mux && verify_mux "$to" "$panes" "$ids" "$children" "$verify_within"; then
    log "$verb complete: $(basename "$from") -> $(basename "$to")"
    return 0
  fi
  log "$verb verification failed; putting back $(basename "$from")"
  use_family_script "$from"
  set_link "$BASE/mux-current" "$from"
  if [ -n "$previous" ]; then set_link "$BASE/mux-previous" "$previous"; fi
  if svc_restart_mux && verify_mux "$from" "$panes" "$ids" "$children" "$verify_within"; then
    die "$verb rolled back to $(basename "$from"); panes preserved"
  fi
  die "$verb AND rollback verification failed; the guardian still holds the panes. Inspect status and logs, then start a family that can restore them with: upgrade --family DIR --recover"
}

cmd_upgrade() {
  local family="" timeout=90 force=0 recover=0
  while [ $# -gt 0 ]; do
    case $1 in
      --family) family=$2; shift 2 ;;
      --timeout) timeout=$2; shift 2 ;;
      --force) force=1; shift ;;  # restart losslessly even onto the same family
      --recover) recover=1; shift ;;  # no mux serves the guardian's panes
      *) die "upgrade: unknown option $1" ;;
    esac
  done
  [ -n "$family" ] || die "upgrade: --family DIR required"
  case $timeout in ''|*[!0-9]*) die "upgrade: --timeout takes whole seconds, not '$timeout'" ;; esac
  acquire_operation_lock upgrade
  load_manager
  [ -L "$BASE/mux-current" ] || die "not installed (no $BASE/mux-current); run install first"

  local dest current
  dest=$(publish_family "$family")
  current=$(readlink "$BASE/mux-current")
  if [ "$current" = "$dest" ] && [ "$force" != 1 ] && [ "$recover" != 1 ]; then
    log "mux already runs $(basename "$dest")"
    return 0
  fi
  # This script's run-mux goes with the family it installs.
  record_family_script "$dest" "$SELF"
  if [ "$recover" = 1 ]; then
    recover_mux "$current" "$dest" "$timeout"
  else
    swap_mux "$current" "$dest" "$timeout" upgrade
  fi
}

cmd_rollback() {
  acquire_operation_lock rollback
  load_manager
  local prev cur
  prev=$(link_target "$BASE/mux-previous")
  [ -n "$prev" ] || die "no previous mux family recorded"
  cur=$(readlink "$BASE/mux-current")
  swap_mux "$cur" "$prev" 90 rollback
}

cmd_status() {
  load_manager
  echo "instance:        ${INSTANCE:-default} ($MANAGER)"
  echo "guardian family: $(basename "$(link_target "$BASE/guardian-family")")"
  echo "mux current:     $(basename "$(link_target "$BASE/mux-current")")"
  echo "mux previous:    $(basename "$(link_target "$BASE/mux-previous")")"
  local n
  for n in pty-broker pty-guardian mux-server; do
    echo "$n: $(svc_active $n && echo "active pid $(svc_pid $n)" || echo inactive)"
  done
  echo "guardian probe:  $(guardian_probe)"
  local ids children p age stale_after
  if ids=$(mux_pane_ids); then
    echo "pane ids:        [$ids]"
  else
    ids=""
    echo "pane ids:        unavailable (mux inventory could not be verified)"
  fi
  if children=$(broker_children); then
    echo "pane processes:  [$children]"
  else
    echo "pane processes:  unavailable (broker custody could not be verified)"
  fi
  p=$(newest_publication)
  if [ "$p" -gt 0 ]; then
    age=$(( $(date +%s) - p ))
    # The mux starts a capture an interval after the last one ends, whether or
    # not its panes changed, so an old snapshot means its captures are failing
    # or it has given up on them, which it reports only in its log. Allow what
    # an upgrade's wait for a fresh snapshot allows.
    stale_after=$(( RECOVERY_INTERVAL * 6 + 60 + 4 * $(echo "$ids" | wc -w) ))
    if [ "$age" -gt "$stale_after" ]; then
      echo "last snapshot:   ${age}s ago, STALE (expected within ${stale_after}s; see the mux log under $STATE/logs or the service journal)"
    else
      echo "last snapshot:   ${age}s ago"
    fi
  else
    echo "last snapshot:   none"
  fi
}

cmd_stop_all() {
  [ "${1:-}" = --i-accept-pane-loss ] || die "stop-all ends every pane; pass --i-accept-pane-loss"
  acquire_operation_lock stop-all
  load_manager
  svc_stop mux-server || true
  svc_stop pty-guardian || true
  svc_stop pty-broker || true
  log "stopped mux, guardian and broker"
}

cmd_load_units() {  # launchd's login loader: start whatever is not running
  acquire_operation_lock load-units
  load_manager
  [ "$MANAGER" = launchd ] || return 0
  local n
  # A unit that fails to start must not keep the later ones from trying: the
  # guardian and mux wait for their predecessor and launchd retries the mux.
  for n in pty-broker pty-guardian mux-server; do
    svc_active "$n" || svc_start "$n" \
      || log "could not start $n (launchctl's error is above; the unit logs to $STATE/logs/$n.log)"
  done
  # A unit still in gui/ (installed by an older version and running since)
  # dies with this GUI session; stop-all and install move it.
  for n in pty-broker pty-guardian mux-server; do
    case $(launchd_target "$(unit "$n")") in
      gui/*) log "$n still runs in the GUI session; it ends at GUI teardown until stop-all + install" ;;
    esac
  done
}

case "${1:-}" in
  install) shift; cmd_install "$@" ;;
  upgrade) shift; cmd_upgrade "$@" ;;
  rollback) shift; cmd_rollback ;;
  status) shift; cmd_status ;;
  stop-all) shift; cmd_stop_all "$@" ;;
  load-units) cmd_load_units ;;
  run-broker) run_broker ;;
  run-guardian) run_guardian ;;
  run-mux) run_mux ;;
  *) awk 'NR == 1 { next } /^#/ { print; next } { exit }' "$0"; exit 2 ;;
esac
