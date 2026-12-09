#!/usr/bin/env bash
# ft-xbnl0.5.2 — Permanent finish-line guard composition.
#
# Runs every guard listed in docs/ft-xbnl0-5-2-finish-line-guards.json
# and aggregates the results into a single summary.json. This is the entry
# point for the release gate (scripts/release-gates.sh; DSR-only) and the
# contributor path (cargo test ft_xbnl0_5_2_finish_line_guards).
#
# Exit codes:
#   0  all guards passed
#   1  one or more guards failed (actionable — see individual guard reports)
#   2  composition internal error (manifest missing, jq missing, etc.)
set -euo pipefail

# Standalone runs also start Bash validators with large Python here-documents.
if [[ $OSTYPE == darwin* && -z ${BASH_COMPAT:-} ]] &&
   bash -c '(( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) ))'; then
  export BASH_COMPAT=5.0
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
MANIFEST="${ROOT_DIR}/docs/ft-xbnl0-5-2-finish-line-guards.json"
DEFAULT_OUT="${ROOT_DIR}/docs/ft-xbnl0-5-2-finish-line-guards-validation.json"
OUT_PATH="${DEFAULT_OUT}"
VERBOSE=0
RCH_READY=0
RCH_RUN_ID="${FT_XBNL0_5_2_RCH_RUN_ID:-$(date -u +%Y%m%dT%H%M%SZ)-$$}"

# Keep local cargo-based finish-line guards off any globally-exported shared
# target dir. By default, keep artifacts under this repo's target tree so
# callers do not leave stale /tmp targets behind; bead-specific runs may still
# opt out explicitly.
: "${FT_XBNL0_5_2_CARGO_TARGET_DIR:=target/finish-line-guards/cargo-target}"
export CARGO_TARGET_DIR="${FT_XBNL0_5_2_CARGO_TARGET_DIR}"

# shellcheck source=tests/e2e/lib_rch_guards.sh
source "${ROOT_DIR}/tests/e2e/lib_rch_guards.sh"
RCH_SKIP_SMOKE_PREFLIGHT="${RCH_SKIP_SMOKE_PREFLIGHT:-1}"

# On macOS, prefer the system OpenSSL unless the caller explicitly overrides.
# This avoids flaky vendored openssl-src temp-dir collisions during guard runs.
if [[ "$(uname -s)" == "Darwin" && -z "${OPENSSL_NO_VENDOR:-}" ]]; then
  export OPENSSL_NO_VENDOR=1
fi

usage() {
  cat <<'USAGE'
Usage: check_finish_line_guards.sh [options]

Options:
  --output <path>    Output summary JSON path (default: docs/ft-xbnl0-5-2-finish-line-guards-validation.json)
  --manifest <path>  Override manifest location
  --verbose          Emit per-guard stdout/stderr to the terminal
  -h, --help         Show this help
USAGE
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --output)   OUT_PATH="$2"; shift 2 ;;
    --manifest) MANIFEST="$2"; shift 2 ;;
    --verbose)  VERBOSE=1; shift ;;
    -h|--help)  usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if ! command -v jq >/dev/null 2>&1; then
  echo "error: jq is required for finish-line guard composition" >&2
  exit 2
fi
if ! command -v python3 >/dev/null 2>&1; then
  echo "error: python3 is required for finish-line guard composition" >&2
  exit 2
fi
if [[ ! -f "${MANIFEST}" ]]; then
  echo "error: manifest missing at ${MANIFEST}" >&2
  exit 2
fi

mkdir -p "$(dirname "${OUT_PATH}")"
RUN_ARTIFACT_DIR="${FT_XBNL0_5_2_ARTIFACT_DIR:-$(dirname "${OUT_PATH}")/finish-line-guard-artifacts/${RCH_RUN_ID}}"
mkdir -p "${RUN_ARTIFACT_DIR}"

checked_at="$(date -u +"%Y-%m-%dT%H:%M:%SZ")"

tmp_results="${RUN_ARTIFACT_DIR}/guard-results-000.json"
RESULT_COUNT=0
printf '[]' > "${tmp_results}"

append_result() {
  local guard_id="$1" outcome="$2" reason_code="$3" detail_json="$4"
  local existing
  existing="$(cat "${tmp_results}")"
  local next_index next_results
  next_index=$((RESULT_COUNT + 1))
  printf -v next_results "%s/guard-results-%03d.json" "${RUN_ARTIFACT_DIR}" "${next_index}"
  echo "${existing}" | jq \
    --arg guard_id "${guard_id}" \
    --arg outcome "${outcome}" \
    --arg reason_code "${reason_code}" \
    --argjson detail "${detail_json}" \
    '. + [{
      guard_id: $guard_id,
      outcome: $outcome,
      reason_code: $reason_code,
      detail: $detail
    }]' > "${next_results}"
  tmp_results="${next_results}"
  RESULT_COUNT="${next_index}"
}

ensure_rch_for_cargo_guard() {
  if [[ "${RCH_READY}" -eq 1 ]]; then
    return 0
  fi

  local rch_log_dir
  rch_log_dir="${FT_XBNL0_5_2_RCH_LOG_DIR:-$(dirname "${OUT_PATH}")/rch-${RCH_RUN_ID}}"
  mkdir -p "${rch_log_dir}"
  rch_init "${rch_log_dir}" "${RCH_RUN_ID}" "finish_line_guards" "${ROOT_DIR}"
  ensure_rch_ready
  RCH_READY=1
}

run_shell_guard() {
  local guard_id="$1" script_rel="$2" policy_rel="$3" output_rel="$4"
  local script_abs="${ROOT_DIR}/${script_rel}"
  if [[ ! -x "${script_abs}" && ! -f "${script_abs}" ]]; then
    append_result "${guard_id}" "failed" "guard_script_missing" \
      "$(jq -n --arg p "${script_rel}" '{missing_script: $p}')"
    return 1
  fi

  local log_file
  local safe_guard_id
  safe_guard_id="${guard_id//[^A-Za-z0-9_.-]/_}"
  log_file="${RUN_ARTIFACT_DIR}/${safe_guard_id}.shell.log"
  local rc=0
  local args=()
  if [[ -n "${policy_rel}" ]]; then
    args+=(--policy-path "${ROOT_DIR}/${policy_rel}")
  fi
  if [[ -n "${output_rel}" ]]; then
    args+=(--output "${ROOT_DIR}/${output_rel}")
  fi

  set +e
  bash "${script_abs}" "${args[@]}" > "${log_file}" 2>&1
  rc=$?
  set -e

  if [[ ${VERBOSE} -eq 1 ]]; then
    cat "${log_file}" >&2
  fi

  local status error_code
  if [[ -n "${output_rel}" && -f "${ROOT_DIR}/${output_rel}" ]]; then
    status="$(jq -r '.status // "unknown"' "${ROOT_DIR}/${output_rel}")"
    error_code="$(jq -r '.error_code // ""' "${ROOT_DIR}/${output_rel}")"
  else
    status="$([[ ${rc} -eq 0 ]] && echo passed || echo failed)"
    error_code=""
  fi

  local detail
  detail="$(jq -n \
    --arg script "${script_rel}" \
    --arg rc "${rc}" \
    --arg status "${status}" \
    --arg error_code "${error_code}" \
    --arg log_file "${log_file}" \
    --arg log_tail "$(tail -20 "${log_file}" | head -c 4000)" \
    '{script: $script, exit_code: ($rc | tonumber), report_status: $status, error_code: $error_code, log_file: $log_file, log_tail: $log_tail}')"

  if [[ "${status}" == "passed" && ${rc} -eq 0 ]]; then
    append_result "${guard_id}" "passed" "guard_script_passed" "${detail}"
    return 0
  else
    append_result "${guard_id}" "failed" "${error_code:-guard_script_failed}" "${detail}"
    return 1
  fi
}

run_cargo_test_guard() {
  local guard_id="$1" test_name="$2" test_target="$3"
  if [[ "${FT_XBNL0_5_2_SKIP_CARGO_TEST:-0}" == "1" ]]; then
    append_result "${guard_id}" "skipped" "skip_via_FT_XBNL0_5_2_SKIP_CARGO_TEST" \
      "$(jq -n --arg t "${test_name}" '{test_name: $t, skip_reason: "FT_XBNL0_5_2_SKIP_CARGO_TEST=1 set; contributor must run the Cargo test through RCH before relying on this guard."}')"
    return 0
  fi

  local log_file
  local safe_guard_id
  safe_guard_id="${guard_id//[^A-Za-z0-9_.-]/_}"
  log_file="${RUN_ARTIFACT_DIR}/${safe_guard_id}.cargo.log"
  local rc=0
  local target_args=()
  # Manifest entries intentionally store Cargo target args as shell words.
  # shellcheck disable=SC2206
  target_args=(${test_target})

  ensure_rch_for_cargo_guard

  set +e
  run_rch_cargo_logged "${log_file}" \
    env CARGO_TARGET_DIR="${CARGO_TARGET_DIR}" \
    cargo test "${target_args[@]}" "${test_name}" -- --exact
  rc=$?
  set -e

  if [[ ${VERBOSE} -eq 1 ]]; then
    cat "${log_file}" >&2
  fi

  local matched_test_binary=0
  if grep -Eq '^running [1-9][0-9]* tests?$' "${log_file}"; then
    matched_test_binary=1
  fi

  local detail
  detail="$(jq -n \
    --arg test "${test_name}" \
    --arg target "${test_target}" \
    --arg rc "${rc}" \
    --arg matched_test_binary "${matched_test_binary}" \
    --arg cargo_target_dir "${CARGO_TARGET_DIR}" \
    --arg openssl_no_vendor "${OPENSSL_NO_VENDOR:-}" \
    --arg log_file "${log_file}" \
    --arg log_tail "$(tail -20 "${log_file}" | head -c 4000)" \
    '{test_name: $test, test_target: $target, exit_code: ($rc | tonumber), matched_test_binary: ($matched_test_binary | tonumber), cargo_target_dir: $cargo_target_dir, openssl_no_vendor: (if $openssl_no_vendor == "" then null else $openssl_no_vendor end), log_file: $log_file, log_tail: $log_tail}')"

  if [[ ${rc} -eq 0 && ${matched_test_binary} -eq 1 ]]; then
    append_result "${guard_id}" "passed" "cargo_test_passed" "${detail}"
    return 0
  elif [[ ${rc} -eq 0 ]]; then
    append_result "${guard_id}" "failed" "cargo_test_not_found" "${detail}"
    return 1
  else
    append_result "${guard_id}" "failed" "cargo_test_failed" "${detail}"
    return 1
  fi
}

verify_artifact_contract() {
  # Scans tests/e2e/logs/ for recent per-run directories and verifies that
  # each one that claims to follow the artifact contract has both
  # summary.json and structured.log. Missing files become failures.
  local guard_id="finish_line_verification_contract_shape"
  local logs_dir="${ROOT_DIR}/tests/e2e/logs"
  if [[ ! -d "${logs_dir}" ]]; then
    # No e2e runs recorded yet — that's fine, the contract isn't violated.
    append_result "${guard_id}" "passed" "no_e2e_runs" '{"logs_dir": "missing"}'
    return 0
  fi

  local artifact_contract_json
  artifact_contract_json="${RUN_ARTIFACT_DIR}/artifact-contract.json"
  python3 - "${logs_dir}" "${MANIFEST}" <<'PY' > "${artifact_contract_json}"
import json
import re
import sys
from pathlib import Path

logs = Path(sys.argv[1])
manifest = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))
artifact_contract = manifest.get("artifact_contract", {})
required_summary_keys = artifact_contract.get(
    "summary_json_required_keys",
    ["scenario", "bead_id", "run_id", "correlation_id", "outcome", "artifact_dir", "structured_log"],
)
required_structured_fields = artifact_contract.get(
    "structured_log_required_fields",
    ["timestamp", "component", "scenario_id", "correlation_id", "decision_path", "outcome"],
)
# Group run directories by scenario prefix (everything before the trailing
# _YYYYMMDD_HHMMSS timestamp). Only inspect the newest run per scenario —
# older runs might be stale from interrupted local debug sessions and
# inspecting them would punish the contributor for crashes rather than
# catching real artifact-contract drift.
timestamp_suffix = re.compile(r"_\d{8}_\d{6}$")
latest_per_scenario: dict[str, Path] = {}
for run_dir in sorted(logs.iterdir()):
    if not run_dir.is_dir():
        continue
    name = run_dir.name
    m = timestamp_suffix.search(name)
    if not m:
        continue
    scenario = name[: m.start()]
    summary = run_dir / "summary.json"
    structured = run_dir / "structured.log"
    if not (summary.exists() or structured.exists()):
        continue
    prev = latest_per_scenario.get(scenario)
    if prev is None or run_dir.name > prev.name:
        latest_per_scenario[scenario] = run_dir

missing: list[dict] = []
for scenario, run_dir in sorted(latest_per_scenario.items()):
    summary = run_dir / "summary.json"
    structured = run_dir / "structured.log"
    if not summary.exists():
        missing.append(
            {"scenario": scenario, "run_dir": str(run_dir), "missing": "summary.json"}
        )
        continue
    if not structured.exists():
        missing.append(
            {"scenario": scenario, "run_dir": str(run_dir), "missing": "structured.log"}
        )
        continue
    try:
        data = json.loads(summary.read_text(encoding="utf-8"))
    except Exception as e:
        missing.append(
            {"scenario": scenario, "run_dir": str(run_dir), "error": f"summary.json unreadable: {e}"}
        )
        continue
    absent_keys = [k for k in required_summary_keys if k not in data]
    if absent_keys:
        missing.append(
            {"scenario": scenario, "run_dir": str(run_dir), "missing_keys": absent_keys}
        )
        continue

    try:
        lines = structured.read_text(encoding="utf-8").splitlines()
    except Exception as e:
        missing.append(
            {"scenario": scenario, "run_dir": str(run_dir), "error": f"structured.log unreadable: {e}"}
        )
        continue

    entry_count = 0
    for line_no, line in enumerate(lines, start=1):
        if not line.strip():
            continue
        entry_count += 1
        try:
            entry = json.loads(line)
        except Exception as e:
            missing.append(
                {
                    "scenario": scenario,
                    "run_dir": str(run_dir),
                    "structured_log_line": line_no,
                    "error": f"structured.log line is not valid JSON: {e}",
                }
            )
            break

        absent_fields = [field for field in required_structured_fields if field not in entry]
        if absent_fields:
            missing.append(
                {
                    "scenario": scenario,
                    "run_dir": str(run_dir),
                    "structured_log_line": line_no,
                    "missing_structured_fields": absent_fields,
                }
            )
            break

    if entry_count == 0:
        missing.append(
            {
                "scenario": scenario,
                "run_dir": str(run_dir),
                "missing": "structured.log entries",
            }
        )

print(
    json.dumps(
        {
            "inspected": len(latest_per_scenario),
            "missing": missing,
            "policy": "latest-run-per-scenario",
            "required_summary_keys": required_summary_keys,
            "required_structured_log_fields": required_structured_fields,
        },
        sort_keys=True,
    )
)
PY
  local result
  result="$(cat "${artifact_contract_json}")"
  local missing_count
  missing_count="$(echo "${result}" | jq '.missing | length')"
  if [[ "${missing_count}" -eq 0 ]]; then
    append_result "${guard_id}" "passed" "artifact_contract_satisfied" "${result}"
    return 0
  else
    append_result "${guard_id}" "failed" "e2e_missing_summary_json_or_structured_log" "${result}"
    return 1
  fi
}

# Drive each guard listed in the manifest.
guard_count="$(jq '.guards | length' "${MANIFEST}")"
overall_rc=0
for i in $(seq 0 $((guard_count - 1))); do
  guard_id="$(jq -r ".guards[${i}].guard_id" "${MANIFEST}")"
  script_rel="$(jq -r ".guards[${i}].script // \"\"" "${MANIFEST}")"
  policy_rel="$(jq -r ".guards[${i}].policy // \"\"" "${MANIFEST}")"
  output_rel="$(jq -r ".guards[${i}].output_artifact // \"\"" "${MANIFEST}")"
  cargo_test="$(jq -r ".guards[${i}].cargo_test // \"\"" "${MANIFEST}")"
  test_target="$(jq -r ".guards[${i}].test_target // \"\"" "${MANIFEST}")"

  if [[ "${guard_id}" == "finish_line_verification_contract_shape" ]]; then
    if ! verify_artifact_contract; then
      overall_rc=1
    fi
    continue
  fi

  if [[ -n "${script_rel}" ]]; then
    if ! run_shell_guard "${guard_id}" "${script_rel}" "${policy_rel}" "${output_rel}"; then
      overall_rc=1
    fi
  elif [[ -n "${cargo_test}" ]]; then
    if ! run_cargo_test_guard "${guard_id}" "${cargo_test}" "${test_target}"; then
      overall_rc=1
    fi
  else
    append_result "${guard_id}" "failed" "guard_manifest_incomplete" "{}"
    overall_rc=1
  fi
done

results_json="$(cat "${tmp_results}")"
overall_status="$([[ ${overall_rc} -eq 0 ]] && echo passed || echo failed)"

jq -n \
  --arg contract_id "ft.xbnl0.5.2.finish_line_guards.v1" \
  --arg bead_id "ft-xbnl0.5.2" \
  --arg checked_at "${checked_at}" \
  --arg status "${overall_status}" \
  --arg manifest_path "${MANIFEST}" \
  --arg artifact_dir "${RUN_ARTIFACT_DIR}" \
  --argjson guards "${results_json}" \
  '{
    contract_id: $contract_id,
    bead_id: $bead_id,
    checked_at: $checked_at,
    status: $status,
    manifest_path: $manifest_path,
    artifact_dir: $artifact_dir,
    guards: $guards
  }' > "${OUT_PATH}"

if [[ ${overall_rc} -eq 0 ]]; then
  echo "ft-xbnl0.5.2 finish-line guards: ALL PASSED (${guard_count} guards)"
  echo "  summary: ${OUT_PATH}"
else
  echo "ft-xbnl0.5.2 finish-line guards: FAILED"
  echo "  summary: ${OUT_PATH}"
  jq -r '.guards[] | select(.outcome != "passed") | "  - \(.guard_id): \(.outcome) (\(.reason_code))"' "${OUT_PATH}" >&2
fi

exit "${overall_rc}"
