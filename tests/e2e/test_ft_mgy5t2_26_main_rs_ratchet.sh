#!/usr/bin/env bash
# tests/e2e/test_ft_mgy5t2_26_main_rs_ratchet.sh — Verification tests for
# ft-mgy5t2.25 / ft-mgy5t2.26 (RC4.G106 main.rs line-count ratchet + Rule-1
# root cleanup manifest integrity).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
RATCHET="$ROOT/scripts/check-main-rs-ratchet.sh"
BUDGET_FILE="$ROOT/docs/metrics/main-rs-line-budget.txt"
MANIFEST="$ROOT/docs/ops/root-clutter-cleanup-manifest-2026-11-20.md"

python3 - "$ROOT" "$RATCHET" "$BUDGET_FILE" "$MANIFEST" <<'PY'
import json
import subprocess
import sys
import tempfile
from pathlib import Path

root = Path(sys.argv[1])
ratchet = Path(sys.argv[2])
budget_file = Path(sys.argv[3])
manifest = Path(sys.argv[4])

cases = []

# 1. Positive: live main.rs satisfies budget
p1 = subprocess.run(["bash", str(ratchet), "--json"], capture_output=True, text=True)
d1 = json.loads(p1.stdout)
cases.append({
    "case_id": "pos_live_main_rs_within_budget",
    "lines": d1.get("lines"),
    "budget": d1.get("budget"),
    "delta": d1.get("delta"),
    "expected_exit": 0,
    "actual_exit": p1.returncode,
    "verdict": "pass" if (p1.returncode == 0 and d1.get("ok") is True and d1.get("delta", 1) <= 0) else "fail",
})

with tempfile.TemporaryDirectory(prefix="ft-g106-test-") as td:
    tdp = Path(td)
    # 2. Negative: main.rs exceeds budget by +1 line
    syn_main = tdp / "main.rs"
    syn_budget = tdp / "budget.txt"
    syn_main.write_text("fn main() {}\n" * 11, encoding="utf-8")
    syn_budget.write_text("# ceiling\n10\n", encoding="utf-8")
    p2 = subprocess.run(
        ["bash", str(ratchet), "--main-rs", str(syn_main), "--budget-file", str(syn_budget), "--json"],
        capture_output=True, text=True,
    )
    d2 = json.loads(p2.stdout)
    cases.append({
        "case_id": "neg_exceeds_budget_by_one_line",
        "lines": d2.get("lines"),
        "budget": d2.get("budget"),
        "delta": d2.get("delta"),
        "expected_exit": 1,
        "actual_exit": p2.returncode,
        "verdict": "pass" if (p2.returncode == 1 and d2.get("ok") is False and d2.get("delta") == 1) else "fail",
    })

    # 3. Positive: monotonic shrinkage (budget - 1) passes
    syn_main.write_text("fn main() {}\n" * 9, encoding="utf-8")
    p3 = subprocess.run(
        ["bash", str(ratchet), "--main-rs", str(syn_main), "--budget-file", str(syn_budget), "--json"],
        capture_output=True, text=True,
    )
    d3 = json.loads(p3.stdout)
    cases.append({
        "case_id": "pos_monotonic_shrinkage_passes",
        "lines": d3.get("lines"),
        "budget": d3.get("budget"),
        "delta": d3.get("delta"),
        "expected_exit": 0,
        "actual_exit": p3.returncode,
        "verdict": "pass" if (p3.returncode == 0 and d3.get("ok") is True and d3.get("delta") == -1) else "fail",
    })

    # 4. Negative: malformed non-numeric budget fails closed with exit 2
    bad_budget = tdp / "bad_budget.txt"
    bad_budget.write_text("not_a_number\n", encoding="utf-8")
    p4 = subprocess.run(
        ["bash", str(ratchet), "--main-rs", str(syn_main), "--budget-file", str(bad_budget), "--json"],
        capture_output=True, text=True,
    )
    d4 = json.loads(p4.stdout)
    cases.append({
        "case_id": "neg_malformed_budget_fails_closed",
        "reason": d4.get("reason"),
        "expected_exit": 2,
        "actual_exit": p4.returncode,
        "verdict": "pass" if (p4.returncode == 2 and d4.get("reason") == "invalid_budget_value") else "fail",
    })

# 5. Positive: release-gates.sh --list includes main.rs line-count ratchet
p5 = subprocess.run(["bash", str(root / "scripts/release-gates.sh"), "--list"], capture_output=True, text=True)
has_gate = "main.rs line-count ratchet" in p5.stdout and "scripts/check-main-rs-ratchet.sh" in p5.stdout
cases.append({
    "case_id": "pos_release_gates_includes_main_rs_ratchet",
    "expected_exit": 0,
    "actual_exit": p5.returncode,
    "has_gate": has_gate,
    "verdict": "pass" if (p5.returncode == 0 and has_gate) else "fail",
})

# 6. Positive: Rule-1 root cleanup manifest exists, has non-deletion clause, and core paths remain untouched
m_txt = manifest.read_text(encoding="utf-8") if manifest.is_file() else ""
required_tokens = [
    "NO FILE OR FOLDER LISTED IN THIS MANIFEST HAS BEEN DELETED",
    "FrankenTerm.app",
    "test_tail_utf8_panic",
    "tests/e2e/artifacts",
    "18 tracked files",
]
missing_tokens = [t for t in required_tokens if t not in m_txt]
untouched_probe = [
    p for p in ("FrankenTerm.app", "test_tail_utf8_panic", "librust_out.rlib", ".synccost-probe.bin")
    if not (root / p).exists()
]
cases.append({
    "case_id": "pos_rule1_root_cleanup_manifest_and_zero_deletions",
    "missing_tokens": missing_tokens,
    "missing_on_disk": untouched_probe,
    "verdict": "pass" if (not missing_tokens and not untouched_probe) else "fail",
})

# 7. Positive: CLI-family extraction manifest matches wave-1..5 modules, zero overlap with next_waves, and live budget
ext_manifest = root / "docs" / "metrics" / "cli-family-extraction-manifest.json"
ext_data = json.loads(ext_manifest.read_text(encoding="utf-8")) if ext_manifest.is_file() else {}
wave1 = ext_data.get("wave1_completed", [])
wave2 = ext_data.get("wave2_completed", [])
wave3 = ext_data.get("wave3_completed", [])
wave4 = ext_data.get("wave4_completed", [])
wave5 = ext_data.get("wave5_completed", [])
next_waves = ext_data.get("next_waves_greedy_marginal_gain", [])
completed_all = wave1 + wave2 + wave3 + wave4 + wave5
completed_families = {item["family"] for item in completed_all}
overlap_families = sorted(completed_families.intersection({item["family"] for item in next_waves}))
missing_modules = [
    item["target_module"]
    for item in completed_all
    if not (root / item["target_module"]).is_file()
]
cases.append({
    "case_id": "pos_cli_family_extraction_manifest_valid",
    "wave1_count": len(wave1),
    "wave2_count": len(wave2),
    "wave3_count": len(wave3),
    "wave4_count": len(wave4),
    "wave5_count": len(wave5),
    "next_waves_count": len(next_waves),
    "missing_modules": missing_modules,
    "overlap_families": overlap_families,
    "manifest_lines_match_live": ext_data.get("current_main_rs_lines") == cases[0].get("lines"),
    "verdict": "pass" if (
        len(wave1) == 3
        and len(wave2) == 3
        and len(wave3) == 3
        and len(wave4) == 2
        and len(wave5) >= 1
        and len(next_waves) >= 4
        and not missing_modules
        and not overlap_families
        and ext_data.get("current_main_rs_lines") == cases[0].get("lines")
    ) else "fail",
})

# 8 & 9. CLI --help bisimulation oracle: positive (0 byte diffs) + negative (1-byte drift caught)
bisim = root / "scripts" / "check-cli-help-bisimulation.sh"
with tempfile.TemporaryDirectory() as td2:
    td2p = Path(td2)
    base_bin = td2p / "ft_base"
    same_bin = td2p / "ft_same"
    drift_bin = td2p / "ft_drift"
    base_script = "#!/usr/bin/env bash\necho \"ft help: $*\"\n"
    drift_script = "#!/usr/bin/env bash\nif [ \"${1:-}\" = \"doctor\" ]; then echo \"ft help DRIFT: $*\"; else echo \"ft help: $*\"; fi\n"
    for p, content in ((base_bin, base_script), (same_bin, base_script), (drift_bin, drift_script)):
        p.write_text(content, encoding="utf-8")
        p.chmod(0o755)
    p8 = subprocess.run([str(bisim), "--baseline", str(base_bin), "--candidate", str(same_bin), "--json"], capture_output=True, text=True)
    j8 = json.loads(p8.stdout) if p8.stdout.strip() else {}
    cases.append({
        "case_id": "pos_cli_help_bisimulation_zero_diffs",
        "expected_exit": 0,
        "actual_exit": p8.returncode,
        "cli_help_diffs": j8.get("cli_help_diffs"),
        "verdict": "pass" if (p8.returncode == 0 and j8.get("cli_help_diffs") == 0) else "fail",
    })
    p9 = subprocess.run([str(bisim), "--baseline", str(base_bin), "--candidate", str(drift_bin), "--json"], capture_output=True, text=True)
    j9 = json.loads(p9.stdout) if p9.stdout.strip() else {}
    cases.append({
        "case_id": "neg_cli_help_bisimulation_catches_drift",
        "expected_exit": 1,
        "actual_exit": p9.returncode,
        "cli_help_diffs": j9.get("cli_help_diffs"),
        "drifted": j9.get("drifted"),
        "verdict": "pass" if (p9.returncode == 1 and j9.get("cli_help_diffs") == 1 and j9.get("drifted") == ["doctor"]) else "fail",
    })

failed = sum(1 for c in cases if c["verdict"] != "pass")
receipt = {
    "schema_version": "frankenterm.test_receipt.v1",
    "bead_id": "ft-mgy5t2.26",
    "parent_bead": "ft-mgy5t2.25",
    "ok": failed == 0,
    "passed": len(cases) - failed,
    "failed": failed,
    "cases": cases,
}
print(json.dumps(receipt, indent=2))
sys.exit(0 if failed == 0 else 1)
PY
