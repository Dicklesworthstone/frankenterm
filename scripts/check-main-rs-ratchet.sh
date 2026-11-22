#!/usr/bin/env bash
# scripts/check-main-rs-ratchet.sh — Monotonic line-count ratchet for
# crates/frankenterm/src/main.rs (ft-mgy5t2.25 / RC4.G106).
#
# Fails closed (exit 1) if crates/frankenterm/src/main.rs exceeds the ceiling
# in docs/metrics/main-rs-line-budget.txt, and fails closed (exit 2) if either
# file is missing or the budget file has no valid positive integer ceiling.
#
# Usage:
#   scripts/check-main-rs-ratchet.sh [--main-rs PATH] [--budget-file PATH] [--json]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
MAIN_RS="$ROOT/crates/frankenterm/src/main.rs"
BUDGET_FILE="$ROOT/docs/metrics/main-rs-line-budget.txt"
JSON_OUTPUT=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --main-rs)
      [[ $# -ge 2 ]] || { echo "error: --main-rs requires a path" >&2; exit 2; }
      MAIN_RS="$2"; shift 2 ;;
    --budget-file)
      [[ $# -ge 2 ]] || { echo "error: --budget-file requires a path" >&2; exit 2; }
      BUDGET_FILE="$2"; shift 2 ;;
    --json) JSON_OUTPUT=1; shift ;;
    -h|--help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

python3 - "$MAIN_RS" "$BUDGET_FILE" "$JSON_OUTPUT" <<'PY'
import json
import sys
from pathlib import Path

main_rs = Path(sys.argv[1])
budget_file = Path(sys.argv[2])
json_output = sys.argv[3] == "1"


def emit(payload: dict, rc: int) -> None:
    if json_output:
        print(json.dumps(payload, indent=2, sort_keys=True))
    else:
        status = "PASS" if payload["ok"] else "FAIL"
        print(
            f"main-rs-ratchet: {status} lines={payload.get('lines')} "
            f"budget={payload.get('budget')} delta={payload.get('delta')} "
            f"({payload.get('reason')})"
        )
    sys.exit(rc)


if not main_rs.is_file():
    emit({"ok": False, "reason": "missing_main_rs", "main_rs": str(main_rs), "lines": None, "budget": None, "delta": None}, 2)
if not budget_file.is_file():
    emit({"ok": False, "reason": "missing_budget_file", "budget_file": str(budget_file), "lines": None, "budget": None, "delta": None}, 2)

budget_vals = []
for raw in budget_file.read_text(encoding="utf-8").splitlines():
    line = raw.strip()
    if not line or line.startswith("#"):
        continue
    if not line.isdigit():
        emit({"ok": False, "reason": "invalid_budget_value", "raw": line, "lines": None, "budget": None, "delta": None}, 2)
    budget_vals.append(int(line))

if len(budget_vals) != 1 or budget_vals[0] <= 0:
    emit({"ok": False, "reason": "invalid_budget_cardinality", "values": budget_vals, "lines": None, "budget": None, "delta": None}, 2)

budget = budget_vals[0]
with main_rs.open("rb") as fh:
    lines = sum(1 for _ in fh)

delta = lines - budget
ok = lines <= budget
payload = {
    "schema_version": "frankenterm.main_rs_ratchet.v1",
    "ok": ok,
    "main_rs": str(main_rs),
    "budget_file": str(budget_file),
    "lines": lines,
    "budget": budget,
    "delta": delta,
    "reason": "within_budget" if ok else "exceeds_budget",
}
emit(payload, 0 if ok else 1)
PY
