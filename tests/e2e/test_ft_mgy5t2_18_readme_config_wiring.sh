#!/usr/bin/env bash
# tests/e2e/test_ft_mgy5t2_18_readme_config_wiring.sh
# Companion adversarial test suite for ft-mgy5t2.17 / ft-mgy5t2.18 (RC4.G102).
# Proves 100% of TOML keys in README.md's sample ft.toml blocks are wired
# (zero parsed_but_unconsumed exposure) and proves planted unconsumed keys fail closed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"

python3 - "$ROOT" <<'PY'
import json
import subprocess
import sys
import tempfile
from pathlib import Path

root = Path(sys.argv[1])
gate_sh = root / "scripts/check-readme-config-wiring.sh"
readme_src = (root / "README.md").read_text(encoding="utf-8")
results = []

# Positive 1: live README.md passes with 0 violations (now that safety.redaction is Consumed!)
p = subprocess.run(["bash", str(gate_sh), "--json"], capture_output=True, text=True)
out = json.loads(p.stdout)
results.append({
    "case_id": "pos_live_readme_ft_toml_clean",
    "readme_keys_checked": out.get("readme_keys_checked"),
    "expected_exit": 0,
    "actual_exit": p.returncode,
    "verdict": "pass" if (p.returncode == 0 and out["ok"] is True and out["readme_keys_checked"] > 20) else "fail",
})

with tempfile.TemporaryDirectory(prefix="ft-rc4-g102-test-") as td:
    td_path = Path(td)

    # Planted negative 1: advertise unconsumed [safety.capabilities] in fixture README
    r_bad1 = td_path / "README_bad_cap.md"
    r_bad1.write_text(readme_src + "\n```toml\n[safety.capabilities]\nallow_arbitrary_text = true\n```\n")
    p1 = subprocess.run(["bash", str(gate_sh), "--json", "--readme", str(r_bad1)], capture_output=True, text=True)
    out1 = json.loads(p1.stdout)
    hit1 = any(v["unconsumed_inventory_key"] == "safety.capabilities" for v in out1.get("violations", []))
    results.append({
        "case_id": "neg_planted_unconsumed_safety_capabilities",
        "expected_exit": 1,
        "actual_exit": p1.returncode,
        "detected": hit1,
        "verdict": "pass" if (p1.returncode == 1 and hit1) else "fail",
    })

    # Planted negative 2: advertise unconsumed search.reranker_enabled in fixture README
    r_bad2 = td_path / "README_bad_rerank.md"
    r_bad2.write_text(readme_src + "\n```toml\n[search]\nreranker_enabled = true\n```\n")
    p2 = subprocess.run(["bash", str(gate_sh), "--json", "--readme", str(r_bad2)], capture_output=True, text=True)
    out2 = json.loads(p2.stdout)
    hit2 = any(v["unconsumed_inventory_key"] == "search.reranker_enabled" for v in out2.get("violations", []))
    results.append({
        "case_id": "neg_planted_unconsumed_search_reranker",
        "expected_exit": 1,
        "actual_exit": p2.returncode,
        "detected": hit2,
        "verdict": "pass" if (p2.returncode == 1 and hit2) else "fail",
    })

    # Planted negative 3: array-of-tables wildcard [[sync.targets]] default_direction
    r_bad3 = td_path / "README_bad_sync_dir.md"
    r_bad3.write_text(readme_src + "\n```toml\n[[sync.targets]]\nname = \"backup\"\ndefault_direction = \"pull\"\n```\n")
    p3 = subprocess.run(["bash", str(gate_sh), "--json", "--readme", str(r_bad3)], capture_output=True, text=True)
    out3 = json.loads(p3.stdout)
    hit3 = any(v["unconsumed_inventory_key"] == "sync.targets[].default_direction" for v in out3.get("violations", []))
    results.append({
        "case_id": "neg_planted_unconsumed_sync_array_table",
        "expected_exit": 1,
        "actual_exit": p3.returncode,
        "detected": hit3,
        "verdict": "pass" if (p3.returncode == 1 and hit3) else "fail",
    })

    # Planted negative 4: placeholder wildcard [patterns.pack_overrides.<pack>] extra
    r_bad4 = td_path / "README_bad_pack_extra.md"
    r_bad4.write_text(readme_src + "\n```toml\n[patterns.pack_overrides.core]\nextra = { threshold = 3 }\n```\n")
    p4 = subprocess.run(["bash", str(gate_sh), "--json", "--readme", str(r_bad4)], capture_output=True, text=True)
    out4 = json.loads(p4.stdout)
    hit4 = any(v["unconsumed_inventory_key"] == "patterns.pack_overrides.<pack>.extra" for v in out4.get("violations", []))
    results.append({
        "case_id": "neg_planted_unconsumed_pack_override_wildcard",
        "expected_exit": 1,
        "actual_exit": p4.returncode,
        "detected": hit4,
        "verdict": "pass" if (p4.returncode == 1 and hit4) else "fail",
    })

    # Planted negative 5: dotted inline key (e.g. daemon.socket_path under [search])
    r_bad5 = td_path / "README_bad_dotted.md"
    r_bad5.write_text(readme_src + "\n```toml\n[search]\ndaemon.socket_path = \"/tmp/custom.sock\"\n```\n")
    p5 = subprocess.run(["bash", str(gate_sh), "--json", "--readme", str(r_bad5)], capture_output=True, text=True)
    out5 = json.loads(p5.stdout)
    hit5 = any(v["unconsumed_inventory_key"] == "search.daemon.socket_path" for v in out5.get("violations", []))
    results.append({
        "case_id": "neg_planted_unconsumed_dotted_toml_key",
        "expected_exit": 1,
        "actual_exit": p5.returncode,
        "detected": hit5,
        "verdict": "pass" if (p5.returncode == 1 and hit5) else "fail",
    })

    # Planted negative 6: synthetic parsed_but_unconsumed key in fixture inventory + README
    inv_src = json.loads((root / "docs/attestations/doctrine/config-key-wiring-status.json").read_text(encoding="utf-8"))
    inv_bad = dict(inv_src)
    inv_bad["records"] = list(inv_src["records"]) + [{
        "key": "synthetic.dead_knob",
        "status": "parsed_but_unconsumed",
        "consumer": "none",
        "evidence": "planted negative fixture",
        "tracking_bead": "ft-mgy5t2.18",
        "validation": "planted negative",
    }]
    inv_bad_path = td_path / "inventory_synthetic_unconsumed.json"
    inv_bad_path.write_text(json.dumps(inv_bad, indent=2))
    r_bad6 = td_path / "README_bad_synthetic.md"
    r_bad6.write_text(readme_src + "\n```toml\n[synthetic]\ndead_knob = true\n```\n")
    p6 = subprocess.run(
        ["bash", str(gate_sh), "--json", "--readme", str(r_bad6), "--inventory", str(inv_bad_path)],
        capture_output=True,
        text=True,
    )
    out6 = json.loads(p6.stdout)
    hit6 = any(
        v["unconsumed_inventory_key"] == "synthetic.dead_knob"
        and v.get("inventory_status") == "parsed_but_unconsumed"
        for v in out6.get("violations", [])
    )
    results.append({
        "case_id": "neg_planted_synthetic_parsed_but_unconsumed",
        "expected_exit": 1,
        "actual_exit": p6.returncode,
        "detected": hit6,
        "verdict": "pass" if (p6.returncode == 1 and hit6) else "fail",
    })

# Positive 2: live inventory has 0 parsed_but_unconsumed keys remaining
results.append({
    "case_id": "pos_zero_parsed_but_unconsumed_remaining",
    "expected_exit": 0,
    "actual_exit": 0 if out.get("unconsumed_remaining") == 0 and out.get("keys_removed") == 16 and out.get("keys_wired", 0) >= 5 else 1,
    "keys_audited": out.get("keys_audited"),
    "keys_wired": out.get("keys_wired"),
    "keys_removed": out.get("keys_removed"),
    "unconsumed_remaining": out.get("unconsumed_remaining"),
    "verdict": "pass" if (out.get("unconsumed_remaining") == 0 and out.get("keys_removed") == 16 and out.get("keys_wired", 0) >= 5) else "fail",
})

# Positive 3: scripts/release-gates.sh --list includes "readme config wiring"
p_list = subprocess.run(["bash", str(root / "scripts/release-gates.sh"), "--list"], capture_output=True, text=True, check=True)
results.append({
    "case_id": "pos_release_gates_list_includes_readme_config_wiring",
    "expected_exit": 0,
    "actual_exit": 0 if "readme config wiring" in p_list.stdout else 1,
    "verdict": "pass" if "readme config wiring" in p_list.stdout else "fail",
})

all_ok = all(r["verdict"] == "pass" for r in results)
print(json.dumps({
    "schema_version": "frankenterm.test_receipt.v1",
    "bead_id": "ft-mgy5t2.18",
    "parent_bead": "ft-mgy5t2.17",
    "ok": all_ok,
    "verdict": "pass" if all_ok else "fail",
    "keys_audited": out.get("keys_audited"),
    "keys_wired": out.get("keys_wired"),
    "keys_removed": out.get("keys_removed"),
    "readme_keys_checked": out.get("readme_keys_checked"),
    "unconsumed_remaining": out.get("unconsumed_remaining"),
    "passed": sum(1 for r in results if r["verdict"] == "pass"),
    "failed": sum(1 for r in results if r["verdict"] != "pass"),
    "cases": results,
}, indent=2))
sys.exit(0 if all_ok else 1)
PY
