#!/usr/bin/env bash
# scripts/check-cli-help-bisimulation.sh
#
# CLI --help subtree bisimulation oracle for ft-mgy5t2.25 / ft-mgy5t2.26 / ft-xxfwy.26.
# Compares captured --help subtrees (root + extracted command families & key subcommands)
# between two `ft` binaries (or against a captured baseline directory) and fails closed
# with exit 1 on any single-byte difference (or exit 2 on invocation/capture errors).
#
# Usage:
#   scripts/check-cli-help-bisimulation.sh --baseline <ft_old> --candidate <ft_new> [--json]
#   scripts/check-cli-help-bisimulation.sh --capture <ft_bin> --out-dir <dir>
#   scripts/check-cli-help-bisimulation.sh --baseline-dir <dir> --candidate <ft_new> [--json]
set -euo pipefail

BASELINE_BIN=""
BASELINE_DIR=""
CANDIDATE_BIN=""
CAPTURE_BIN=""
OUT_DIR=""
JSON_OUT=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --baseline)
            [ "$#" -ge 2 ] || { echo "error: --baseline requires a path" >&2; exit 2; }
            BASELINE_BIN="$2"; shift 2 ;;
        --baseline-dir)
            [ "$#" -ge 2 ] || { echo "error: --baseline-dir requires a directory" >&2; exit 2; }
            BASELINE_DIR="$2"; shift 2 ;;
        --candidate)
            [ "$#" -ge 2 ] || { echo "error: --candidate requires a path" >&2; exit 2; }
            CANDIDATE_BIN="$2"; shift 2 ;;
        --capture)
            [ "$#" -ge 2 ] || { echo "error: --capture requires a path" >&2; exit 2; }
            CAPTURE_BIN="$2"; shift 2 ;;
        --out-dir)
            [ "$#" -ge 2 ] || { echo "error: --out-dir requires a directory" >&2; exit 2; }
            OUT_DIR="$2"; shift 2 ;;
        --json) JSON_OUT=1; shift ;;
        -h|--help)
            sed -n '2,14p' "$0"
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
done

SUBTREES=(
    "root:"
    "mobile:mobile"
    "mobile_export:mobile export"
    "attestation:attestation"
    "attestation_verify:attestation verify"
    "doctor:doctor"
    "storage:storage"
    "storage_advise:storage advise"
    "learn:learn"
    "backup:backup"
    "backup_export:backup export"
    "backup_import:backup import"
    "db:db"
    "db_migrate:db migrate"
    "db_check:db check"
    "rules:rules"
    "rules_list:rules list"
    "notify:notify"
    "notify_test:notify test"
    "config:config"
    "config_validate:config validate"
    "config_show:config show"
    "config_profile:config profile"
    "auth:auth"
    "auth_test:auth test"
    "auth_status:auth status"
    "auth_bootstrap:auth bootstrap"
    "tx:tx"
    "tx_plan:tx plan"
    "tx_run:tx run"
    "tx_rollback:tx rollback"
    "tx_show:tx show"
    "tx_reconcile:tx reconcile"
    "mission:mission"
    "mission_plan:mission plan"
    "mission_status:mission status"
    "mission_explain:mission explain"
    "mission_run:mission run"
    "mission_pause:mission pause"
    "mission_resume:mission resume"
    "mission_abort:mission abort"
)

capture_tree() {
    local bin="$1"
    local dir="$2"
    if [ ! -x "$bin" ]; then
        echo "error: binary not executable: $bin" >&2
        return 2
    fi
    mkdir -p "$dir"
    local spec name args
    for spec in "${SUBTREES[@]}"; do
        name="${spec%%:*}"
        args="${spec#*:}"
        if [ -z "$args" ]; then
            NO_COLOR=1 "$bin" --help > "$dir/${name}.help.txt" 2>&1 || return 2
        else
            # shellcheck disable=SC2086
            NO_COLOR=1 "$bin" $args --help > "$dir/${name}.help.txt" 2>&1 || return 2
        fi
    done
}

if [ -n "$CAPTURE_BIN" ]; then
    if [ -z "$OUT_DIR" ]; then
        echo "error: --capture requires --out-dir" >&2
        exit 2
    fi
    capture_tree "$CAPTURE_BIN" "$OUT_DIR"
    echo "captured CLI help subtrees to $OUT_DIR"
    exit 0
fi

if [ -z "$CANDIDATE_BIN" ] || { [ -z "$BASELINE_BIN" ] && [ -z "$BASELINE_DIR" ]; }; then
    echo "error: require (--baseline <bin> | --baseline-dir <dir>) and --candidate <bin>" >&2
    exit 2
fi

TMP_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMP_ROOT"' EXIT

if [ -n "$BASELINE_BIN" ]; then
    BASE_DIR="$TMP_ROOT/baseline"
    capture_tree "$BASELINE_BIN" "$BASE_DIR"
else
    if [ ! -d "$BASELINE_DIR" ]; then
        echo "error: baseline dir not found: $BASELINE_DIR" >&2
        exit 2
    fi
    BASE_DIR="$BASELINE_DIR"
fi

CAND_DIR="$TMP_ROOT/candidate"
capture_tree "$CANDIDATE_BIN" "$CAND_DIR"

CHECKED=0
DIFFS=0
MISSING=0
DRIFTED_JSON=""
MISSING_JSON=""

append_json_str() {
    local cur="$1"
    local val="$2"
    if [ -z "$cur" ]; then
        printf '"%s"' "$val"
    else
        printf '%s,"%s"' "$cur" "$val"
    fi
}

for spec in "${SUBTREES[@]}"; do
    name="${spec%%:*}"
    CHECKED=$((CHECKED + 1))
    if [ ! -f "$BASE_DIR/${name}.help.txt" ]; then
        MISSING=$((MISSING + 1))
        MISSING_JSON="$(append_json_str "$MISSING_JSON" "$name")"
        continue
    fi
    if ! diff -u "$BASE_DIR/${name}.help.txt" "$CAND_DIR/${name}.help.txt" > "$TMP_ROOT/${name}.diff" 2>&1; then
        DIFFS=$((DIFFS + 1))
        DRIFTED_JSON="$(append_json_str "$DRIFTED_JSON" "$name")"
    fi
done

if [ "$JSON_OUT" -eq 1 ]; then
    OK_BOOL="true"
    if [ "$DIFFS" -ne 0 ] || [ "$MISSING" -ne 0 ]; then
        OK_BOOL="false"
    fi
    printf '{"schema_version":"frankenterm.cli_help_bisimulation.v1","ok":%s,"subtrees_checked":%d,"cli_help_diffs":%d,"missing_baselines":[%s],"drifted":[%s]}\n' \
        "$OK_BOOL" "$CHECKED" "$DIFFS" "$MISSING_JSON" "$DRIFTED_JSON"
else
    if [ "$DIFFS" -eq 0 ] && [ "$MISSING" -eq 0 ]; then
        echo "CLI help bisimulation PASS: 0 byte diffs across ${CHECKED} subtrees"
    elif [ "$MISSING" -ne 0 ]; then
        echo "CLI help bisimulation FAIL: ${MISSING} missing baseline(s) and ${DIFFS} drift(s) across ${CHECKED} subtrees" >&2
    else
        echo "CLI help bisimulation FAIL: ${DIFFS}/${CHECKED} subtrees drifted ([${DRIFTED_JSON}])" >&2
    fi
fi

[ "$DIFFS" -eq 0 ] && [ "$MISSING" -eq 0 ]
