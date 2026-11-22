# Fleet Remediation Playbook (2026-11-20)

> Companion operator runbook for **`ft-mgy5t2.11` (`[RC4.G100]`)** and
> `scripts/fleet-proof-preflight.sh` -> `docs/attestations/infrastructure/fleet-preflight.json`.
>
> **Safety invariants (non-negotiable):**
> - Every command in `scripts/fleet-proof-preflight.sh` is strictly **read-only**.
> - **NEVER** run `am service restart`, `am service stop`, `am doctor fix`, or kill any `am` / `mcp-agent-mail` process on any host.
> - **NEVER** inspect, trigger, or fall back to GitHub Actions (Rule 0.1: DSR-only).
> - **NEVER** count local Cargo output as proof when RCH fails closed.
> - **NEVER** run destructive `rm -rf` sweeps without explicit dry-run verification (`rch gc --dry-run`, `sbh status`, `df -h`).

---

## 1. Live Baseline Snapshot (`docs/attestations/infrastructure/fleet-preflight.json`)

Captured via `scripts/fleet-proof-preflight.sh --json --write-artifact docs/attestations/infrastructure/fleet-preflight.json` at `2026-11-21T01:52:58Z`:

| Dimension | Live Reading | Gate Target | Status |
|---|---|---|---|
| `release_ready` | `false` | `true` | BLOCKED |
| `target_class_ready` (`trj`) | `false` (`trj_topology_error: true`) | `true` (`0 failed` in `rch doctor`, `>= 40 GiB` free on `/scratch`) | BLOCKED |
| `rch_success_pct` (last 100 builds) | `23%` | `>= 85%` | BLOCKED |
| Healthy `darwin/arm64` DSR hosts | `mmax`, `mmini` (2) | `>= 1` | OK |
| Healthy `linux/amd64` DSR hosts | `hz2`, `hz3`, `ts2`, `vmi114`, `vmi115`, `vmi122` (6) | `>= 1` | OK |
| Healthy `linux/arm64` DSR hosts | none (0) | `>= 1` | MISSING |
| Healthy `windows/amd64` DSR hosts | none (`wlap`, `wsurf` both error) | `>= 1` | MISSING |
| Critical RCH worker disk alerts (`< 10 GiB`) | `mminiold` (`1.73 GiB`), `hz1` (`1.09 GiB`) | `0` alerts (`>= 40 GiB` recommended) | CRITICAL |
| Unhealthy DSR hosts (7 total) | `csdw1030`, `hz3w1030`, `mminiold`, `trj`, `ts1`, `wlap`, `wsurf` | `0` required-platform outages | DEGRADED |

> **Already fixed in-repo (`0c132e297`):** `.rchignore` now excludes 24 non-Rust build/cache/recovery bloat trees (`apps/apple/*/.build`, `.beads/recovery_*`, `tests/e2e/artifacts`, `gui-throughput-runs/`, `dist-app*`, `FrankenTerm.app/`), cutting FrankenTerm RCH sync payload ~5,000x from `4.5 GB / 42,496 files / 3m18s` to `~828 KB / 3-30 files / 4-17s`.

---

## 2. Procedure A — Recover `trj` (64-Core Target-Class Host)

`trj` currently has two distinct blockers:
1. **`RCH_SOURCE_TOPOLOGY_INCOMPATIBLE`**: RCH detects canonical physical path `/Users/jemanuel/projects` vs alias `/dp` mapping to `/data/projects` (mismatch across local/remote canonical roots).
2. **`/scratch` disk pressure (~98% used)**: prevents large Cargo builds and target-class qualification.

### Step A1 — Inspect without mutating
```bash
# On local macOS control host (read-only):
rch doctor --json | jq '.checks[] | select(.status != "pass")'
ssh trj 'df -h / /scratch /data; ls -ld /dp /data /data/projects 2>&1; sbh status 2>&1 || true'
```

### Step A2 — Reclaim `/scratch` headroom safely (target `< 80%` used, `>= 40 GiB` free)
```bash
# Preview RCH cache garbage collection first (dry-run only):
rch gc --dry-run --workers trj

# Inspect largest stale target dirs in /scratch and /tmp on trj before touching anything:
ssh trj 'du -sh /scratch/* /tmp/ft-* /tmp/rch* 2>/dev/null | sort -hr | head -n 30'

# Run approved RCH cache GC and sbh pressure cleanup once dry-run looks clean:
rch gc --workers trj
ssh trj 'sbh status && df -h / /scratch'
```

### Step A3 — Reconcile canonical/alias topology on `trj`
Wait until active build owners on `trj` finish (`rch status --json | jq '.workers[] | select(.id=="trj")'`), then align the configured RCH worker root / project alias so `rch doctor` agrees on a single physical path:
```bash
# Verify current worker topology configuration (read-only):
rch workers list --json | jq '.[] | select(.id=="trj")'

# After reconciling the symlink or worker root mapping per local ~/.config/rch/workers.toml:
rch workers capabilities --refresh
rch doctor
```
**Done condition for Procedure A:** `rch doctor` reports `0 failed` (no `RCH_SOURCE_TOPOLOGY_INCOMPATIBLE`), `trj` has `>= 40 GiB` free on `/scratch`, and `dsr health trj` reports healthy.

---

## 3. Procedure B — Reclaim Disk Headroom (`>= 40 GiB` Free) on `hz1`, `mminiold`, `ts1`, `wsurf`

`hz1` (`1.09 GiB` free) and `mminiold` (`1.73 GiB` free) are below the 10 GiB RCH admission floor; `ts1` (97% full) and `wsurf` (<40 GiB free) fail DSR preflight.

### Step B1 — Inspect disk and active builds (read-only)
```bash
for host in hz1 mminiold ts1; do
    echo "=== $host ==="
    ssh -o ConnectTimeout=5 "$host" 'df -h / /tmp; sbh status 2>&1 | head -n 20 || true'
done
```

### Step B2 — Dry-run RCH GC, then apply safe cache reclamation
```bash
# Preview reclaimable remote Cargo target caches first:
rch gc --dry-run --workers hz1,mminiold

# Apply RCH GC (only cleans RCH-managed target caches; never touches source repos):
rch gc --workers hz1,mminiold

# Verify post-reclamation headroom:
rch status --json | jq '.workers[] | select(.id=="hz1" or .id=="mminiold") | {id, status, disk_free_gb: .disk_free_gb}'
```

### Step B3 — Reclaim `ts1` and `wsurf` DSR staging caches
```bash
# On ts1:
ssh ts1 'sbh status && du -sh /tmp/dsr* /tmp/ft-* ~/.cache 2>/dev/null | sort -hr | head -n 20'

# On wsurf (Windows host — inspect free space on C:\ and DSR staging dirs):
ssh wsurf 'powershell -NoProfile -Command "Get-PSDrive C | Select-Object Used,Free; Get-ChildItem $env:TEMP -ErrorAction SilentlyContinue | Sort-Object Length -Descending | Select-Object -First 15 Name,Length"'
```
Clear only verified DSR/Cargo temporary staging caches (never source checkouts or signing material) until each host has `>= 40 GiB` free.

---

## 4. Procedure C — Restore Required DSR Target Platforms (`windows/amd64` & `linux/arm64`)

### Step C1 — `windows/amd64` (`wlap`, `wsurf`)
```bash
dsr health wlap
dsr health wsurf
# Check Tailscale/SSH reachability for wlap:
tailscale status | grep -E 'wlap|wsurf' || true
ssh -o ConnectTimeout=5 wlap 'hostname' || echo "wlap unreachable — verify machine awake & sshd/Tailscale running"
```
Once at least one of `wlap` or `wsurf` is reachable with `>= 40 GiB` free and working MSVC/Rust toolchain:
```bash
dsr health all
```

### Step C2 — `linux/arm64` & Secondary `linux/amd64` Hosts (`csdw1030`, `hz3w1030`)
1. Confirm which DSR host owns the `linux/arm64` build lane (`dsr repos info frankenterm` and `~/.config/dsr/hosts.toml`).
2. Inspect `csdw1030` and `hz3w1030` health errors:
```bash
dsr health csdw1030
dsr health hz3w1030
dsr repos info frankenterm
```
3. Restore or configure at least one healthy `linux/arm64` DSR host (glibc `<= 2.35`, verified via `scripts/release/check-linux-abi-floor.sh`).

---

## 5. Procedure D — Verify Fleet Recovery & Close `ft-mgy5t2.11`

After completing Procedures A–C:
```bash
# 1. Re-run strictly read-only fleet preflight and refresh the checked-in attestation:
scripts/fleet-proof-preflight.sh --json --write-artifact docs/attestations/infrastructure/fleet-preflight.json

# 2. Verify all 6 preflight fixture + static safety tests pass:
bash tests/e2e/test_ft_mgy5t2_12_fleet_preflight.sh

# 3. Run a fresh strict remote RCH verification probe (zero local fallback):
RCH_REQUIRE_REMOTE=1 RCH_NO_SELF_HEALING=1 rch --no-self-healing exec -- \
  cargo check -p frankenterm-redactor --locked
```

**Closeout gate for `ft-mgy5t2.11`:**
- `docs/attestations/infrastructure/fleet-preflight.json` reports `"release_ready": true` and `"target_class_ready": true`,
- `"missing_platforms": []` (all 4 platforms `darwin/arm64`, `linux/amd64`, `linux/arm64`, `windows/amd64` have `>= 1` healthy DSR host),
- `"trj_topology_error": false` and `"disk_alerts": []`,
- `"rch_success_pct" >= 85` across fresh remote probes with zero local fallbacks counted as proof.
