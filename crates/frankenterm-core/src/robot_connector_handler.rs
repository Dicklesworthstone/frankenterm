//! Handler for the `robot connector` family (ft-pohny).
//!
//! Wires [`PolicyEngine::run_connector_lifecycle_intent`] — the single gated
//! production boundary for connector lifecycle administration (graduated
//! kill-switch fail-closed, `op_counter` telemetry) — into a typed operator
//! surface. Contract: `docs/robot-contracts/connector.md`.
//!
//! The handler itself is storage-free: the CLI dispatch loads the persisted
//! managed-connector snapshot from the workspace DB's `config` KV table
//! (key [`CONNECTOR_LIFECYCLE_STATE_KEY`]), rehydrates the engine's manager
//! via [`ConnectorLifecycleManager::restore_connectors`], calls
//! [`handle_connector_action`], and persists the snapshot back after a
//! successful non-dry-run mutation. The state codec lives here
//! ([`decode_connector_state`] / [`encode_connector_state`]) so its
//! fail-closed semantics are unit-tested next to the handler.
//!
//! Destructive `uninstall` / `rollback` use
//! [`execute_destructive_connector_action`]: a reviewed, plan-bound allow-once
//! token is redeemed under the workspace effect fence, followed by one atomic
//! state-and-audit commit. The storage-free handler remains approval-blocked;
//! it cannot manufacture authority or bypass the persisted revision check.
//!
//! [`ConnectorLifecycleManager::restore_connectors`]: crate::connector_lifecycle::ConnectorLifecycleManager::restore_connectors

use serde::{Deserialize, Serialize};

use crate::connector_lifecycle::{LifecycleIntent, ManagedConnector};
use crate::connector_registry::ConnectorManifest;
use crate::policy::PolicyEngine;

/// `config`-KV key holding the persisted managed-connector snapshot.
pub const CONNECTOR_LIFECYCLE_STATE_KEY: &str = "connector_lifecycle_state_v1";

// =============================================================================
// Requests
// =============================================================================

/// Typed request for the connector family.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ConnectorAction {
    /// Read-only status of managed connectors (all, or one by id).
    Status { connector_id: Option<String> },
    /// Install a connector from a validated manifest.
    Install {
        manifest: Box<ConnectorManifest>,
        dry_run: bool,
    },
    /// Upgrade an installed connector to a new manifest.
    Update {
        connector_id: String,
        manifest: Box<ConnectorManifest>,
        dry_run: bool,
    },
    /// Administratively enable an installed connector.
    Enable { connector_id: String, dry_run: bool },
    /// Administratively disable an installed connector.
    Disable {
        connector_id: String,
        reason: String,
        dry_run: bool,
    },
    /// Restart an installed connector (restart-limit windows apply).
    Restart { connector_id: String, dry_run: bool },
    /// Uninstall (requires persisted, plan-bound approval).
    Uninstall { connector_id: String, dry_run: bool },
    /// Roll back to the previous manifest (requires persisted, plan-bound approval).
    Rollback { connector_id: String, dry_run: bool },
}

impl ConnectorAction {
    /// Operation name for envelopes/receipts.
    #[must_use]
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::Status { .. } => "status",
            Self::Install { .. } => "install",
            Self::Update { .. } => "update",
            Self::Enable { .. } => "enable",
            Self::Disable { .. } => "disable",
            Self::Restart { .. } => "restart",
            Self::Uninstall { .. } => "uninstall",
            Self::Rollback { .. } => "rollback",
        }
    }

    fn dry_run(&self) -> bool {
        match self {
            Self::Status { .. } => false,
            Self::Install { dry_run, .. }
            | Self::Update { dry_run, .. }
            | Self::Enable { dry_run, .. }
            | Self::Disable { dry_run, .. }
            | Self::Restart { dry_run, .. }
            | Self::Uninstall { dry_run, .. }
            | Self::Rollback { dry_run, .. } => *dry_run,
        }
    }

    fn is_destructive(&self) -> bool {
        matches!(self, Self::Uninstall { .. } | Self::Rollback { .. })
    }

    /// The connector id the action targets (install targets the manifest's
    /// package id).
    #[must_use]
    pub fn target_connector_id(&self) -> Option<&str> {
        match self {
            Self::Status { connector_id } => connector_id.as_deref(),
            Self::Install { manifest, .. } => Some(manifest.package_id.as_str()),
            Self::Update { connector_id, .. }
            | Self::Enable { connector_id, .. }
            | Self::Disable { connector_id, .. }
            | Self::Restart { connector_id, .. }
            | Self::Uninstall { connector_id, .. }
            | Self::Rollback { connector_id, .. } => Some(connector_id.as_str()),
        }
    }
}

// =============================================================================
// Responses
// =============================================================================

/// One managed connector in a `status` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorStatusEntry {
    pub connector_id: String,
    pub version: String,
    pub display_name: String,
    pub admin_state: String,
    pub runtime_phase: String,
    pub trust_level: String,
    pub installed_at_ms: u64,
    pub last_transition_at_ms: u64,
}

impl ConnectorStatusEntry {
    fn from_managed(mc: &ManagedConnector) -> Self {
        Self {
            connector_id: mc.connector_id.clone(),
            version: mc.version.clone(),
            display_name: mc.display_name.clone(),
            admin_state: mc.admin_state.as_str().to_string(),
            runtime_phase: mc.runtime_phase.as_str().to_string(),
            trust_level: mc.trust_level.to_string(),
            installed_at_ms: mc.installed_at_ms,
            last_transition_at_ms: mc.last_transition_at_ms,
        }
    }
}

/// `status` response data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorStatusData {
    pub connectors: Vec<ConnectorStatusEntry>,
    pub kill_switch_emergency: bool,
    pub op_counter: u64,
    /// Whether a persisted state blob was present when the CLI loaded.
    pub state_persisted: bool,
}

/// Non-dry-run mutation response data (mirrors `LifecycleResult`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorMutationData {
    pub connector_id: String,
    pub operation: String,
    pub dry_run: bool,
    pub success: bool,
    pub admin_state: String,
    pub runtime_phase: String,
    pub detail: String,
    pub at_ms: u64,
    /// Set to `true` by the CLI dispatch after the state snapshot is
    /// durably written back. `false` means the in-process mutation was NOT
    /// persisted (see the contract's `state_save_failed` retry semantics).
    pub persisted: bool,
}

/// Side-effect-free dry-run plan receipt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectorDryRunData {
    pub connector_id: String,
    pub operation: String,
    pub dry_run: bool,
    pub currently_installed: bool,
    pub current_admin_state: Option<String>,
    pub would_require_approval: bool,
    pub kill_switch_emergency: bool,
}

/// Successful outcomes of [`handle_connector_action`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConnectorActionOutcome {
    Status(ConnectorStatusData),
    DryRun(ConnectorDryRunData),
    Mutated(ConnectorMutationData),
}

// =============================================================================
// Errors
// =============================================================================

/// Typed errors for the connector family (`robot.connector.*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RobotConnectorError {
    /// Emergency kill switch active — all lifecycle mutations fail closed.
    KillSwitchActive,
    /// Target connector id is not in managed state.
    NotFound { connector_id: String },
    /// `install` on an id that is already installed.
    AlreadyInstalled {
        connector_id: String,
        version: String,
    },
    /// The lifecycle manager rejected the transition.
    LifecycleFailed { detail: String },
    /// Manifest failed structural validation.
    ManifestInvalid { detail: String },
    /// Destructive intent reached the storage-free handler without approval.
    RequireApproval {
        operation: String,
        connector_id: String,
    },
    /// Presented approval is absent, expired, spent, or bound to another plan.
    ApprovalInvalid,
    /// Approval issuance or redemption could not be confirmed.
    ApprovalUnavailable { detail: String },
    /// The workspace effect fence or request context could not admit the action.
    AdmissionUnavailable { detail: String },
    /// Persisted state blob present but unparseable — fail closed.
    StateLoadFailed { detail: String },
    /// Post-mutation state persistence failed.
    StateSaveFailed { detail: String },
}

impl RobotConnectorError {
    /// Stable machine error code (`robot.connector.*`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::KillSwitchActive => "robot.connector.kill_switch_active",
            Self::NotFound { .. } => "robot.connector.not_found",
            Self::AlreadyInstalled { .. } => "robot.connector.already_installed",
            Self::LifecycleFailed { .. } => "robot.connector.lifecycle_failed",
            Self::ManifestInvalid { .. } => "robot.connector.manifest_invalid",
            Self::RequireApproval { .. } => "robot.connector.require_approval",
            Self::ApprovalInvalid => "robot.connector.approval_invalid",
            Self::ApprovalUnavailable { .. } => "robot.connector.approval_unavailable",
            Self::AdmissionUnavailable { .. } => "robot.connector.admission_unavailable",
            Self::StateLoadFailed { .. } => "robot.connector.state_load_failed",
            Self::StateSaveFailed { .. } => "robot.connector.state_save_failed",
        }
    }

    /// Human-readable message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::KillSwitchActive => "connector lifecycle denied: kill switch active".to_string(),
            Self::NotFound { connector_id } => {
                format!("connector '{connector_id}' is not in managed state")
            }
            Self::AlreadyInstalled {
                connector_id,
                version,
            } => format!("connector '{connector_id}' is already installed (v{version})"),
            Self::LifecycleFailed { detail } => format!("lifecycle transition failed: {detail}"),
            Self::ManifestInvalid { detail } => format!("connector manifest invalid: {detail}"),
            Self::RequireApproval {
                operation,
                connector_id,
            } => format!(
                "destructive intent '{operation}' on '{connector_id}' requires a reviewed allow-once approval"
            ),
            Self::ApprovalInvalid => {
                "approval code is invalid, expired, already used, or bound to a different connector revision or action".to_string()
            }
            Self::ApprovalUnavailable { detail } => {
                format!("connector approval could not be confirmed: {detail}")
            }
            Self::AdmissionUnavailable { detail } => {
                format!("connector action could not acquire authority: {detail}")
            }
            Self::StateLoadFailed { detail } => format!(
                "persisted connector lifecycle state is unparseable (fail closed): {detail}"
            ),
            Self::StateSaveFailed { detail } => {
                format!("connector lifecycle state persistence failed: {detail}")
            }
        }
    }

    /// Operator hint, when one exists.
    #[must_use]
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::KillSwitchActive => Some(
                "An authorized operator must reset the kill switch before retrying lifecycle mutations.",
            ),
            Self::NotFound { .. } => {
                Some("Run 'ft robot connector status' to list managed connectors.")
            }
            Self::RequireApproval { .. } | Self::ApprovalInvalid => Some(
                "Run the exact uninstall or rollback command without --approval-code to review a fresh plan, then retry it with the issued --approval-code.",
            ),
            Self::StateLoadFailed { .. } => Some(
                "Inspect the 'connector_lifecycle_state_v1' row in the workspace DB's \
                 config table; restore it from backup rather than deleting it.",
            ),
            Self::StateSaveFailed { .. } => Some(
                "Inspect connector status before retrying. A redeemed approval remains spent; request a fresh reviewed plan if the intended change is still needed.",
            ),
            _ => None,
        }
    }
}

// =============================================================================
// State codec (config-KV blob)
// =============================================================================

/// Decode the persisted managed-connector snapshot.
///
/// A malformed blob fails closed ([`RobotConnectorError::StateLoadFailed`])
/// — silently starting empty would resurrect uninstalled/disabled
/// connectors and forget installed ones.
pub fn decode_connector_state(json: &str) -> Result<Vec<ManagedConnector>, RobotConnectorError> {
    let connectors: Vec<ManagedConnector> =
        serde_json::from_str(json).map_err(|err| RobotConnectorError::StateLoadFailed {
            detail: err.to_string(),
        })?;
    // Rehydration inserts into a map keyed by connector_id. Duplicate IDs
    // otherwise silently replace earlier records, potentially turning a
    // disabled connector back on depending on JSON array order.
    let mut seen = std::collections::HashSet::with_capacity(connectors.len());
    for connector in &connectors {
        if connector.connector_id.trim().is_empty() {
            return Err(RobotConnectorError::StateLoadFailed {
                detail: "persisted connector has an empty connector_id".to_string(),
            });
        }
        if !seen.insert(connector.connector_id.as_str()) {
            return Err(RobotConnectorError::StateLoadFailed {
                detail: format!(
                    "duplicate connector_id in persisted lifecycle state: {}",
                    connector.connector_id
                ),
            });
        }
    }
    Ok(connectors)
}

/// Encode the managed-connector snapshot for persistence.
pub fn encode_connector_state(
    connectors: &[ManagedConnector],
) -> Result<String, RobotConnectorError> {
    serde_json::to_string(connectors).map_err(|err| RobotConnectorError::StateSaveFailed {
        detail: err.to_string(),
    })
}

// =============================================================================
// Handler
// =============================================================================

/// Execute one connector-family action against a (rehydrated) engine.
///
/// Storage-free: callers load/persist the snapshot around this call. All
/// mutations route through [`PolicyEngine::run_connector_lifecycle_intent`];
/// the kill-switch and approval gates here are handler-level typed fronts
/// for the same fail-closed posture (the boundary's own kill-switch check
/// remains as defense in depth).
pub fn handle_connector_action(
    engine: &mut PolicyEngine,
    action: ConnectorAction,
    now_ms: u64,
) -> Result<ConnectorActionOutcome, RobotConnectorError> {
    handle_connector_action_inner(engine, action, now_ms, None)
}

// Only the persisted execution boundary can supply an approved plan. Keeping
// this entry point private prevents callers from replacing redemption with a
// boolean or a constructed receipt.
fn handle_connector_action_inner(
    engine: &mut PolicyEngine,
    action: ConnectorAction,
    now_ms: u64,
    approved: Option<&ConnectorApprovalPlan>,
) -> Result<ConnectorActionOutcome, RobotConnectorError> {
    let kill_switch_emergency = engine.quarantine_registry().kill_switch().is_emergency();

    // ── status: read-only ────────────────────────────────────────────────
    if let ConnectorAction::Status { connector_id } = &action {
        let manager = engine.lifecycle_manager();
        let connectors = match connector_id {
            Some(id) => {
                let mc = manager
                    .get(id)
                    .ok_or_else(|| RobotConnectorError::NotFound {
                        connector_id: id.clone(),
                    })?;
                vec![ConnectorStatusEntry::from_managed(mc)]
            }
            None => manager
                .managed_connectors()
                .iter()
                .map(ConnectorStatusEntry::from_managed)
                .collect(),
        };
        return Ok(ConnectorActionOutcome::Status(ConnectorStatusData {
            connectors,
            kill_switch_emergency,
            op_counter: manager.op_counter(),
            // Filled in by the CLI dispatch, which knows whether a blob
            // was present at load time.
            state_persisted: false,
        }));
    }

    let operation = action.op_name().to_string();
    let connector_id = action.target_connector_id().unwrap_or_default().to_string();

    // ── dry-run: side-effect-free plan receipt ───────────────────────────
    if action.dry_run() {
        let current = engine.lifecycle_manager().get(&connector_id);
        return Ok(ConnectorActionOutcome::DryRun(ConnectorDryRunData {
            connector_id,
            operation,
            dry_run: true,
            currently_installed: current.is_some(),
            current_admin_state: current.map(|mc| mc.admin_state.as_str().to_string()),
            would_require_approval: action.is_destructive(),
            kill_switch_emergency,
        }));
    }

    // ── approval gate: exact reviewed revision only ─────────────────────
    if action.is_destructive() {
        let Some(approved) = approved else {
            return Err(RobotConnectorError::RequireApproval {
                operation,
                connector_id,
            });
        };
        let current = engine
            .lifecycle_manager()
            .get(&connector_id)
            .ok_or_else(|| RobotConnectorError::NotFound {
                connector_id: connector_id.clone(),
            })?;
        if approved.operation != operation
            || approved.connector_id != connector_id
            || approved.revision_hash != connector_revision_hash(current)?
        {
            return Err(RobotConnectorError::ApprovalInvalid);
        }
    }

    // ── kill switch: typed fail-closed front ─────────────────────────────
    if engine
        .authorize_connector_lifecycle_kill_switch(&operation, &connector_id, now_ms)
        .is_err()
    {
        return Err(RobotConnectorError::KillSwitchActive);
    }

    // ── typed prechecks (read-only) ───────────────────────────────────────
    let intent = match action {
        ConnectorAction::Install { manifest, .. } => {
            if let Some(existing) = engine.lifecycle_manager().get(&manifest.package_id) {
                return Err(RobotConnectorError::AlreadyInstalled {
                    connector_id: manifest.package_id.clone(),
                    version: existing.version.clone(),
                });
            }
            manifest
                .validate()
                .map_err(|err| RobotConnectorError::ManifestInvalid {
                    detail: err.to_string(),
                })?;
            LifecycleIntent::Install {
                manifest: *manifest,
            }
        }
        ConnectorAction::Update {
            connector_id,
            manifest,
            ..
        } => {
            if engine.lifecycle_manager().get(&connector_id).is_none() {
                return Err(RobotConnectorError::NotFound { connector_id });
            }
            manifest
                .validate()
                .map_err(|err| RobotConnectorError::ManifestInvalid {
                    detail: err.to_string(),
                })?;
            LifecycleIntent::Update {
                connector_id,
                manifest: *manifest,
            }
        }
        ConnectorAction::Enable { connector_id, .. } => {
            if engine.lifecycle_manager().get(&connector_id).is_none() {
                return Err(RobotConnectorError::NotFound { connector_id });
            }
            LifecycleIntent::Enable { connector_id }
        }
        ConnectorAction::Disable {
            connector_id,
            reason,
            ..
        } => {
            if engine.lifecycle_manager().get(&connector_id).is_none() {
                return Err(RobotConnectorError::NotFound { connector_id });
            }
            LifecycleIntent::Disable {
                connector_id,
                reason,
            }
        }
        ConnectorAction::Restart { connector_id, .. } => {
            if engine.lifecycle_manager().get(&connector_id).is_none() {
                return Err(RobotConnectorError::NotFound { connector_id });
            }
            LifecycleIntent::Restart { connector_id }
        }
        ConnectorAction::Uninstall { connector_id, .. } => {
            LifecycleIntent::Uninstall { connector_id }
        }
        ConnectorAction::Rollback { connector_id, .. } => {
            LifecycleIntent::Rollback { connector_id }
        }
        ConnectorAction::Status { .. } => {
            // Status returns early above; retain a typed failure instead of
            // panicking if that dispatch contract changes.
            return Err(RobotConnectorError::LifecycleFailed {
                detail: "internal: action variant handled earlier in dispatch".to_string(),
            });
        }
    };

    // ── the gated production boundary ─────────────────────────────────────
    let result = engine
        .run_connector_lifecycle_intent(intent, now_ms)
        .map_err(|detail| RobotConnectorError::LifecycleFailed { detail })?;

    Ok(ConnectorActionOutcome::Mutated(ConnectorMutationData {
        connector_id: result.connector_id,
        operation: result.operation,
        dry_run: false,
        success: result.success,
        admin_state: result.admin_state.as_str().to_string(),
        runtime_phase: result.runtime_phase.as_str().to_string(),
        detail: result.detail,
        at_ms: result.at_ms,
        persisted: false,
    }))
}

// =============================================================================
// Persisted, plan-bound destructive administration
// =============================================================================

/// The exact installed revision an operator is being asked to change.
///
/// The revision digest covers the complete persisted connector record,
/// including its grants and rollback manifest. It does not claim to be a
/// binary checksum: the lifecycle inventory does not retain the current binary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectorApprovalPlan {
    pub schema_version: u32,
    pub connector_id: String,
    pub operation: String,
    pub current_version: String,
    pub target_version: Option<String>,
    pub current_capabilities: Vec<crate::connector_host_runtime::ConnectorCapability>,
    pub target_capabilities: Vec<crate::connector_host_runtime::ConnectorCapability>,
    pub revision_hash: String,
    pub plan_hash: String,
}

/// A request either produces a reviewable approval or commits one mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ConnectorApprovalOutcome {
    ApprovalRequired {
        plan: ConnectorApprovalPlan,
        approval: crate::policy::ApprovalRequest,
    },
    Applied {
        mutation: ConnectorMutationData,
    },
}

fn connector_canonical_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(fields) => {
            let sorted: std::collections::BTreeMap<_, _> = fields.into_iter().collect();
            serde_json::Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, value)| (key, connector_canonical_json(value)))
                    .collect(),
            )
        }
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(connector_canonical_json).collect())
        }
        value => value,
    }
}

fn connector_digest(value: serde_json::Value) -> Result<String, RobotConnectorError> {
    use sha2::{Digest, Sha256};

    let bytes = serde_json::to_vec(&connector_canonical_json(value)).map_err(|_| {
        RobotConnectorError::StateLoadFailed {
            detail: "connector approval revision could not be encoded".to_string(),
        }
    })?;
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
}

fn connector_revision_hash(connector: &ManagedConnector) -> Result<String, RobotConnectorError> {
    let value =
        serde_json::to_value(connector).map_err(|_| RobotConnectorError::StateLoadFailed {
            detail: "connector approval revision could not be encoded".to_string(),
        })?;
    connector_digest(serde_json::json!(["ft.connector.revision.v1", value]))
}

fn connector_approval_plan(
    engine: &PolicyEngine,
    action: &ConnectorAction,
    workspace_id: &str,
) -> Result<ConnectorApprovalPlan, RobotConnectorError> {
    if !action.is_destructive() || action.dry_run() {
        return Err(RobotConnectorError::LifecycleFailed {
            detail: "approval execution requires a non-dry uninstall or rollback".to_string(),
        });
    }
    let connector_id = action.target_connector_id().unwrap_or_default();
    let current = engine
        .lifecycle_manager()
        .get(connector_id)
        .ok_or_else(|| RobotConnectorError::NotFound {
            connector_id: connector_id.to_string(),
        })?;
    let (target_version, target_capabilities) =
        if matches!(action, ConnectorAction::Rollback { .. }) {
            let manifest = current.rollback_manifest.as_ref().ok_or_else(|| {
                RobotConnectorError::LifecycleFailed {
                    detail: "no retained rollback manifest is available".to_string(),
                }
            })?;
            if manifest.package_id != connector_id
                || current.previous_version.as_deref() != Some(manifest.version.as_str())
                || manifest.version == current.version
            {
                return Err(RobotConnectorError::StateLoadFailed {
                    detail: "rollback manifest does not match the retained previous version"
                        .to_string(),
                });
            }
            manifest
                .validate()
                .map_err(|error| RobotConnectorError::ManifestInvalid {
                    detail: error.to_string(),
                })?;
            (
                Some(manifest.version.clone()),
                manifest.required_capabilities.clone(),
            )
        } else {
            (None, Vec::new())
        };
    let revision_hash = connector_revision_hash(current)?;
    let plan_hash = connector_digest(serde_json::json!([
        "ft.connector.destructive-approval.v1",
        workspace_id,
        action.op_name(),
        connector_id,
        revision_hash,
    ]))?;
    Ok(ConnectorApprovalPlan {
        schema_version: 1,
        connector_id: connector_id.to_string(),
        operation: action.op_name().to_string(),
        current_version: current.version.clone(),
        target_version,
        current_capabilities: current.granted_capabilities.clone(),
        target_capabilities,
        revision_hash,
        plan_hash,
    })
}

fn connector_approval_input(plan: &ConnectorApprovalPlan) -> crate::policy::PolicyInput {
    use crate::policy::{ActionKind, ActorKind, PolicyInput, PolicySurface};

    // This is an approval identity, never a provider invocation or shell
    // command. The separate plan hash pins the exact revision, so changing
    // state invalidates an issued token even when the action identity matches.
    PolicyInput::new(ActionKind::ConnectorInvoke, ActorKind::Robot)
        .with_surface(PolicySurface::Connector)
        .with_text_summary(&format!(
            "{} connector {}",
            plan.operation, plan.connector_id
        ))
        .with_command_text(
            serde_json::json!([
                "ft.connector.lifecycle.v1",
                plan.operation,
                plan.connector_id
            ])
            .to_string(),
        )
}

fn persist_approved_connector_mutation(
    backend: &crate::storage_backend_trait::RusqliteBackend,
    expected_state: &str,
    next_state: &str,
    plan: &ConnectorApprovalPlan,
    now_ms: i64,
) -> Result<(), RobotConnectorError> {
    use crate::storage_backend_trait::{BackendError, StorageBackend, ToSqlValue};

    let context =
        serde_json::to_string(plan).map_err(|_| RobotConnectorError::StateSaveFailed {
            detail: "connector approval audit could not be encoded".to_string(),
        })?;
    backend
        .with_transaction(|tx| {
            let current = tx.query_row_typed(
                "SELECT value FROM config WHERE key = ?1",
                &[ToSqlValue::Text(CONNECTOR_LIFECYCLE_STATE_KEY)],
            )?;
            if current
                .as_ref()
                .is_none_or(|row| row.len() != 1 || row[0] != expected_state)
            {
                return Err(BackendError::Other(
                    "connector lifecycle changed after approval admission".to_string(),
                ));
            }
            tx.query_row_typed(
                "UPDATE config SET value = ?2, updated_at = ?3 WHERE key = ?1",
                &[
                    ToSqlValue::Text(CONNECTOR_LIFECYCLE_STATE_KEY),
                    ToSqlValue::Text(next_state),
                    ToSqlValue::Integer(now_ms),
                ],
            )?;
            tx.query_row_typed(
                "INSERT INTO audit_actions (ts, actor_kind, correlation_id, action_kind, policy_decision, decision_reason, rule_id, input_summary, decision_context, result)
                 VALUES (?1, 'robot', ?2, 'connector_lifecycle', 'allow', 'reviewed one-shot approval', 'approval.connector_lifecycle.once', 'Approved connector lifecycle mutation', ?3, 'success')",
                &[
                    ToSqlValue::Integer(now_ms),
                    ToSqlValue::Text(&plan.plan_hash),
                    ToSqlValue::Text(&context),
                ],
            )?;
            Ok(())
        })
        .map_err(|error| RobotConnectorError::StateSaveFailed {
            detail: error.to_string(),
        })
}

/// Issue or redeem a reviewed destructive connector action.
///
/// This is the only production entry point that can approve uninstall or
/// rollback. It holds the workspace effect fence across fresh inventory and
/// kill-switch reads, plan-bound one-shot redemption, lifecycle execution, and
/// the atomic state-and-audit commit. Missing approval returns a concrete plan
/// without changing the inventory. Failed persistence spends the token but
/// cannot publish a partial state/audit pair; callers must inspect status and
/// request a fresh approval instead of replaying a consumed code.
pub async fn execute_destructive_connector_action(
    cx: &crate::cx::Cx,
    storage: &crate::storage::StorageHandle,
    workspace_id: &str,
    safety: &crate::config::SafetyConfig,
    action: ConnectorAction,
    approval_code: Option<&str>,
) -> Result<ConnectorApprovalOutcome, RobotConnectorError> {
    use crate::approval::{ApprovalAuditContext, ApprovalStore};
    use crate::storage_backend_helpers::get_config_kv;
    use crate::storage_backend_trait::{OpenConfig, RusqliteBackend};

    cx.checkpoint()
        .map_err(|_| RobotConnectorError::AdmissionUnavailable {
            detail: "request cancelled".to_string(),
        })?;
    let path = std::path::Path::new(storage.db_path());
    let _fence = crate::policy_kill_switch_state::acquire_kill_switch_fence_within_with_cx(
        cx,
        path,
        crate::policy_kill_switch_state::KILL_SWITCH_FENCE_WAIT,
    )
    .await
    .map_err(|error| RobotConnectorError::AdmissionUnavailable {
        detail: error.detail().to_string(),
    })?;
    let backend = RusqliteBackend::open_path(
        path,
        &OpenConfig {
            wal_mode: false,
            ..OpenConfig::default()
        },
    )
    .map_err(|error| RobotConnectorError::StateLoadFailed {
        detail: error.to_string(),
    })?;
    let original = get_config_kv(&backend, CONNECTOR_LIFECYCLE_STATE_KEY)
        .map_err(|error| RobotConnectorError::StateLoadFailed {
            detail: error.to_string(),
        })?
        .unwrap_or_else(|| "[]".to_string());
    let connectors = decode_connector_state(&original)?;
    let mut engine = PolicyEngine::from_safety_config(safety);
    engine
        .lifecycle_manager_mut()
        .restore_connectors(connectors);
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| RobotConnectorError::AdmissionUnavailable {
            detail: "workspace approval time is unavailable".to_string(),
        })?;
    let now_ms = u64::try_from(elapsed.as_millis()).map_err(|_| {
        RobotConnectorError::AdmissionUnavailable {
            detail: "workspace approval time is out of range".to_string(),
        }
    })?;
    let audit_now_ms =
        i64::try_from(now_ms).map_err(|_| RobotConnectorError::AdmissionUnavailable {
            detail: "workspace approval time is out of database range".to_string(),
        })?;
    let _ = crate::policy_kill_switch_state::restore_kill_switch_from_backend(
        &mut engine,
        &backend,
        now_ms,
    );
    engine
        .authorize_connector_lifecycle_kill_switch(
            action.op_name(),
            action.target_connector_id().unwrap_or_default(),
            now_ms,
        )
        .map_err(|_| RobotConnectorError::KillSwitchActive)?;
    let plan = connector_approval_plan(&engine, &action, workspace_id)?;
    let input = connector_approval_input(&plan);
    let approvals = ApprovalStore::new(storage, safety.approval.clone(), workspace_id);

    let Some(code) = approval_code else {
        let mut approval = approvals
            .issue_for_plan_with_cx(
                cx,
                &input,
                &plan.plan_hash,
                Some(1),
                Some(format!(
                    "{} connector {} at version {}; target version: {}",
                    plan.operation,
                    plan.connector_id,
                    plan.current_version,
                    plan.target_version.as_deref().unwrap_or("removed"),
                )),
            )
            .await
            .map_err(|error| RobotConnectorError::ApprovalUnavailable {
                detail: error.to_string(),
            })?;
        approval.command = format!(
            "Retry the exact ft robot connector {} command with --approval-code {}",
            plan.operation, approval.allow_once_code,
        );
        return Ok(ConnectorApprovalOutcome::ApprovalRequired { plan, approval });
    };

    let context = ApprovalAuditContext::default().with_correlation_id(plan.plan_hash.clone());
    let token = approvals
        .consume_for_plan_with_context_with_cx(cx, code, &input, &plan.plan_hash, Some(context))
        .await
        .map_err(|error| RobotConnectorError::ApprovalUnavailable {
            detail: error.to_string(),
        })?;
    if token.is_none() {
        return Err(RobotConnectorError::ApprovalInvalid);
    }
    cx.checkpoint()
        .map_err(|_| RobotConnectorError::AdmissionUnavailable {
            detail: "request cancelled after approval redemption".to_string(),
        })?;
    let outcome = handle_connector_action_inner(&mut engine, action, now_ms, Some(&plan))?;
    let ConnectorActionOutcome::Mutated(mut mutation) = outcome else {
        return Err(RobotConnectorError::LifecycleFailed {
            detail: "approved destructive action did not produce a mutation".to_string(),
        });
    };
    let snapshot = encode_connector_state(&engine.lifecycle_manager().managed_connectors())?;
    persist_approved_connector_mutation(&backend, &original, &snapshot, &plan, audit_now_ms)?;
    mutation.persisted = true;
    Ok(ConnectorApprovalOutcome::Applied { mutation })
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connector_host_runtime::ConnectorCapability;
    use crate::connector_lifecycle::ConnectorLifecycleManager;
    use crate::policy_quarantine::KillSwitchLevel;

    fn test_manifest(package_id: &str) -> ConnectorManifest {
        ConnectorManifest {
            schema_version: 1,
            package_id: package_id.to_string(),
            version: "1.0.0".to_string(),
            display_name: "Test Connector".to_string(),
            description: "test".to_string(),
            author: "test".to_string(),
            min_ft_version: None,
            sha256_digest: "a".repeat(64),
            required_capabilities: vec![ConnectorCapability::Invoke],
            publisher_signature: Some("sig".to_string()),
            transparency_token: None,
            created_at_ms: 1000,
            metadata: std::collections::BTreeMap::new(),
        }
    }

    fn install(engine: &mut PolicyEngine, id: &str) {
        let outcome = handle_connector_action(
            engine,
            ConnectorAction::Install {
                manifest: Box::new(test_manifest(id)),
                dry_run: false,
            },
            1000,
        )
        .expect("install should succeed");
        assert!(
            matches!(outcome, ConnectorActionOutcome::Mutated(ref m) if m.success),
            "install outcome: {outcome:?}"
        );
    }

    fn run_approval_test(future: impl std::future::Future<Output = ()>) {
        use crate::runtime_async::CompatRuntime as _;

        crate::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .expect("approval test runtime")
            .block_on(future);
    }

    fn approval_backend(
        storage: &crate::storage::StorageHandle,
    ) -> crate::storage_backend_trait::RusqliteBackend {
        crate::storage_backend_trait::RusqliteBackend::open_path(
            std::path::Path::new(storage.db_path()),
            &crate::storage_backend_trait::OpenConfig {
                wal_mode: false,
                ..Default::default()
            },
        )
        .expect("approval fixture backend")
    }

    fn approval_state(storage: &crate::storage::StorageHandle) -> String {
        crate::storage_backend_helpers::get_config_kv(
            &approval_backend(storage),
            CONNECTOR_LIFECYCLE_STATE_KEY,
        )
        .expect("read fixture state")
        .expect("installed fixture state")
    }

    fn save_approval_state(
        storage: &crate::storage::StorageHandle,
        connectors: &[ManagedConnector],
    ) {
        crate::storage_backend_helpers::set_config_kv(
            &approval_backend(storage),
            CONNECTOR_LIFECYCLE_STATE_KEY,
            &encode_connector_state(connectors).expect("encode fixture state"),
            2_000,
        )
        .expect("persist fixture state");
    }

    async fn approval_fixture() -> (
        tempfile::TempDir,
        crate::storage::StorageHandle,
        crate::config::SafetyConfig,
    ) {
        let directory = tempfile::tempdir().expect("approval fixture directory");
        let path = directory.path().join("approval.db");
        let storage = crate::storage::StorageHandle::new(&path.to_string_lossy())
            .await
            .expect("approval fixture storage");
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        install(&mut engine, "github");
        let mut manifest = test_manifest("slack");
        manifest.version = "2.0.0".to_string();
        handle_connector_action(
            &mut engine,
            ConnectorAction::Update {
                connector_id: "slack".to_string(),
                manifest: Box::new(manifest),
                dry_run: false,
            },
            2_000,
        )
        .expect("fixture with rollback target");
        save_approval_state(&storage, &engine.lifecycle_manager().managed_connectors());
        (directory, storage, crate::config::Config::default().safety)
    }

    fn destructive_action(rollback: bool, connector_id: &str) -> ConnectorAction {
        if rollback {
            ConnectorAction::Rollback {
                connector_id: connector_id.to_string(),
                dry_run: false,
            }
        } else {
            ConnectorAction::Uninstall {
                connector_id: connector_id.to_string(),
                dry_run: false,
            }
        }
    }

    async fn issue_connector_review(
        storage: &crate::storage::StorageHandle,
        safety: &crate::config::SafetyConfig,
        action: ConnectorAction,
    ) -> (ConnectorApprovalPlan, crate::policy::ApprovalRequest) {
        let before = approval_state(storage);
        let result = execute_destructive_connector_action(
            &crate::cx::for_testing(),
            storage,
            "workspace-a",
            safety,
            action,
            None,
        )
        .await
        .expect("issue connector review");
        let ConnectorApprovalOutcome::ApprovalRequired { plan, approval } = result else {
            panic!("missing approval must return a review, never apply a mutation");
        };
        assert_eq!(approval_state(storage), before);
        assert!(approval.command.contains("--approval-code"));
        (plan, approval)
    }

    #[test]
    fn persisted_connector_uninstall_and_rollback_require_review_then_apply_once() {
        run_approval_test(async {
            for rollback in [false, true] {
                let (_directory, storage, safety) = approval_fixture().await;
                let action = destructive_action(rollback, "slack");
                let (plan, approval) =
                    issue_connector_review(&storage, &safety, action.clone()).await;
                assert_eq!(plan.current_version, "2.0.0");
                assert_eq!(plan.target_version.as_deref(), rollback.then_some("1.0.0"));
                let result = execute_destructive_connector_action(
                    &crate::cx::for_testing(),
                    &storage,
                    "workspace-a",
                    &safety,
                    action.clone(),
                    Some(&approval.allow_once_code),
                )
                .await
                .expect("approved connector mutation");
                assert!(matches!(
                    result,
                    ConnectorApprovalOutcome::Applied { mutation }
                        if mutation.success && mutation.persisted
                ));
                let saved = decode_connector_state(&approval_state(&storage)).unwrap();
                let target = saved
                    .iter()
                    .find(|connector| connector.connector_id == "slack");
                if rollback {
                    let target = target.expect("rollback preserves installation");
                    assert_eq!(target.version, "1.0.0");
                    assert!(target.rollback_manifest.is_none());
                } else {
                    assert!(target.is_none());
                }
                assert!(
                    saved
                        .iter()
                        .any(|connector| connector.connector_id == "github")
                );
                let after = approval_state(&storage);
                assert!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        "workspace-a",
                        &safety,
                        action,
                        Some(&approval.allow_once_code),
                    )
                    .await
                    .is_err(),
                    "a consumed approval cannot execute twice"
                );
                assert_eq!(approval_state(&storage), after);
                let audits = storage
                    .get_audit_actions(crate::storage::AuditQuery {
                        action_kind: Some("connector_lifecycle".to_string()),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert_eq!(audits.len(), 1);
                assert_eq!(audits[0].result, "success");
                assert_eq!(
                    audits[0].correlation_id.as_deref(),
                    Some(plan.plan_hash.as_str())
                );
                let all_audits = storage.get_audit_actions(Default::default()).await.unwrap();
                assert!(
                    !serde_json::to_string(&all_audits)
                        .unwrap()
                        .contains(&approval.allow_once_code),
                    "audit records must never contain the approval secret"
                );
                storage.shutdown().await.unwrap();
            }
        });
    }

    #[test]
    fn connector_approval_rejects_cross_workspace_action_and_target_without_mutation() {
        run_approval_test(async {
            let (_directory, storage, safety) = approval_fixture().await;
            let action = destructive_action(false, "slack");
            let (_, approval) = issue_connector_review(&storage, &safety, action.clone()).await;
            let before = approval_state(&storage);
            for (workspace, action) in [
                ("workspace-b", action.clone()),
                ("workspace-a", destructive_action(true, "slack")),
                ("workspace-a", destructive_action(false, "github")),
            ] {
                assert!(matches!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        workspace,
                        &safety,
                        action,
                        Some(&approval.allow_once_code),
                    )
                    .await,
                    Err(RobotConnectorError::ApprovalInvalid)
                ));
                assert_eq!(approval_state(&storage), before);
            }
            assert!(matches!(
                execute_destructive_connector_action(
                    &crate::cx::for_testing(),
                    &storage,
                    "workspace-a",
                    &safety,
                    action,
                    Some(&approval.allow_once_code),
                )
                .await,
                Ok(ConnectorApprovalOutcome::Applied { .. })
            ));
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn connector_approval_rejects_same_version_grant_or_rollback_manifest_drift() {
        run_approval_test(async {
            for rollback in [false, true] {
                let (_directory, storage, safety) = approval_fixture().await;
                let action = destructive_action(rollback, "slack");
                let (_, approval) = issue_connector_review(&storage, &safety, action.clone()).await;
                let mut records = decode_connector_state(&approval_state(&storage)).unwrap();
                let target = records
                    .iter_mut()
                    .find(|record| record.connector_id == "slack")
                    .unwrap();
                if rollback {
                    target
                        .rollback_manifest
                        .as_mut()
                        .unwrap()
                        .description
                        .push_str(" changed");
                } else {
                    target.granted_capabilities.clear();
                }
                // Neither version nor transition timestamp changes. The full
                // persisted revision, not just a version label, binds authority.
                save_approval_state(&storage, &records);
                let changed = approval_state(&storage);
                assert!(matches!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        "workspace-a",
                        &safety,
                        action,
                        Some(&approval.allow_once_code),
                    )
                    .await,
                    Err(RobotConnectorError::ApprovalInvalid)
                ));
                assert_eq!(approval_state(&storage), changed);
                storage.shutdown().await.unwrap();
            }
        });
    }

    #[test]
    fn connector_approval_rejects_invalid_expired_and_unbound_tokens() {
        use crate::storage_backend_trait::StorageBackend;

        run_approval_test(async {
            for case in ["invalid", "expired", "unbound"] {
                let (_directory, storage, safety) = approval_fixture().await;
                let action = destructive_action(false, "slack");
                let code = match case {
                    "expired" => {
                        let (_, approval) =
                            issue_connector_review(&storage, &safety, action.clone()).await;
                        approval_backend(&storage)
                            .execute("UPDATE approval_tokens SET expires_at = 0")
                            .unwrap();
                        approval.allow_once_code
                    }
                    "unbound" => {
                        let mut engine = PolicyEngine::from_safety_config(&safety);
                        engine.lifecycle_manager_mut().restore_connectors(
                            decode_connector_state(&approval_state(&storage)).unwrap(),
                        );
                        let plan =
                            connector_approval_plan(&engine, &action, "workspace-a").unwrap();
                        crate::approval::ApprovalStore::new(
                            &storage,
                            safety.approval.clone(),
                            "workspace-a",
                        )
                        .issue_with_cx(
                            &crate::cx::for_testing(),
                            &connector_approval_input(&plan),
                            None,
                        )
                        .await
                        .unwrap()
                        .allow_once_code
                    }
                    _ => "not-a-valid-code".to_string(),
                };
                let before = approval_state(&storage);
                assert!(matches!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        "workspace-a",
                        &safety,
                        action,
                        Some(&code),
                    )
                    .await,
                    Err(RobotConnectorError::ApprovalInvalid)
                ));
                assert_eq!(approval_state(&storage), before);
                storage.shutdown().await.unwrap();
            }
        });
    }

    #[test]
    fn connector_state_and_audit_commit_roll_back_together_and_spend_approval() {
        use crate::storage_backend_trait::StorageBackend;

        run_approval_test(async {
            for target in ["state", "audit"] {
                let (_directory, storage, safety) = approval_fixture().await;
                let action = destructive_action(false, "slack");
                let (_, approval) = issue_connector_review(&storage, &safety, action.clone()).await;
                let backend = approval_backend(&storage);
                let trigger = if target == "state" {
                    "CREATE TRIGGER reject_connector_commit BEFORE UPDATE ON config
                     WHEN NEW.key = 'connector_lifecycle_state_v1'
                     BEGIN SELECT RAISE(ABORT, 'injected connector state failure'); END"
                } else {
                    "CREATE TRIGGER reject_connector_commit BEFORE INSERT ON audit_actions
                     WHEN NEW.action_kind = 'connector_lifecycle'
                     BEGIN SELECT RAISE(ABORT, 'injected connector audit failure'); END"
                };
                backend.execute_batch(trigger).unwrap();
                let before = approval_state(&storage);
                assert!(matches!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        "workspace-a",
                        &safety,
                        action.clone(),
                        Some(&approval.allow_once_code),
                    )
                    .await,
                    Err(RobotConnectorError::StateSaveFailed { .. })
                ));
                assert_eq!(approval_state(&storage), before);
                assert_eq!(
                    backend
                        .query_scalar(
                            "SELECT COUNT(*) FROM audit_actions WHERE action_kind = 'connector_lifecycle'",
                        )
                        .unwrap()
                        .as_deref(),
                    Some("0")
                );
                assert_eq!(
                    backend
                        .query_scalar(
                            "SELECT COUNT(*) FROM approval_tokens WHERE used_at IS NOT NULL"
                        )
                        .unwrap()
                        .as_deref(),
                    Some("1")
                );
                backend
                    .execute_batch("DROP TRIGGER reject_connector_commit")
                    .unwrap();
                assert!(matches!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        "workspace-a",
                        &safety,
                        action,
                        Some(&approval.allow_once_code),
                    )
                    .await,
                    Err(RobotConnectorError::ApprovalInvalid)
                ));
                assert_eq!(approval_state(&storage), before);
                storage.shutdown().await.unwrap();
            }
        });
    }

    #[test]
    fn competing_connector_redemptions_commit_only_one_destructive_action() {
        use crate::storage_backend_trait::StorageBackend;

        run_approval_test(async {
            let (_directory, storage, safety) = approval_fixture().await;
            let action = destructive_action(false, "slack");
            let (_, approval) = issue_connector_review(&storage, &safety, action.clone()).await;
            let first_cx = crate::cx::for_testing();
            let second_cx = crate::cx::for_testing();
            let (first, second) = futures::join!(
                execute_destructive_connector_action(
                    &first_cx,
                    &storage,
                    "workspace-a",
                    &safety,
                    action.clone(),
                    Some(&approval.allow_once_code),
                ),
                execute_destructive_connector_action(
                    &second_cx,
                    &storage,
                    "workspace-a",
                    &safety,
                    action,
                    Some(&approval.allow_once_code),
                ),
            );
            assert_eq!(
                [&first, &second]
                    .into_iter()
                    .filter(|result| matches!(result, Ok(ConnectorApprovalOutcome::Applied { .. })))
                    .count(),
                1
            );
            assert!(first.is_err() || second.is_err());
            assert_eq!(
                approval_backend(&storage).query_scalar(
                    "SELECT COUNT(*) FROM audit_actions WHERE action_kind = 'connector_lifecycle'",
                ).unwrap().as_deref(),
                Some("1")
            );
            storage.shutdown().await.unwrap();
        });
    }

    #[test]
    fn connector_approval_storage_failures_never_apply_the_action() {
        use crate::storage_backend_trait::StorageBackend;

        run_approval_test(async {
            for phase in ["issue", "consume", "grant_audit"] {
                let (_directory, storage, safety) = approval_fixture().await;
                let action = destructive_action(false, "slack");
                let code = if phase == "issue" {
                    None
                } else {
                    let (_, approval) =
                        issue_connector_review(&storage, &safety, action.clone()).await;
                    Some(approval.allow_once_code)
                };
                let backend = approval_backend(&storage);
                let trigger = match phase {
                    "issue" => {
                        "CREATE TRIGGER reject_connector_approval BEFORE INSERT ON approval_tokens
                         BEGIN SELECT RAISE(ABORT, 'injected approval issue failure'); END"
                    }
                    "consume" => {
                        "CREATE TRIGGER reject_connector_approval BEFORE UPDATE ON approval_tokens
                         BEGIN SELECT RAISE(ABORT, 'injected approval consume failure'); END"
                    }
                    _ => {
                        "CREATE TRIGGER reject_connector_approval BEFORE INSERT ON audit_actions
                         BEGIN SELECT RAISE(ABORT, 'injected approval audit failure'); END"
                    }
                };
                backend.execute_batch(trigger).unwrap();
                let before = approval_state(&storage);
                assert!(matches!(
                    execute_destructive_connector_action(
                        &crate::cx::for_testing(),
                        &storage,
                        "workspace-a",
                        &safety,
                        action,
                        code.as_deref(),
                    )
                    .await,
                    Err(RobotConnectorError::ApprovalUnavailable { .. })
                ));
                assert_eq!(approval_state(&storage), before);
                assert_eq!(
                    backend
                        .query_scalar(
                            "SELECT COUNT(*) FROM audit_actions WHERE action_kind = 'connector_lifecycle'",
                        )
                        .unwrap()
                        .as_deref(),
                    Some("0")
                );
                backend
                    .execute_batch("DROP TRIGGER reject_connector_approval")
                    .unwrap();
                storage.shutdown().await.unwrap();
            }
        });
    }

    #[test]
    fn persisted_kill_switch_prevents_issuance_and_redemption_without_spending_token() {
        use crate::storage_backend_trait::StorageBackend;

        run_approval_test(async {
            for corrupt in [false, true] {
                let (_directory, storage, safety) = approval_fixture().await;
                let action = destructive_action(false, "slack");
                let (_, approval) = issue_connector_review(&storage, &safety, action.clone()).await;
                let switch = if corrupt {
                    "invalid kill switch state".to_string()
                } else {
                    let mut switch = crate::policy_quarantine::KillSwitch::disarmed();
                    switch.trip(KillSwitchLevel::EmergencyHalt, "operator", "test", 3_000);
                    crate::policy_kill_switch_state::encode_kill_switch_state(&switch).unwrap()
                };
                let backend = approval_backend(&storage);
                crate::storage_backend_helpers::set_config_kv(
                    &backend,
                    crate::policy_kill_switch_state::KILL_SWITCH_STATE_KEY,
                    &switch,
                    3_000,
                )
                .unwrap();
                let before = approval_state(&storage);
                for code in [None, Some(approval.allow_once_code.as_str())] {
                    assert!(matches!(
                        execute_destructive_connector_action(
                            &crate::cx::for_testing(),
                            &storage,
                            "workspace-a",
                            &safety,
                            action.clone(),
                            code,
                        )
                        .await,
                        Err(RobotConnectorError::KillSwitchActive)
                    ));
                    assert_eq!(approval_state(&storage), before);
                }
                assert_eq!(
                    backend
                        .query_scalar(
                            "SELECT COUNT(*) FROM approval_tokens WHERE used_at IS NOT NULL"
                        )
                        .unwrap()
                        .as_deref(),
                    Some("0")
                );
                assert_eq!(
                    backend
                        .query_scalar("SELECT COUNT(*) FROM approval_tokens")
                        .unwrap()
                        .as_deref(),
                    Some("1"),
                    "a closed kill switch must not issue another approval"
                );
                storage.shutdown().await.unwrap();
            }
        });
    }

    #[test]
    fn install_then_status_and_enable_disable_round_trip() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");

        let status = handle_connector_action(
            &mut engine,
            ConnectorAction::Status { connector_id: None },
            2000,
        )
        .expect("status");
        let ConnectorActionOutcome::Status(data) = status else {
            panic!("expected status data");
        };
        assert_eq!(data.connectors.len(), 1);
        assert_eq!(data.connectors[0].connector_id, "slack");
        assert_eq!(data.connectors[0].admin_state, "enabled");
        assert!(data.op_counter >= 1, "boundary must advance telemetry");

        let disabled = handle_connector_action(
            &mut engine,
            ConnectorAction::Disable {
                connector_id: "slack".to_string(),
                reason: "maintenance".to_string(),
                dry_run: false,
            },
            3000,
        )
        .expect("disable");
        assert!(
            matches!(disabled, ConnectorActionOutcome::Mutated(ref m) if m.admin_state == "disabled")
        );

        let enabled = handle_connector_action(
            &mut engine,
            ConnectorAction::Enable {
                connector_id: "slack".to_string(),
                dry_run: false,
            },
            4000,
        )
        .expect("enable");
        assert!(
            matches!(enabled, ConnectorActionOutcome::Mutated(ref m) if m.admin_state == "enabled")
        );
    }

    #[test]
    fn status_unknown_id_is_typed_not_found() {
        let mut engine = PolicyEngine::permissive();
        let err = handle_connector_action(
            &mut engine,
            ConnectorAction::Status {
                connector_id: Some("ghost".to_string()),
            },
            1000,
        )
        .expect_err("unknown id must be typed");
        assert_eq!(err.code(), "robot.connector.not_found");
    }

    #[test]
    fn dry_run_is_pure_and_flags_destructive_approval() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        let ops_before = engine.lifecycle_manager().op_counter();

        let receipt = handle_connector_action(
            &mut engine,
            ConnectorAction::Uninstall {
                connector_id: "slack".to_string(),
                dry_run: true,
            },
            2000,
        )
        .expect("dry-run uninstall receipt");
        let ConnectorActionOutcome::DryRun(data) = receipt else {
            panic!("expected dry-run receipt");
        };
        assert!(data.currently_installed);
        assert_eq!(data.current_admin_state.as_deref(), Some("enabled"));
        assert!(data.would_require_approval);

        // Purity: no manager mutation, no telemetry advance.
        assert_eq!(engine.lifecycle_manager().op_counter(), ops_before);
        assert!(engine.lifecycle_manager().get("slack").is_some());

        // Non-destructive dry-run does not require approval.
        let receipt = handle_connector_action(
            &mut engine,
            ConnectorAction::Enable {
                connector_id: "slack".to_string(),
                dry_run: true,
            },
            2000,
        )
        .expect("dry-run enable receipt");
        let ConnectorActionOutcome::DryRun(data) = receipt else {
            panic!("expected dry-run receipt");
        };
        assert!(!data.would_require_approval);
        assert_eq!(engine.lifecycle_manager().op_counter(), ops_before);
    }

    #[test]
    fn destructive_non_dry_run_requires_approval_without_touching_manager() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        let ops_before = engine.lifecycle_manager().op_counter();

        for action in [
            ConnectorAction::Uninstall {
                connector_id: "slack".to_string(),
                dry_run: false,
            },
            ConnectorAction::Rollback {
                connector_id: "slack".to_string(),
                dry_run: false,
            },
        ] {
            let err = handle_connector_action(&mut engine, action, 2000)
                .expect_err("destructive intents are approval-blocked");
            assert_eq!(err.code(), "robot.connector.require_approval");
        }
        assert_eq!(engine.lifecycle_manager().op_counter(), ops_before);
        assert!(engine.lifecycle_manager().get("slack").is_some());
    }

    #[test]
    fn kill_switch_fails_closed_with_typed_code() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        assert!(engine.quarantine_registry_mut().trip_kill_switch(
            KillSwitchLevel::EmergencyHalt,
            "test",
            "drill",
            5000,
        ));
        let ops_before = engine.lifecycle_manager().op_counter();

        let err = handle_connector_action(
            &mut engine,
            ConnectorAction::Disable {
                connector_id: "slack".to_string(),
                reason: "should not apply".to_string(),
                dry_run: false,
            },
            6000,
        )
        .expect_err("kill switch must fail closed");
        assert_eq!(err.code(), "robot.connector.kill_switch_active");
        assert_eq!(engine.lifecycle_manager().op_counter(), ops_before);
        assert_eq!(
            engine
                .lifecycle_manager()
                .get("slack")
                .map(|mc| mc.admin_state.as_str()),
            Some("enabled"),
            "denied intent must not perturb the manager"
        );

        // Dry-run receipts still render under the kill switch, flagged.
        let receipt = handle_connector_action(
            &mut engine,
            ConnectorAction::Enable {
                connector_id: "slack".to_string(),
                dry_run: true,
            },
            6000,
        )
        .expect("dry-run renders under kill switch");
        let ConnectorActionOutcome::DryRun(data) = receipt else {
            panic!("expected dry-run receipt");
        };
        assert!(data.kill_switch_emergency);
    }

    #[test]
    fn graduated_stop_lifecycle_handler_blocks_without_state_or_counter_changes() {
        for level in [KillSwitchLevel::HardStop, KillSwitchLevel::EmergencyHalt] {
            let mut engine = PolicyEngine::permissive();
            install(&mut engine, "slack");
            engine.trip_kill_switch(level, "operator", "drill", 2000);
            let before =
                encode_connector_state(&engine.lifecycle_manager().managed_connectors()).unwrap();
            let count = engine.lifecycle_manager().op_counter();
            let audit_before = engine.audit_chain().len();
            for action in [
                ConnectorAction::Install {
                    manifest: Box::new(test_manifest("github")),
                    dry_run: false,
                },
                ConnectorAction::Update {
                    connector_id: "slack".into(),
                    manifest: Box::new(test_manifest("slack")),
                    dry_run: false,
                },
                ConnectorAction::Enable {
                    connector_id: "slack".into(),
                    dry_run: false,
                },
                ConnectorAction::Restart {
                    connector_id: "slack".into(),
                    dry_run: false,
                },
                ConnectorAction::Disable {
                    connector_id: "slack".into(),
                    reason: "unapproved recovery".into(),
                    dry_run: false,
                },
            ] {
                let error = handle_connector_action(&mut engine, action, 3000)
                    .expect_err("stopped lifecycle mutation");
                assert_eq!(error.code(), "robot.connector.kill_switch_active");
                assert_eq!(engine.lifecycle_manager().op_counter(), count);
                assert_eq!(
                    encode_connector_state(&engine.lifecycle_manager().managed_connectors())
                        .unwrap(),
                    before
                );
            }
            assert_eq!(engine.audit_chain().len(), audit_before + 5);
            // The public lower-level production boundary must enforce the
            // identical gate even when the typed robot front is not involved.
            engine
                .run_connector_lifecycle_intent(
                    LifecycleIntent::Enable {
                        connector_id: "slack".into(),
                    },
                    3000,
                )
                .expect_err("direct boundary must deny too");
            assert_eq!(engine.lifecycle_manager().op_counter(), count);
            engine
                .quarantine_registry_mut()
                .reset_kill_switch("operator", 4000);
            let recovered = handle_connector_action(
                &mut engine,
                ConnectorAction::Disable {
                    connector_id: "slack".into(),
                    reason: "authorized recovery after reset".into(),
                    dry_run: false,
                },
                5000,
            )
            .expect("reset authorizes a fresh recovery action");
            assert!(
                matches!(recovered, ConnectorActionOutcome::Mutated(ref result) if result.success && result.admin_state == "disabled")
            );
            assert_eq!(engine.lifecycle_manager().op_counter(), count + 1);
        }
    }

    #[test]
    fn corrupt_persisted_switch_blocks_lifecycle_and_soft_stop_allows_admin_drain() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        let before =
            encode_connector_state(&engine.lifecycle_manager().managed_connectors()).unwrap();
        crate::policy_kill_switch_state::apply_persisted_kill_switch(
            &mut engine,
            Ok(Some("{broken".into())),
            2000,
        );
        assert!(matches!(
            handle_connector_action(
                &mut engine,
                ConnectorAction::Enable {
                    connector_id: "slack".into(),
                    dry_run: false
                },
                3000
            ),
            Err(RobotConnectorError::KillSwitchActive)
        ));
        assert_eq!(
            encode_connector_state(&engine.lifecycle_manager().managed_connectors()).unwrap(),
            before
        );
        engine
            .quarantine_registry_mut()
            .reset_kill_switch("operator", 4000);
        engine.trip_kill_switch(KillSwitchLevel::SoftStop, "operator", "drain", 4001);
        let outcome = handle_connector_action(
            &mut engine,
            ConnectorAction::Disable {
                connector_id: "slack".into(),
                reason: "drain".into(),
                dry_run: false,
            },
            5000,
        )
        .unwrap();
        assert!(
            matches!(outcome, ConnectorActionOutcome::Mutated(ref result) if result.success && result.admin_state == "disabled")
        );
    }

    #[test]
    fn install_duplicate_and_mutate_missing_are_typed() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");

        let err = handle_connector_action(
            &mut engine,
            ConnectorAction::Install {
                manifest: Box::new(test_manifest("slack")),
                dry_run: false,
            },
            2000,
        )
        .expect_err("duplicate install");
        assert_eq!(err.code(), "robot.connector.already_installed");

        let err = handle_connector_action(
            &mut engine,
            ConnectorAction::Enable {
                connector_id: "ghost".to_string(),
                dry_run: false,
            },
            2000,
        )
        .expect_err("enable on missing connector");
        assert_eq!(err.code(), "robot.connector.not_found");
    }

    #[test]
    fn state_codec_round_trip_and_rehydration() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        install(&mut engine, "github");

        let snapshot = engine.lifecycle_manager().managed_connectors();
        let json = encode_connector_state(&snapshot).expect("encode");
        let restored = decode_connector_state(&json).expect("decode");
        assert_eq!(restored, snapshot);

        // Rehydrate into a fresh manager: same state, no telemetry advance.
        let mut fresh = ConnectorLifecycleManager::new(Default::default());
        fresh.restore_connectors(restored);
        assert_eq!(fresh.count(), 2);
        assert_eq!(fresh.op_counter(), 0);
        assert_eq!(
            fresh.get("slack").map(|mc| mc.admin_state.as_str()),
            Some("enabled")
        );
    }

    #[test]
    fn duplicate_connector_records_fail_closed_instead_of_overwriting_disabled_state() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        let snapshot = engine.lifecycle_manager().managed_connectors();
        let enabled = snapshot[0].clone();
        let mut disabled = enabled.clone();
        disabled.admin_state = crate::connector_lifecycle::AdminState::Disabled;

        for records in [
            vec![disabled.clone(), enabled.clone()],
            vec![enabled.clone(), disabled.clone()],
        ] {
            let raw = serde_json::to_string(&records).unwrap();
            let err = decode_connector_state(&raw).expect_err("duplicate IDs must fail closed");
            assert_eq!(err.code(), "robot.connector.state_load_failed");
            assert!(err.message().contains("duplicate connector_id"));
        }
    }

    #[test]
    fn empty_connector_identity_fails_closed_before_rehydration() {
        let mut engine = PolicyEngine::permissive();
        install(&mut engine, "slack");
        let mut snapshot = engine.lifecycle_manager().managed_connectors();
        snapshot[0].connector_id = "  ".to_string();
        let raw = serde_json::to_string(&snapshot).unwrap();
        let err = decode_connector_state(&raw).expect_err("empty identity must fail closed");
        assert_eq!(err.code(), "robot.connector.state_load_failed");
    }

    #[test]
    fn corrupt_state_blob_fails_closed() {
        let err = decode_connector_state("{ not json ]").expect_err("corrupt blob");
        assert_eq!(err.code(), "robot.connector.state_load_failed");
    }
}
