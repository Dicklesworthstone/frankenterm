# Root & Local Workspace Clutter Cleanup Manifest (2026-11-20)

> **Rule 1 Enforcement (`AGENTS.md`):** NO FILE OR FOLDER LISTED IN THIS MANIFEST HAS BEEN DELETED.
> This document is an auditable, read-only inventory prepared under `ft-mgy5t2.25` (`[RC4.G106]`) so the repository owner can review exact paths, sizes, git-tracking status, and SHA-256 digests and grant explicit written authorization before any cleanup is performed.

**Baseline audit date:** 2026-11-20
**Mitigation already active without deleting files:** `.rchignore` excludes all large untracked artifact/recovery directories below from remote RCH sync (verified live on `hz3` / `ovh-b`: sync dropped from 4.5 GB / 42,496 files down to ~888 KB / 25 files).

---

## 1. Stale Untracked Root Debug Files (Zero Git-Tracked Files)

| Path | Kind | Size | Git-Tracked Files | SHA-256 | Why Stale / Provenance | Recommended Disposition |
|------|------|------|-------------------|---------|------------------------|-------------------------|
| `test_tail_utf8_panic` | file | 460K | 0 | `1858c438b1a4ee2c9374ab6d842784e6fe7d0b33be1245d7b75b39482c890b7a` | Stray compiled reproducer binary from earlier UTF-8 tailer debugging | Delete after owner sign-off |
| `librust_out.rlib` | file | 8.0K | 0 | `acc8d59dec79685b8282bce2df3a20fa77c74f0192e3de70b18956398e5272b9` | Stray bare `rustc` output artifact | Delete after owner sign-off |
| `.merge_file_OwJW1b` | file | 384K | 0 | `403ae2eb2241c8025c4c30f2926452f089465d9be06c770f6f5f28a7789e8c13` | Leftover git merge-driver temp file | Delete after owner sign-off |
| `0` | file | 0B | 0 | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` | Empty shell redirection typo file | Delete after owner sign-off |
| `1` | file | 0B | 0 | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` | Empty shell redirection typo file | Delete after owner sign-off |
| `ft-interactive-swarm-product-convergence-7xqz4.8.10.3.2` | file | 0B | 0 | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` | Empty accidental bead-ID filename in repo root | Delete after owner sign-off |
| `ubs_core.txt` | file | 8.0K | 0 | `2479c1ea2ec684d2459492c9e2e660fa2eefbba57f8dc0281d321a69e6939033` | Stale ad-hoc UBS scan text dump | Delete after owner sign-off |
| `ubs_out.txt` | file | 44K | 0 | `8e403a6fb730559f0ace96c72aad52ed0c70bfc1be6d7aac31f3201ad3f165c5` | Stale ad-hoc UBS scan text dump | Delete after owner sign-off |
| `.synccost-probe.bin` | file | 1.3M | 0 | `b8c25f24024fa7d27dc14c6b44aa8e3777bfd7c4e1bf75263d7dca6e5ad64824` | Synthetic sync-cost probe binary | Delete after owner sign-off |
| `crates/frankenterm/tests/tui_pty_smoke.rs.ru-aside` | file | 8.0K | 0 | (inspect before removal) | `ru` aside backup of test file | Verify diff against `tui_pty_smoke.rs`, then delete after owner sign-off |

---

## 2. Large Untracked Root Build / Run / Recovery Directories (~2.1 GB Total)

| Path | Kind | Size | Git-Tracked Files | Why Stale / Provenance | Recommended Disposition |
|------|------|------|-------------------|------------------------|-------------------------|
| `FrankenTerm.app` | dir | 92M | 0 | Stale macOS app bundle at version **0.3.0** (`CFBundleVersion: 20260601.201017`), 12 minor versions behind current `0.15.x` | Delete after owner sign-off |
| `dist-app` | dir | 94M | 0 | Local staging bundle directory (superseded by DSR builds) | Delete after owner sign-off |
| `dist-app-moonshots` | dir | 94M | 0 | Local experimental staging bundle directory | Delete after owner sign-off |
| `gui-throughput-runs` | dir | 642M | 0 | Historical local GUI throughput captures | Archive off-repo or delete after owner sign-off |
| `.doctor` | dir | 547M | 0 | Local `doctor_frankentui` / diagnostic captures | Delete after owner sign-off |
| `rp-contam.ru-aside` | dir | 6.3M | 0 | `ru` aside backup directory | Verify unneeded, then delete after owner sign-off |
| `.beads/recovery_20260618T021226Z` | dir | 70M | 0 | Historical beads SQLite recovery snapshot (June 2026) | Archive off-repo or delete after owner sign-off |
| `.beads/recovery_20260804T153913Z` | dir | 163M | 0 | Historical beads SQLite recovery snapshot (Aug 2026) | Archive off-repo or delete after owner sign-off |
| `.beads/recovery_20260805T185721Z` | dir | 76M | 0 | Historical beads SQLite recovery snapshot (Aug 2026) | Archive off-repo or delete after owner sign-off |
| `.beads/recovery_20260814T171530Z` | dir | 114M | 0 | Historical beads SQLite recovery snapshot (Aug 2026) | Archive off-repo or delete after owner sign-off |
| `.beads/recovery_20260817T141451Z` | dir | 104M | 0 | Historical beads SQLite recovery snapshot (Aug 2026) | Archive off-repo or delete after owner sign-off |
| `.beads/recovery_20260919T042920Z` | dir | 133M | 0 | Historical beads SQLite recovery snapshot (Sep 2026) | Archive off-repo or delete after owner sign-off |

---

## 3. Mixed Tracked + Untracked Directory (DO NOT Bulk-Delete!)

| Path | Kind | Size | Git-Tracked Files | Warning / Safe Handling |
|------|------|------|-------------------|-------------------------|
| `tests/e2e/artifacts` | dir | 1.3G | **18 tracked files** | **DO NOT delete `tests/e2e/artifacts` wholesale!** Only untracked run-output subdirectories inside it may be cleaned after explicit owner authorization, while keeping all 18 git-tracked files untouched. |

---

## 4. Explicit Owner Authorization Gate (`AGENTS.md` Rule 1)

- [ ] Owner reviewed exact paths, sizes, tracked-file counts, and SHA-256 digests above
- [ ] Owner explicitly authorized removal of selected Section 1 items (list exact paths)
- [ ] Owner explicitly authorized removal of selected Section 2 items (list exact paths)
- [ ] Zero files deleted prior to written authorization
