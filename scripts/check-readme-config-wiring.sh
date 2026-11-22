#!/usr/bin/env bash
# scripts/check-readme-config-wiring.sh — fail-closed gate verifying every TOML
# key advertised in README.md's sample ft.toml blocks is NOT listed as
# `parsed_but_unconsumed` in docs/attestations/doctrine/config-key-wiring-status.json
# (ft-mgy5t2.17 / RC4.G102).
#
# Usage:
#   scripts/check-readme-config-wiring.sh [--json] [--readme PATH] [--inventory PATH]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
README_PATH="$ROOT/README.md"
INVENTORY_PATH="$ROOT/docs/attestations/doctrine/config-key-wiring-status.json"
JSON_OUTPUT=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --readme)
      [[ $# -ge 2 ]] || { echo "error: --readme requires a value" >&2; exit 2; }
      README_PATH="$2"; shift 2 ;;
    --inventory)
      [[ $# -ge 2 ]] || { echo "error: --inventory requires a value" >&2; exit 2; }
      INVENTORY_PATH="$2"; shift 2 ;;
    --json) JSON_OUTPUT=1; shift ;;
    -h|--help) sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

python3 - "$README_PATH" "$INVENTORY_PATH" "$JSON_OUTPUT" <<'PY'
import json
import re
import sys
from pathlib import Path

readme_path = Path(sys.argv[1])
inv_path = Path(sys.argv[2])
json_output = sys.argv[3] == "1"

for label, p in [("README", readme_path), ("inventory", inv_path)]:
    if not p.is_file():
        sys.stderr.write(f"error: {label} file not found: {p}\n")
        sys.exit(2)

inv = json.loads(inv_path.read_text(encoding="utf-8"))
records = inv.get("records", [])
unconsumed = {
    rec["key"]: rec
    for rec in records
    if rec.get("status") == "parsed_but_unconsumed"
}
retired = {
    rec["key"]: rec
    for rec in records
    if rec.get("status") == "retired_fail_closed"
}
forbidden = {**unconsumed, **retired}
consumed = {
    rec["key"]: rec
    for rec in records
    if rec.get("status") == "consumed"
}

# Extract all ```toml fenced blocks from README.md and track table + full dotted key paths
lines = readme_path.read_text(encoding="utf-8").splitlines()
in_toml = False
current_table = ""
documented_keys = []  # list of (lineno, dotted_key)

for lineno, raw in enumerate(lines, start=1):
    stripped = raw.strip()
    if stripped.startswith("```toml"):
        in_toml = True
        current_table = ""
        continue
    if in_toml and stripped.startswith("```"):
        in_toml = False
        current_table = ""
        continue
    if not in_toml or not stripped or stripped.startswith("#"):
        continue
    m_tbl = re.match(r"^\[+([A-Za-z0-9_.-]+)\]+", stripped)
    if m_tbl:
        current_table = m_tbl.group(1)
        documented_keys.append((lineno, current_table))
        continue
    m_kv = re.match(r"^([A-Za-z0-9_.-]+)\s*=", stripped)
    if m_kv:
        key = m_kv.group(1)
        full = f"{current_table}.{key}" if current_table else key
        documented_keys.append((lineno, full))

def compile_inventory_key_pattern(inv_key: str) -> re.Pattern[str]:
    """Compile an inventory key (which may contain `[]` array markers or `<name>`
    table placeholders, e.g. `sync.targets[].default_direction` or
    `patterns.pack_overrides.<pack>.extra`) into a strict anchored regex that
    matches the exact key or any sub-key beneath it."""
    parts = re.split(r"(\[\]|<[^>]+>)", inv_key)
    regex_parts = []
    for part in parts:
        if part == "[]":
            regex_parts.append(r"(?:\[\])?")
        elif part.startswith("<") and part.endswith(">"):
            regex_parts.append(r"[^.]+")
        else:
            regex_parts.append(re.escape(part))
    return re.compile("^" + "".join(regex_parts) + r"(?:\.|$)")


forbidden_matchers = [
    (bad_key, rec, compile_inventory_key_pattern(bad_key))
    for bad_key, rec in forbidden.items()
]

violations = []
for lineno, full_key in documented_keys:
    for bad_key, rec, pattern in forbidden_matchers:
        # Exact match (e.g. [safety.capabilities], search.reranker_enabled,
        # [[sync.targets]] default_direction, [patterns.pack_overrides.core] extra)
        # or sub-key under an unconsumed/retired table (e.g. safety.capabilities.allow_*).
        # Do NOT flag valid parent tables like [safety] or [ingest] unless the
        # documented key itself matches or falls under a non-consumed entry.
        if pattern.match(full_key):
            violations.append({
                "readme_line": lineno,
                "readme_key": full_key,
                "unconsumed_inventory_key": bad_key,
                "inventory_status": rec.get("status"),
                "tracking_bead": rec.get("tracking_bead"),
                "detail": rec.get("evidence"),
            })

ok = len(violations) == 0
payload = {
    "schema_version": "frankenterm.readme_config_wiring.v1",
    "ok": ok,
    "verdict": "pass" if ok else "fail",
    "keys_audited": len(records),
    "keys_wired": len(consumed),
    "keys_removed": len(retired),
    "unconsumed_remaining": len(unconsumed),
    "readme_keys_checked": len(documented_keys),
    "inventory_consumed_count": len(consumed),
    "inventory_retired_count": len(retired),
    "inventory_unconsumed_count": len(unconsumed),
    "violation_count": len(violations),
    "violations": violations,
}

if json_output:
    print(json.dumps(payload, indent=2, sort_keys=True))
else:
    if ok:
        print(
            f"readme config wiring passed: readme_keys_checked={len(documented_keys)} "
            f"consumed_inventory={len(consumed)} retired_inventory={len(retired)} "
            f"unconsumed_inventory={len(unconsumed)} violations=0"
        )
    else:
        print(f"readme config wiring FAILED: {len(violations)} violation(s)")
        for v in violations:
            print(
                f"  FAIL {readme_path}:{v['readme_line']} key '{v['readme_key']}' "
                f"hits {v['inventory_status']} '{v['unconsumed_inventory_key']}' ({v['tracking_bead']})"
            )

sys.exit(0 if ok else 1)
PY
