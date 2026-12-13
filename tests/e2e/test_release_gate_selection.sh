#!/usr/bin/env bash
# Exercise the actual selector with isolated script fixtures; no Cargo runs.
# Fixtures and logs are retained for diagnosis, in accordance with AGENTS.md.
set -euo pipefail
# On Darwin, Bash can block writing the fixture here-document before Python starts.
if [[ $OSTYPE == darwin* && -z ${BASH_COMPAT:-} ]] &&
   (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
  BASH_COMPAT=5.0
fi
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RUN_DIR=$(mktemp -d "${TMPDIR:-/tmp}/ft-release-selection.XXXXXXXX")
FIXTURE="$RUN_DIR/fixture"
mkdir -p "$FIXTURE/scripts" "$FIXTURE/docs/security"
cp "$ROOT/scripts/release-gates.sh" "$FIXTURE/scripts/release-gates.sh"
count=0

expect_exit() {
  local expected="$1" label="$2" actual=0
  shift 2
  count=$((count + 1))
  bash "$FIXTURE/scripts/release-gates.sh" "$@" >"$RUN_DIR/$count.log" 2>&1 || actual=$?
  if [[ "$actual" -ne "$expected" ]]; then
    printf 'FAIL %s expected=%s actual=%s log=%s\n' "$label" "$expected" "$actual" "$RUN_DIR/$count.log" >&2
    cat "$RUN_DIR/$count.log" >&2
    exit 1
  fi
  printf 'PASS %s exit=%s\n' "$label" "$actual"
}

expect_exit 2 unknown --only nonexistent-gate
expect_exit 2 missing-name --only
expect_exit 2 empty-name --only ''
expect_exit 2 cargo-excluded --only 'workspace cycles'
expect_exit 1 missing-required --only 'asupersync test-only doctrine'
expect_exit 1 missing-interpreted --only 'release panic contract (profiles)'

cat >"$FIXTURE/scripts/check_asupersync_test_only.sh" <<'SH'
#!/usr/bin/env bash
printf 'ran\n' >> ran-gate
exit 0
SH
expect_exit 1 non-executable --only 'asupersync test-only doctrine'
chmod +x "$FIXTURE/scripts/check_asupersync_test_only.sh"
expect_exit 2 mixed-unknown --only 'asupersync test-only doctrine' --only nonexistent-gate
[[ ! -e "$FIXTURE/ran-gate" ]] || { echo 'mixed-invalid selection executed a gate' >&2; exit 1; }
expect_exit 1 mixed-missing --only 'asupersync test-only doctrine' --only 'runtime_compat residuals'
[[ ! -e "$FIXTURE/ran-gate" ]] || { echo 'missing prerequisite partially executed gates' >&2; exit 1; }
expect_exit 0 list --list --only 'asupersync test-only doctrine'
[[ ! -e "$FIXTURE/ran-gate" ]] || { echo 'listing executed a gate' >&2; exit 1; }
expect_exit 0 positive --only 'asupersync test-only doctrine'
[[ $(wc -l <"$FIXTURE/ran-gate") -eq 1 ]] || exit 1
expect_exit 0 duplicate-selection --only 'asupersync test-only doctrine' --only 'asupersync test-only doctrine'
[[ $(wc -l <"$FIXTURE/ran-gate") -eq 2 ]] || exit 1

cat >"$FIXTURE/scripts/check_runtime_compat_residuals.sh" <<'SH'
#!/usr/bin/env bash
echo 'intentional gate failure' >&2
exit 7
SH
chmod +x "$FIXTURE/scripts/check_runtime_compat_residuals.sh"
expect_exit 1 gate-failure --only 'runtime_compat residuals'
for duration in 0 -1 abc 1.5 ''; do
  expect_exit 2 invalid-fuzz-duration --fuzz-campaign "$duration"
done
expect_exit 2 fuzz-excluded --only 'asupersync test-only doctrine' --fuzz-campaign 1
expect_exit 1 missing-fuzz-manifest --cargo --only 'asupersync test-only doctrine' --fuzz-campaign 1
printf '{"targets":[]}\n' >"$FIXTURE/docs/security/adversarial-contract-fuzz.json"
expect_exit 1 empty-fuzz-manifest --cargo --only 'asupersync test-only doctrine' --fuzz-campaign 1
printf '{malformed\n' >"$FIXTURE/docs/security/adversarial-contract-fuzz.json"
expect_exit 1 malformed-fuzz-manifest --cargo --only 'asupersync test-only doctrine' --fuzz-campaign 1
printf '{"targets":[{"cargo_fuzz_target":"safe_target","seed_corpus":"fuzz/missing/corpus/"}]}\n' >"$FIXTURE/docs/security/adversarial-contract-fuzz.json"
expect_exit 1 missing-fuzz-corpus --cargo --only 'asupersync test-only doctrine' --fuzz-campaign 1
[[ $(wc -l <"$FIXTURE/ran-gate") -eq 2 ]] || { echo 'invalid fuzz request executed a gate' >&2; exit 1; }

# Cargo's successful exit does not prove that the selected test ran.
(
  mkdir "$FIXTURE/bin"
  cat >"$FIXTURE/bin/cargo" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$FT_CARGO_FIXTURE_ARGS"
case "$FT_CARGO_FIXTURE_CASE" in
  empty)
    printf 'running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 42 filtered out\n'
    ;;
  wrong|named)
    name=web_framework::tests::server_started_after_runtime_clock_skew_answers_requests
    [[ "$FT_CARGO_FIXTURE_CASE" == named ]] || name=an_unrelated_test
    printf 'running 1 test\ntest %s ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 41 filtered out\n' "$name"
    ;;
  *) exit 2 ;;
esac
SH
  chmod +x "$FIXTURE/bin/cargo"
  export PATH="$FIXTURE/bin:$PATH" FT_CARGO_FIXTURE_ARGS="$RUN_DIR/cargo-args"
  export FT_CARGO_FIXTURE_CASE=empty
  expect_exit 1 web-liveness-empty --cargo --only 'web api liveness after clock skew'
  export FT_CARGO_FIXTURE_CASE=wrong
  expect_exit 1 web-liveness-wrong-test --cargo --only 'web api liveness after clock skew'
  export FT_CARGO_FIXTURE_CASE=named
  expect_exit 0 web-liveness-named --cargo --only 'web api liveness after clock skew'
  grep -Fxq -- '--exact' "$FT_CARGO_FIXTURE_ARGS"
)

# A production static gate is the positive control, beyond selector fixtures.
bash "$ROOT/scripts/release-gates.sh" --only 'release panic contract (profiles)' >"$RUN_DIR/production.log" 2>&1
rg -q '^PASS release panic contract' "$RUN_DIR/production.log"

# Exercise the real source guards in an owned repository. Only explicit I/O
# failure cases replace scanners; clean/forbidden controls scan actual files.
# These are refusal/integrity checks, not runtime or release capability proof.
(
# A release invocation may use a private index or explicit repository paths.
# Keep that authority for the production control above, but never let fixture
# git add or source enumeration read or modify the caller's repository state.
git_local_environment=$(git rev-parse --local-env-vars)
while IFS= read -r variable; do
  unset "$variable"
done <<< "$git_local_environment"
GUARD_FIXTURE="$RUN_DIR/source-guards"
mkdir -p "$GUARD_FIXTURE/scripts" "$GUARD_FIXTURE/crates/frankenterm-core/src" \
  "$GUARD_FIXTURE/crates/frankenterm-core/tests"
for gate in check_asupersync_test_only.sh check_runtime_compat_residuals.sh check_mux_interface_imports.sh; do
  cp "$ROOT/scripts/$gate" "$GUARD_FIXTURE/scripts/$gate"
done
for index in {1..20}; do
  printf '// owned clean source fixture\n' >"$GUARD_FIXTURE/crates/frankenterm-core/tests/${index}_labruntime.rs"
done
# Preserve the actual mux allowlist positive control without teaching the
# repository-wide guard a forbidden literal in this test's own source.
printf '// %s%s\n' 'dyn ' 'MuxInterface' >"$GUARD_FIXTURE/crates/frankenterm-core/src/wezterm.rs"
printf 'fn longer(_: &%s%sFactory) {}\n' 'dyn ' 'MuxInterface' \
  >"$GUARD_FIXTURE/crates/frankenterm-core/src/longer_identifier.rs"
git -C "$GUARD_FIXTURE" init -q -b main
git -C "$GUARD_FIXTURE" add scripts crates
# Every guard must scan repository files even when a caller redirects stdin.
# Without an explicit rg path, this harmless input can produce a false clean.
printf 'owned input is not repository source\n' >"$RUN_DIR/guard-stdin"

expect_guard_exit() {
  local expected="$1" label="$2" mode="$3" gate="$4" actual=0
  count=$((count + 1))
  FT_GUARD_FAILURE_MODE="$mode" bash -c '
    command() {
      if [[ "$1" == -v && "${2:-}" == rg && "$FT_GUARD_FAILURE_MODE" == git-* ]]; then
        return 1
      fi
      builtin command "$@"
    }
    rg() {
      if [[ "$FT_GUARD_FAILURE_MODE" == rg-error ]]; then
        echo "planted rg scanner failure" >&2
        return 2
      fi
      builtin command rg "$@"
    }
    git() {
      if [[ ( "$1" == grep && "$FT_GUARD_FAILURE_MODE" == git-grep-error ) ||
            ( "$1" == ls-files && "$*" == *"*.rs"* && "$FT_GUARD_FAILURE_MODE" == rust-enumeration-error ) ||
            ( "$1" == ls-files && "$FT_GUARD_FAILURE_MODE" == enumeration-error ) ]]; then
        echo "planted git scanner/enumeration failure" >&2
        return 2
      fi
      builtin command git "$@"
    }
    grep() {
      if [[ "$FT_GUARD_FAILURE_MODE" == grep-error ]]; then
        echo "planted grep scanner/filter failure" >&2
        return 2
      fi
      builtin command grep "$@"
    }
    export -f command rg git grep
    bash "$1"
  ' guard-case "$GUARD_FIXTURE/scripts/$gate" <"$RUN_DIR/guard-stdin" >"$RUN_DIR/$count.log" 2>&1 || actual=$?
  if [[ "$actual" -ne "$expected" ]]; then
    printf 'FAIL %s expected=%s actual=%s log=%s\n' "$label" "$expected" "$actual" "$RUN_DIR/$count.log" >&2
    cat "$RUN_DIR/$count.log" >&2
    exit 1
  fi
  printf 'PASS %s exit=%s log=%s\n' "$label" "$actual" "$RUN_DIR/$count.log"
}

expect_guard_exit 0 asupersync-clean real check_asupersync_test_only.sh
expect_guard_exit 0 runtime-clean real check_runtime_compat_residuals.sh
expect_guard_exit 0 mux-allowlisted real check_mux_interface_imports.sh
expect_guard_exit 2 asupersync-enumeration-fails enumeration-error check_asupersync_test_only.sh
expect_guard_exit 2 asupersync-grep-fails grep-error check_asupersync_test_only.sh
expect_guard_exit 2 mux-allowlist-filter-fails grep-error check_mux_interface_imports.sh

# The Unix guard must cover a long test body without exempting its siblings.
cp "$ROOT/scripts/check_windows_unix_coupling.sh" "$GUARD_FIXTURE/scripts/"
printf '# no accepted couplings\n' >"$GUARD_FIXTURE/scripts/windows-unix-coupling-baseline.txt"
socket_test="$GUARD_FIXTURE/crates/frankenterm-core/tests/socket.rs"
cat >"$socket_test" <<'RS'
#[cfg(all(unix, feature = "distributed"))]
#[test]
fn replay() {
    let size = 4096;

    let _ = std::os::unix::net::UnixStream::pair();
}
RS
git -C "$GUARD_FIXTURE" add "$socket_test"
expect_guard_exit 0 unix-test-guard real check_windows_unix_coupling.sh
expect_guard_exit 2 unix-source-scan-failed rust-enumeration-error check_windows_unix_coupling.sh
printf 'fn sibling() {\n    use std::os::unix::net::UnixListener;\n}\n' >>"$socket_test"
expect_guard_exit 1 unix-test-sibling real check_windows_unix_coupling.sh
grep -q 'UnixListener' "$RUN_DIR/$count.log"
printf '#[test]\nfn replay() {\n\n    let _ = std::os::unix::net::UnixStream::pair();\n}\n' >"$socket_test"
expect_guard_exit 1 unix-test-without-guard real check_windows_unix_coupling.sh
grep -q 'UnixStream::pair' "$RUN_DIR/$count.log"
printf '#[cfg(not(unix))]\n#[test]\nfn other() {\n\n    use std::os::unix::net::UnixStream;\n}\n' >"$socket_test"
expect_guard_exit 1 unix-test-inverted-guard real check_windows_unix_coupling.sh
grep -q 'use std::os::unix::net::UnixStream' "$RUN_DIR/$count.log"

for gate in check_runtime_compat_residuals.sh check_mux_interface_imports.sh; do
  expect_guard_exit 0 "$gate-fallback-clean" git-fallback "$gate"
  expect_guard_exit 2 "$gate-rg-fails" rg-error "$gate"
  expect_guard_exit 2 "$gate-git-grep-fails" git-grep-error "$gate"
done

printf '#[tokio::test]\nasync fn forbidden() {}\nuse crate::runtime_compat;\nfn object(_: &%s%s) {}\n' \
  'dyn ' 'MuxInterface' >"$GUARD_FIXTURE/crates/frankenterm-core/src/forbidden.rs"
git -C "$GUARD_FIXTURE" add crates
for gate in check_asupersync_test_only.sh check_runtime_compat_residuals.sh check_mux_interface_imports.sh; do
  expect_guard_exit 1 "$gate-forbidden-source" real "$gate"
done
for gate in check_runtime_compat_residuals.sh check_mux_interface_imports.sh; do
  expect_guard_exit 1 "$gate-fallback-forbidden-source" git-fallback "$gate"
done

# A dangling tracked symlink deterministically exercises a real grep read
# failure even under privileged accounts. No files are removed to plant it.
ln -s "$GUARD_FIXTURE/missing-target" "$GUARD_FIXTURE/crates/frankenterm-core/src/unreadable.rs"
git -C "$GUARD_FIXTURE" add crates
expect_guard_exit 2 asupersync-real-read-failure real check_asupersync_test_only.sh

# The generated-artifact gate must distinguish generator changes from existing
# edits, including a private index that differs from the actual worktree.
GENERATED_FIXTURE="$RUN_DIR/generated-artifacts"
mkdir -p "$GENERATED_FIXTURE/scripts"
cp "$ROOT/scripts/check_generated_artifacts.sh" "$GENERATED_FIXTURE/scripts/"
printf 'committed\n' >"$GENERATED_FIXTURE/artifact"
git -C "$GENERATED_FIXTURE" init -q -b main
git -C "$GENERATED_FIXTURE" add scripts artifact
git -C "$GENERATED_FIXTURE" -c user.name=GateTest -c user.email=gate@example.invalid \
  -c core.hooksPath=/dev/null commit -qm fixture
printf 'unrelated dirty bytes\n' >"$GENERATED_FIXTURE/artifact"
printf 'existing untracked bytes\n' >"$GENERATED_FIXTURE/untracked"
cat >"$GENERATED_FIXTURE/scripts/generate_schema_docs.sh" <<'SH'
case "$GENERATOR_CASE" in
  unchanged) printf 'schema validation output\n' ;;
  tracked) printf 'regenerated\n' >artifact ;;
  untracked) printf 'regenerated\n' >untracked ;;
  create) printf 'new generated artifact\n' >new-artifact ;;
  executable) chmod +x untracked ;;
  failure) echo 'intentional generator failure' >&2; exit 7 ;;
esac
SH
for mode in unchanged tracked untracked create executable failure; do
  actual=0
  GENERATOR_CASE="$mode" bash "$GENERATED_FIXTURE/scripts/check_generated_artifacts.sh" \
    >"$RUN_DIR/generated-$mode.log" 2>&1 || actual=$?
  case "$mode" in unchanged) expected=0 ;; failure) expected=7 ;; *) expected=1 ;; esac
  if [[ "$actual" -ne "$expected" ]]; then
    cat "$RUN_DIR/generated-$mode.log" >&2
    printf 'FAIL generated %s expected=%s actual=%s\n' "$mode" "$expected" "$actual" >&2
    exit 1
  fi
  printf 'PASS generated %s exit=%s\n' "$mode" "$actual"
done

# A symlink to a FIFO must fingerprint only the link, without reading its
# target. Git omits a preexisting direct FIFO; it too must never block the gate.
mkfifo "$RUN_DIR/external-fifo"
ln -s "$RUN_DIR/external-fifo" "$GENERATED_FIXTURE/fifo-link"
python3 - "$GENERATED_FIXTURE" "$RUN_DIR" <<'PY'
import os
import subprocess
import sys

fixture, logs = sys.argv[1:]
environment = dict(os.environ, GENERATOR_CASE="unchanged")
for special in (False, True):
    if special:
        os.mkfifo(os.path.join(fixture, "direct-fifo"))
    result = subprocess.run(
        ["bash", os.path.join(fixture, "scripts/check_generated_artifacts.sh")],
        env=environment, capture_output=True, timeout=10,
    )
    with open(os.path.join(logs, f"generated-fifo-{special}.log"), "wb") as log:
        log.write(result.stdout + result.stderr)
    assert result.returncode == 0, result.stdout + result.stderr
    print(f"PASS generated FIFO special={special} exit={result.returncode}")
PY

printf 'RELEASE_GATE_SELECTION_SUCCESS cases=%s production=passed artifacts=%s\n' "$count" "$RUN_DIR"
)
