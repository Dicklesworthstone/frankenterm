# Robot Family Contract: `connector`

**Bead:** `ft-pohny` (split from `ft-7h5da.5.11` W4 dead-wire closure).
**Status:** `status`, dry-run receipts for every intent, and all lifecycle
mutations are wired through `PolicyEngine::run_connector_lifecycle_intent`
(HardStop and EmergencyHalt fail closed; `op_counter` telemetry advances).
Non-dry-run `uninstall` / `rollback` require a reviewed, plan-bound allow-once
approval. The first call returns `robot.connector.require_approval` with the
concrete plan and approval request; an explicit retry with `--approval-code`
redeems it and commits the requested change. This implements the
`ft-pohny.cont.approval` continuation.

The mesh/dispatch half (`route_connector_operation_through_mesh`) is already
production-wired from the runtime outbound path. Lifecycle administration also
gates the durable FCP delivery session: every outbound attempt and inbound poll
refreshes the current managed state before contacting the provider.

## State persistence

`ConnectorLifecycleManager` state is process-local. The CLI is one-shot, so
managed-connector state persists in the workspace database's `config` KV
table (baseline schema; present in every DB) under key
`connector_lifecycle_state_v1` as a JSON array of `ManagedConnector` records.

- **Load:** missing key ⇒ genuinely fresh ⇒ empty manager. A present-but-
  unparseable value ⇒ `robot.connector.state_load_failed` and **all intents
  are refused** (fail closed — a corrupt state blob must not silently
  resurrect uninstalled/disabled connectors or forget installed ones).
- **Rehydrate:** `ConnectorLifecycleManager::restore_connectors` — persistence
  rehydration only; does not re-run trust gating (state was admitted when
  first installed) and does not advance `op_counter`.
- **Save:** after every successful non-dry-run mutation, the full snapshot is
  written back. Approved uninstall/rollback compare the loaded snapshot
  inside a transaction and commit the replacement together with a
  `connector_lifecycle` success audit row. A failed write returns
  `robot.connector.state_save_failed`; only confirmed success reports
  `persisted: true`. See the retry semantics below.
- **Concurrency:** mutations hold the workspace effect fence across
  load–execute–save. Provider attempts hold the same fence from fresh policy
  and lifecycle reads through authenticated receipt lookup. A successful
  disable cannot be overtaken by a provider attempt admitted from an older
  snapshot. `op_counter` is per-process telemetry and is not persisted.

## Live transport administration

Before a workspace has any lifecycle snapshot, explicit transport configuration
continues to define its connector routes. Once a snapshot exists, it is the
authoritative inventory: a configured connector missing from it, including an
empty inventory, is paused. Install every configured connector when adopting
managed lifecycle administration.

Provider discovery, invocation, and polling require an `enabled` connector,
install-eligible trust, and a current grant for the requested capability. Known
`failed` or `degraded` runtime phases pause attempts too. `stopped` and `starting`
may proceed to independent provider-health checks because install/enable/restart
record those phases before host readiness is established. Disabled, upgrading,
uninstalling, blocked, untrusted, and capability-revoked records never grant an
attempt. This applies to work admitted before the state change and to a watcher
restarted after it.

A pause preserves admitted outbox records and their identities and revisions;
enable or repaired authority permits later preflight. It does not resend an
already-dispatched or indeterminate invocation. Corrupt or duplicate lifecycle
records refuse transport, and a running session that has observed a lifecycle
snapshot refuses if it disappears. Already-ingested events remain durable;
disabling controls future provider requests, not deletion of captured history.

## Family overview

| Action | Idempotency | Failure semantics | Side effects |
|---|---|---|---|
| `status` | Idempotent | MustNotPartiallyMutate | (read-only) |
| `install` | Rejected on repeat (`AlreadyInstalled`) | MustNotPartiallyMutate | `config` KV state blob |
| `update` | Not idempotent (version transition) | MustNotPartiallyMutate | `config` KV state blob |
| `enable` | Idempotent-on-target-state via manager transition rules | MustNotPartiallyMutate | `config` KV state blob |
| `disable` | Idempotent-on-target-state via manager transition rules | MustNotPartiallyMutate | `config` KV state blob |
| `restart` | Not idempotent (restart-limit windows apply) | MustNotPartiallyMutate | `config` KV state blob |
| `uninstall` | One execution per reviewed approval | MustNotPartiallyMutate | Approval redemption; atomic inventory removal + audit |
| `rollback` | One execution per reviewed approval | MustNotPartiallyMutate | Approval redemption; atomic retained-version restore + audit |

Every mutating action with `dry_run: true` is side-effect-free: no manager
mutation, no `op_counter` advance, no state-blob write. The dry-run receipt
reports what the non-dry-run call *would* attempt plus
`would_require_approval` for the destructive pair.

## Request/response shapes

All actions return the standard robot envelope; `data` shapes below.

### `status`

Request: optional `connector_id`.

```json
{
  "connectors": [
    {
      "connector_id": "github-events-connector",
      "version": "1.2.3",
      "display_name": "GitHub Events",
      "admin_state": "enabled",
      "runtime_phase": "stopped",
      "trust_level": "…",
      "installed_at_ms": 1714560000000,
      "updated_at_ms": 1714560001000
    }
  ],
  "kill_switch_emergency": false,
  "op_counter": 4,
  "state_persisted": true
}
```

With `connector_id` set, an unknown id returns
`robot.connector.not_found` (typed error, not an empty list).

### Mutating intents (`install`/`update`/`enable`/`disable`/`restart`)

Non-dry-run success `data` mirrors `LifecycleResult`:

```json
{
  "connector_id": "github-events-connector",
  "operation": "enable",
  "dry_run": false,
  "success": true,
  "admin_state": "enabled",
  "runtime_phase": "stopped",
  "detail": "…manager detail line…",
  "at_ms": 1714560002000,
  "persisted": true
}
```

Dry-run receipt `data`:

```json
{
  "connector_id": "github-events-connector",
  "operation": "enable",
  "dry_run": true,
  "current_admin_state": "disabled",
  "currently_installed": true,
  "would_require_approval": false,
  "kill_switch_emergency": false
}
```

`install`/`update` take the manifest by `--manifest-file <path>` (JSON,
`ConnectorManifest` schema — validated by `ConnectorManifest::validate` plus
the manager's trust-policy gate on execution).

## Reviewed uninstall and rollback

Request a review of the current connector revision:

```bash
ft robot connector uninstall github-events-connector
ft robot connector rollback github-events-connector
```

Each command returns an error envelope with code
`robot.connector.require_approval` and `data: { "plan": ..., "approval": ... }`.
The plan includes `schema_version`, `connector_id`, `operation`,
`current_version`, `target_version` (null for uninstall),
`current_capabilities`, `target_capabilities`, `revision_hash`, and
`plan_hash`. Rollback requires a valid retained manifest that matches the
connector's previous version. Missing or inconsistent rollback metadata is
refused before issuing approval.

Review that change, then retry the same command with the returned
`approval.allow_once_code`:

```bash
ft robot connector uninstall github-events-connector --approval-code CODE
ft robot connector rollback github-events-connector --approval-code CODE
```

`--dry-run` remains side-effect-free and cannot be combined with
`--approval-code`. A review request creates an expiring approval token but
does not modify connector inventory. Providing a code authorizes only the
reviewed action; an invalid code never causes a replacement approval to be
issued automatically.

The existing `ApprovalStore` binds the token to the workspace, operation,
connector identity, and exact plan hash. The plan hash also binds the complete
persisted connector revision, including grants and the rollback manifest.
Changes to that revision invalidate the approval even when the version string
is unchanged. The revision is an inventory digest, not a claim to hash or
replace an installed executable: the current inventory does not retain the
current binary or a complete current manifest.

Redemption holds the workspace effect fence across fresh lifecycle and
kill-switch reads, one-shot token consumption, lifecycle execution, and the
state/audit transaction. Concurrent callers can commit at most once with a
given code. Wrong workspace/action/connector, expired, spent, unbound, or
stale-plan tokens are refused. A plan mismatch spends the token under the
existing approval-store contract; request a fresh review after a revision
change. Approval storage or grant-audit failures refuse the lifecycle change.

Success returns the same mutation receipt as other actions, with
`operation: "uninstall"` or `"rollback"` and `persisted: true`. Uninstall
removes the connector from the authoritative inventory, pausing subsequent
provider attempts. Rollback restores the retained version and capabilities
and clears its one-step rollback slot. The atomic audit row records the
reviewed plan and its hash; raw approval codes are never logged.

Core callers use `execute_destructive_connector_action` for this flow.
Calling the storage-free `handle_connector_action` with either destructive
intent still returns `robot.connector.require_approval`; it cannot bypass
redemption by constructing an approval receipt.

## Error codes

| Code | Meaning |
|---|---|
| `robot.connector.kill_switch_active` | HardStop or EmergencyHalt active; all lifecycle mutations fail closed (dry-run receipts still render) |
| `robot.connector.not_found` | `status`/intent target id not in managed state |
| `robot.connector.already_installed` | `install` on an existing id |
| `robot.connector.lifecycle_failed` | Manager rejected the transition (invalid transition, restart limit, trust gate, precondition) — `detail` carries the manager error |
| `robot.connector.manifest_invalid` | Manifest file unreadable/unparseable/failed validation |
| `robot.connector.require_approval` | Destructive action needs review; CLI data contains its plan and allow-once request |
| `robot.connector.approval_invalid` | Missing match, expired, spent, unbound, or wrong-scope/revision token |
| `robot.connector.approval_unavailable` | Approval issuance, redemption, or grant audit could not be confirmed; no lifecycle mutation |
| `robot.connector.admission_unavailable` | Request cancelled, time unavailable, or workspace effect fence unavailable |
| `robot.connector.state_load_failed` | Persisted state or retained rollback identity invalid — fail closed |
| `robot.connector.state_save_failed` | State/audit persistence could not be confirmed; inspect status before a fresh review |

## Retry semantics on `state_save_failed`

Inspect `ft robot connector status` before retrying any failed save.
For approved uninstall/rollback, state and the successful-mutation audit row
commit together, while approval consumption happens earlier and remains
spent if the mutation cannot commit. A failed state or audit statement rolls
back both writes. Request a fresh reviewed plan if the change is still needed;
never treat the consumed code as permission to retry blindly.

Other mutations retain their existing one-shot snapshot-save path. An
in-process transition alone is not a durable result; use current status to
decide which action remains necessary.

## Invariants (enforced by unit tests in `robot_connector_handler.rs`)

1. `status_is_read_only` — `status` never mutates manager, storage, or
   telemetry.
2. `dry_run_pure` — dry-run receipts never advance `op_counter`, never
   mutate the manager, never write state.
3. `kill_switch_fails_closed` — with HardStop or EmergencyHalt active, every
   non-dry-run intent returns `robot.connector.kill_switch_active` and the
   manager is not perturbed (boundary property inherited from
   `run_connector_lifecycle_intent`; re-asserted at the handler level).
4. `destructive_requires_approval` — the storage-free handler refuses
   non-dry-run `uninstall`/`rollback` without touching the manager. The
   persisted API issues a concrete review, then requires explicit redemption.
5. `state_round_trip` — snapshot → persist → rehydrate reproduces managed
   state (`restore_connectors` + `managed_connectors`).
6. `corrupt_state_fails_closed` — an unparseable blob refuses intents with
   `state_load_failed` rather than starting empty.

Real SQLite approval regressions cover successful uninstall and rollback,
unchanged inventory on missing approval, cross-workspace/action/target tokens,
same-version grant or rollback-manifest drift, expired/unbound tokens,
approval issuance/redemption/grant-audit failures, state or audit transaction
rollback with the token spent, concurrent replay, and persisted or corrupt
kill-switch refusal before issuance or consumption. CLI parsing tests cover
both approval flags and their dry-run conflict.

Transport regressions in `connector_host_runtime.rs` additionally cover live
disable/enable, restart with disabled state, missing identity, capability
revocation, corrupt/duplicate/disappeared authority, unchanged paused outbox
records, and the fence retained through actual loopback invocation and receipt
lookup.

## Substrate vs wired-pass scope

**This slice (shipped):**
- Contract doc (this file).
- `robot_connector_handler.rs` — typed actions, data envelopes, error codes,
  dry-run receipts, kill-switch + approval gating, unit invariants above.
- `ConnectorLifecycleManager::{managed_connectors, restore_connectors}`.
- `config`-KV persistence helpers + `StorageHandle` async wrappers.
- `RobotCommands::Connector` CLI dispatch in `crates/frankenterm/src/main.rs`.

**Wired-pass follow-ups:**
- Schema-DSL `connector_family_contract()` + conformance harness +
  state-space model per the full ft-hac7w pattern.
- Extend atomic state-and-audit transactions to the other lifecycle actions.
- MCP mirror (`wa.connector_*`).

## Cross-references

- `crate::policy::PolicyEngine::run_connector_lifecycle_intent` — the gated
  production boundary (kill-switch fail-closed, telemetry).
- `crate::connector_lifecycle` — manager, intents, transition rules.
- `crate::connector_registry::ConnectorManifest` — install/update payload.
- `docs/robot-contracts/profile.md` — the canonical family exemplar this
  contract follows.
- `ft-7h5da.5.11` — the W4 dead-wire audit that filed this split.
