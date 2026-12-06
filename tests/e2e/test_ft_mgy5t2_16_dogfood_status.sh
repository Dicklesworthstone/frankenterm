#!/usr/bin/env bash
# tests/e2e/test_ft_mgy5t2_16_dogfood_status.sh — Verification tests for
# scripts/dogfood-status.sh freshness thresholds and launchd watch template
# (ft-mgy5t2.15 / ft-mgy5t2.16 / RC4.G101).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
DOGFOOD="$ROOT/scripts/dogfood-status.sh"
PLIST="$ROOT/docs/ops/com.frankenterm.watch.plist.template"

python3 - "$ROOT" "$DOGFOOD" "$PLIST" <<'PY'
import json
import os
import plistlib
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

root = Path(sys.argv[1])
dogfood = Path(sys.argv[2])
plist_path = Path(sys.argv[3])


def make_ft_db(db_path: Path, captured_at_ms: int | None) -> None:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    con = sqlite3.connect(str(db_path))
    cur = con.cursor()
    cur.execute("CREATE TABLE ft_meta (schema_version INTEGER);")
    cur.execute("INSERT INTO ft_meta VALUES (20);")
    cur.execute("CREATE TABLE output_segments (id INTEGER PRIMARY KEY, captured_at INTEGER);")
    cur.execute("CREATE TABLE events (id INTEGER PRIMARY KEY);")
    cur.execute("CREATE TABLE workflow_executions (id INTEGER PRIMARY KEY);")
    cur.execute("CREATE TABLE audit_actions (id INTEGER PRIMARY KEY);")
    if captured_at_ms is not None:
        cur.execute("INSERT INTO output_segments (captured_at) VALUES (?);", (captured_at_ms,))
    con.commit()
    con.close()


now_ms = int(time.time() * 1000)
cases = []

with tempfile.TemporaryDirectory(prefix="ft-g101-dogfood-") as td:
    tdp = Path(td)

    # 1. Positive: fresh capture (1 hour ago, limit 24h)
    fresh_root = tdp / "fresh"
    make_ft_db(fresh_root / ".ft" / "ft.db", now_ms - 3600 * 1000)
    p1 = subprocess.run(
        ["bash", str(dogfood), "--json", "--root", str(fresh_root)],
        capture_output=True, text=True,
        env={**os.environ, "MAX_AGE_HOURS": "24"},
    )
    d1 = json.loads(p1.stdout)
    cases.append({
        "case_id": "pos_fresh_capture_passes",
        "verdict_value": d1.get("verdict"),
        "ok": d1.get("ok"),
        "age_hours": d1.get("newest_capture_age_hours"),
        "expected_exit": 0,
        "actual_exit": p1.returncode,
        "verdict": "pass" if (p1.returncode == 0 and d1.get("verdict") == "fresh" and d1.get("ok") is True) else "fail",
    })

    # 2. Negative: stale capture (48 hours ago, limit 24h)
    stale_root = tdp / "stale"
    make_ft_db(stale_root / ".ft" / "ft.db", now_ms - 48 * 3600 * 1000)
    p2 = subprocess.run(
        ["bash", str(dogfood), "--json", "--root", str(stale_root)],
        capture_output=True, text=True,
        env={**os.environ, "MAX_AGE_HOURS": "24"},
    )
    d2 = json.loads(p2.stdout)
    cases.append({
        "case_id": "neg_stale_capture_fails",
        "verdict_value": d2.get("verdict"),
        "ok": d2.get("ok"),
        "age_hours": d2.get("newest_capture_age_hours"),
        "expected_exit": 1,
        "actual_exit": p2.returncode,
        "verdict": "pass" if (p2.returncode == 1 and d2.get("verdict") == "stale" and d2.get("ok") is False) else "fail",
    })

    # 3. Negative: empty output_segments table -> no_capture_found
    empty_root = tdp / "empty"
    make_ft_db(empty_root / ".ft" / "ft.db", None)
    p3 = subprocess.run(
        ["bash", str(dogfood), "--json", "--root", str(empty_root)],
        capture_output=True, text=True,
        env={**os.environ, "MAX_AGE_HOURS": "24"},
    )
    d3 = json.loads(p3.stdout)
    cases.append({
        "case_id": "neg_empty_db_no_capture_found",
        "verdict_value": d3.get("verdict"),
        "ok": d3.get("ok"),
        "expected_exit": 1,
        "actual_exit": p3.returncode,
        "verdict": "pass" if (p3.returncode == 1 and d3.get("verdict") == "no_capture_found" and d3.get("ok") is False) else "fail",
    })

# 4. Positive: launchd plist template parses cleanly and carries required keys
plist_ok = False
plist_err = None
try:
    parsed = plistlib.loads(plist_path.read_bytes())
    plist_ok = (
        parsed.get("Label") == "com.frankenterm.watch"
        and parsed.get("RunAtLoad") is True
        and isinstance(parsed.get("ProgramArguments"), list)
        and "watch" in parsed["ProgramArguments"]
        and parsed.get("ThrottleInterval", 0) >= 10
    )
except Exception as exc:
    plist_err = str(exc)

cases.append({
    "case_id": "pos_launchd_watch_plist_valid",
    "plist_ok": plist_ok,
    "error": plist_err,
    "verdict": "pass" if plist_ok else "fail",
})

failed = sum(1 for c in cases if c["verdict"] != "pass")
receipt = {
    "schema_version": "frankenterm.test_receipt.v1",
    "bead_id": "ft-mgy5t2.16",
    "parent_bead": "ft-mgy5t2.15",
    "ok": failed == 0,
    "passed": len(cases) - failed,
    "failed": failed,
    "cases": cases,
}
print(json.dumps(receipt, indent=2))
sys.exit(0 if failed == 0 else 1)
PY
