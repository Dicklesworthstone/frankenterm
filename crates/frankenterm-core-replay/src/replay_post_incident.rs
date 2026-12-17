//! Post-incident feedback loop: visibly simulated dry-run AND opt-in operational
//! regression artifact pipeline.
//!
//! Bead: ft-og6q6.7.6 / ft-0kplz / GH #175
//!
//! Two distinct execution paths exist by design:
//!
//! 1. **Dry-run / simulated path ([`execute_pipeline`])**: validates input and
//!    returns a visibly simulated [`PipelineResult`] (`simulated: true`,
//!    `real_delivery: false`) without reading recordings, writing to the corpus,
//!    calling any tracker, or sending any notification.
//! 2. **Opt-in operational path ([`execute_operational_pipeline`])**: reads a
//!    real `.ftreplay` recording, sanitizes secrets and caller-supplied
//!    sensitive markers, minimizes the decision trace around failing rule(s),
//!    persists the sanitized artifact atomically into the corpus directory with
//!    a stable content-addressed identity, verifies replayability (including an
//!    optional `.ftoverride` counterfactual fix), registers it in the real
//!    [`ArtifactRegistry`] (`manifest.toml`), and invokes separately authorized
//!    tracker/notification adapters with durable retry checkpoints so downstream
//!    failures or interruptions never lose the usable artifact or create
//!    duplicate artifacts or issues on resume.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use frankenterm_core::lock::{AtomicWritePolicy, write_file_atomic_with_policy};
use frankenterm_core::redactor::Redactor;
use frankenterm_core_replay_types::replay_decision_graph::DecisionEvent;
use serde::{Deserialize, Serialize};

use crate::replay_artifact_registry::{
    ArtifactDetail, ArtifactManifest, ArtifactRegistry, ArtifactSensitivityTier,
    MAX_REPLAY_ARTIFACT_BYTES, sha256_bytes,
};
use crate::replay_cli::{CounterfactualDiffRunResult, DiffRunner, ReplayExitCode};
use crate::replay_counterfactual::{
    CounterfactualReplayOptions, OverridePackageLoader, parse_baseline_decision_stream,
};

// ── Constants ────────────────────────────────────────────────────────────────

pub const INCIDENT_CORPUS_VERSION: &str = "1";
pub const POST_INCIDENT_STATE_DIR: &str = ".post-incident-state";
pub const POST_INCIDENT_CORPUS_FILENAME: &str = "incident_corpus.json";
const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OVERRIDE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const REDACTION_PLACEHOLDER: &str = "[REDACTED]";

// ── Pipeline Step ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStep {
    HarvestArtifact,
    ValidateArtifact,
    RegisterArtifact,
    CreateBead,
    Notify,
}

impl PipelineStep {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HarvestArtifact => "harvest_artifact",
            Self::ValidateArtifact => "validate_artifact",
            Self::RegisterArtifact => "register_artifact",
            Self::CreateBead => "create_bead",
            Self::Notify => "notify",
        }
    }

    #[must_use]
    pub fn from_str_step(s: &str) -> Option<Self> {
        match s {
            "harvest_artifact" => Some(Self::HarvestArtifact),
            "validate_artifact" => Some(Self::ValidateArtifact),
            "register_artifact" => Some(Self::RegisterArtifact),
            "create_bead" => Some(Self::CreateBead),
            "notify" => Some(Self::Notify),
            _ => None,
        }
    }
}

pub const ALL_STEPS: [PipelineStep; 5] = [
    PipelineStep::HarvestArtifact,
    PipelineStep::ValidateArtifact,
    PipelineStep::RegisterArtifact,
    PipelineStep::CreateBead,
    PipelineStep::Notify,
];

// ── Pipeline Input ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostIncidentInput {
    pub incident_id: String,
    pub recording_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
}

/// Validate pipeline input.
pub fn validate_input(input: &PostIncidentInput) -> Result<(), String> {
    if input.incident_id.trim().is_empty() {
        return Err("incident_id is required".into());
    }
    if input.recording_path.trim().is_empty() {
        return Err("recording_path is required".into());
    }
    if !input.recording_path.ends_with(".ftreplay") {
        return Err(format!(
            "recording_path must end with .ftreplay, got: {}",
            input.recording_path
        ));
    }
    Ok(())
}

// ── Pipeline Step Result ─────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepResult {
    pub step: PipelineStep,
    pub success: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bead_id: Option<String>,
    pub duration_ms: u64,
}

// ── Pipeline Result ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineResult {
    pub incident_id: String,
    pub success: bool,
    pub steps: Vec<StepResult>,
    pub artifact_path: Option<String>,
    pub bead_id: Option<String>,
    pub total_duration_ms: u64,
    pub error: Option<String>,
    /// True when produced by the simulated dry-run path (`execute_pipeline`).
    #[serde(default)]
    pub simulated: bool,
    /// True only when an authorized external tracker or notification adapter
    /// returned an actual delivery/acceptance receipt.
    #[serde(default)]
    pub real_delivery: bool,
}

impl PipelineResult {
    /// Build from completed steps.
    #[must_use]
    pub fn from_steps(incident_id: String, steps: Vec<StepResult>) -> Self {
        let success = steps.iter().all(|s| s.success);
        let total_duration_ms = steps
            .iter()
            .fold(0u64, |total, step| total.saturating_add(step.duration_ms));
        let artifact_path = steps.iter().rev().find_map(|s| s.artifact_path.clone());
        let bead_id = steps.iter().rev().find_map(|s| s.bead_id.clone());
        let error = if success {
            None
        } else {
            steps.iter().find(|s| !s.success).map(|s| s.message.clone())
        };

        Self {
            incident_id,
            success,
            steps,
            artifact_path,
            bead_id,
            total_duration_ms,
            error,
            simulated: false,
            real_delivery: false,
        }
    }
}

// ── Simulated Pipeline Execution (Dry-Run Only) ──────────────────────────────

/// Execute post-incident pipeline in visibly simulated dry-run mode.
///
/// Performs NO filesystem, corpus, tracker, or network side effects and never
/// reports real delivery (`simulated == true`, `real_delivery == false`).
#[must_use]
pub fn execute_pipeline(input: &PostIncidentInput) -> PipelineResult {
    if let Err(err) = validate_input(input) {
        return PipelineResult {
            incident_id: input.incident_id.clone(),
            success: false,
            steps: vec![],
            artifact_path: None,
            bead_id: None,
            total_duration_ms: 0,
            error: Some(err),
            simulated: true,
            real_delivery: false,
        };
    }

    let artifact_path = format!(
        "evidence/incidents/{}/{}",
        input.incident_id,
        input
            .recording_path
            .rsplit('/')
            .next()
            .unwrap_or(&input.recording_path)
    );
    let bead_id = format!("incident-{}", input.incident_id);
    let notify_message = match input.webhook_url.as_deref() {
        Some(url) => format!("Simulated notification (dry-run, not delivered) for {url}"),
        None => "Notification skipped (dry-run): no webhook_url configured".to_string(),
    };

    let steps = vec![
        StepResult {
            step: PipelineStep::HarvestArtifact,
            success: true,
            message: format!("Simulated harvest (dry-run) from {}", input.recording_path),
            artifact_path: Some(artifact_path.clone()),
            bead_id: None,
            duration_ms: 100,
        },
        StepResult {
            step: PipelineStep::ValidateArtifact,
            success: true,
            message: "Simulated validation (dry-run): schema OK, integrity OK".into(),
            artifact_path: None,
            bead_id: None,
            duration_ms: 50,
        },
        StepResult {
            step: PipelineStep::RegisterArtifact,
            success: true,
            message: format!("Simulated registration (dry-run) at {artifact_path}"),
            artifact_path: Some(artifact_path.clone()),
            bead_id: None,
            duration_ms: 75,
        },
        StepResult {
            step: PipelineStep::CreateBead,
            success: true,
            message: format!("Simulated tracking item (dry-run, not created): {bead_id}"),
            artifact_path: None,
            bead_id: Some(bead_id),
            duration_ms: 50,
        },
        StepResult {
            step: PipelineStep::Notify,
            success: true,
            message: notify_message,
            artifact_path: None,
            bead_id: None,
            duration_ms: 25,
        },
    ];

    let mut result = PipelineResult::from_steps(input.incident_id.clone(), steps);
    result.simulated = true;
    result.real_delivery = false;
    result
}

// ── Operational Post-Incident Pipeline ───────────────────────────────────────

/// Authorization posture for an external integration (tracker or notifier).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum IntegrationAuthorization {
    /// External integration is disabled; adapter is never invoked and no real
    /// delivery is claimed.
    #[default]
    Disabled,
    /// Explicitly authorized by the caller to invoke the configured adapter.
    Authorized,
    /// Explicitly denied by policy; adapter is never invoked and the denial is
    /// surfaced visibly in receipts and step results.
    Denied { reason: String },
}

/// Separate opt-in authorization policies for tracker and notification work.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExternalIntegrationPolicy {
    #[serde(default)]
    pub tracker: IntegrationAuthorization,
    #[serde(default)]
    pub notifier: IntegrationAuthorization,
}

/// Sanitization rules applied before publishing any incident trace to the corpus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizationPolicy {
    /// Run FrankenTerm's built-in secret redactor across text fields.
    #[serde(default = "default_true")]
    pub redact_builtin_secrets: bool,
    /// Explicit sensitive fixture markers that must be scrubbed before
    /// publication (case-sensitive literal scrubbing + post-serialization scan).
    #[serde(default)]
    pub sensitive_markers: Vec<String>,
    /// Clear transient fields (`wall_clock_ms`, `replay_run_id`) so published
    /// artifacts have deterministic, reproducible content hashes.
    #[serde(default = "default_true")]
    pub scrub_transient_fields: bool,
}

fn default_true() -> bool {
    true
}

impl Default for SanitizationPolicy {
    fn default() -> Self {
        Self {
            redact_builtin_secrets: true,
            sensitive_markers: Vec::new(),
            scrub_transient_fields: true,
        }
    }
}

/// Trace minimization policy focusing the regression artifact on failing
/// decision(s) plus their causal chain and surrounding pane context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinimizationPolicy {
    /// Rule IDs implicated in the incident. When empty, all decisions are kept.
    #[serde(default)]
    pub failing_rule_ids: Vec<String>,
    /// Adjacent events before/after each kept decision on the same pane.
    #[serde(default = "default_context_window")]
    pub context_window: usize,
    /// Optional upper bound on retained decisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_events: Option<usize>,
}

fn default_context_window() -> usize {
    1
}

impl Default for MinimizationPolicy {
    fn default() -> Self {
        Self {
            failing_rule_ids: Vec::new(),
            context_window: default_context_window(),
            max_events: None,
        }
    }
}

/// Configuration for the opt-in operational post-incident pipeline.
#[derive(Debug, Clone)]
pub struct OperationalPipelineConfig {
    /// Corpus root holding `manifest.toml`, `incidents/`, and `.post-incident-state/`.
    pub corpus_dir: PathBuf,
    /// Sensitivity tier recorded in the artifact registry manifest.
    pub sensitivity_tier: ArtifactSensitivityTier,
    /// Redaction / marker scrubbing rules enforced before publication.
    pub sanitization: SanitizationPolicy,
    /// Trace minimization rules around failing decisions.
    pub minimization: MinimizationPolicy,
    /// Separate authorization policies for external tracker & notification work.
    pub integration_policy: ExternalIntegrationPolicy,
    /// Optional `.ftoverride` fix package verified against the persisted artifact.
    pub expected_override_path: Option<PathBuf>,
    /// Timestamp (Unix ms) used for manifest & checkpoint receipts.
    pub now_ms: u64,
    /// Optional deterministic stop point after a completed step (useful for
    /// interruption/resume verification without corrupting state).
    pub interrupt_after: Option<PipelineStep>,
}

impl OperationalPipelineConfig {
    #[must_use]
    pub fn new(corpus_dir: impl Into<PathBuf>, now_ms: u64) -> Self {
        Self {
            corpus_dir: corpus_dir.into(),
            sensitivity_tier: ArtifactSensitivityTier::T1,
            sanitization: SanitizationPolicy::default(),
            minimization: MinimizationPolicy::default(),
            integration_policy: ExternalIntegrationPolicy::default(),
            expected_override_path: None,
            now_ms,
            interrupt_after: None,
        }
    }
}

// ── External Tracker Adapter & Receipts ──────────────────────────────────────

/// Request handed to an authorized [`IncidentTrackerAdapter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerCreateRequest {
    pub incident_id: String,
    pub idempotency_key: String,
    pub artifact_rel_path: String,
    pub artifact_sha256: String,
    pub stable_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub event_count: usize,
}

/// Explicit outcome reported by a tracker integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TrackerOutcome {
    Created {
        issue_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_ref: Option<String>,
        idempotency_key: String,
    },
    AlreadyExists {
        issue_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_ref: Option<String>,
        idempotency_key: String,
    },
    Disabled {
        reason: String,
    },
    Denied {
        reason: String,
    },
    Failed {
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

/// Receipt recorded for tracker integration attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerReceipt {
    pub adapter: String,
    pub outcome: TrackerOutcome,
    pub recorded_at_ms: u64,
}

impl TrackerReceipt {
    #[must_use]
    pub fn issue_id(&self) -> Option<&str> {
        match &self.outcome {
            TrackerOutcome::Created { issue_id, .. }
            | TrackerOutcome::AlreadyExists { issue_id, .. } => Some(issue_id.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_accepted(&self) -> bool {
        matches!(
            self.outcome,
            TrackerOutcome::Created { .. } | TrackerOutcome::AlreadyExists { .. }
        )
    }

    #[must_use]
    pub fn is_real_delivery(&self) -> bool {
        self.is_accepted()
    }
}

/// Separately authorized tracker integration boundary.
pub trait IncidentTrackerAdapter: Send + Sync {
    fn adapter_name(&self) -> &'static str;
    fn create_or_reconcile(&self, request: &TrackerCreateRequest, now_ms: u64) -> TrackerReceipt;
}

/// No-op tracker adapter when integration is disabled.
#[derive(Debug, Default)]
pub struct DisabledTrackerAdapter;

impl IncidentTrackerAdapter for DisabledTrackerAdapter {
    fn adapter_name(&self) -> &'static str {
        "disabled"
    }

    fn create_or_reconcile(&self, _request: &TrackerCreateRequest, now_ms: u64) -> TrackerReceipt {
        TrackerReceipt {
            adapter: self.adapter_name().to_string(),
            outcome: TrackerOutcome::Disabled {
                reason: "tracker integration is disabled".to_string(),
            },
            recorded_at_ms: now_ms,
        }
    }
}

/// File-backed idempotent tracker ledger (deduplicates by `idempotency_key`
/// across retries and restarts).
#[derive(Debug, Clone)]
pub struct FileLedgerTrackerAdapter {
    pub ledger_path: PathBuf,
    pub issue_prefix: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileTrackerLedger {
    entries: BTreeMap<String, FileTrackerLedgerEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileTrackerLedgerEntry {
    issue_id: String,
    incident_id: String,
    artifact_rel_path: String,
    artifact_sha256: String,
    stable_identity: String,
    created_at_ms: u64,
}

impl FileLedgerTrackerAdapter {
    #[must_use]
    pub fn new(ledger_path: impl Into<PathBuf>) -> Self {
        Self {
            ledger_path: ledger_path.into(),
            issue_prefix: "ft-inc".to_string(),
        }
    }
}

impl IncidentTrackerAdapter for FileLedgerTrackerAdapter {
    fn adapter_name(&self) -> &'static str {
        "file_ledger"
    }

    fn create_or_reconcile(&self, request: &TrackerCreateRequest, now_ms: u64) -> TrackerReceipt {
        let mut ledger = if self.ledger_path.exists() {
            match read_file_bounded(&self.ledger_path, MAX_STATE_FILE_BYTES).and_then(|bytes| {
                serde_json::from_slice::<FileTrackerLedger>(&bytes)
                    .map_err(|e| format!("parse tracker ledger: {e}"))
            }) {
                Ok(existing) => existing,
                Err(reason) => {
                    return TrackerReceipt {
                        adapter: self.adapter_name().to_string(),
                        outcome: TrackerOutcome::Failed { reason },
                        recorded_at_ms: now_ms,
                    };
                }
            }
        } else {
            FileTrackerLedger::default()
        };

        if let Some(existing) = ledger.entries.get(&request.idempotency_key) {
            return TrackerReceipt {
                adapter: self.adapter_name().to_string(),
                outcome: TrackerOutcome::AlreadyExists {
                    issue_id: existing.issue_id.clone(),
                    external_ref: Some(self.ledger_path.display().to_string()),
                    idempotency_key: request.idempotency_key.clone(),
                },
                recorded_at_ms: now_ms,
            };
        }

        let short_hash = &request.artifact_sha256[..request.artifact_sha256.len().min(8)];
        let issue_id = format!(
            "{}-{}-{}",
            self.issue_prefix,
            sanitize_path_component(&request.incident_id),
            short_hash
        );
        ledger.entries.insert(
            request.idempotency_key.clone(),
            FileTrackerLedgerEntry {
                issue_id: issue_id.clone(),
                incident_id: request.incident_id.clone(),
                artifact_rel_path: request.artifact_rel_path.clone(),
                artifact_sha256: request.artifact_sha256.clone(),
                stable_identity: request.stable_identity.clone(),
                created_at_ms: now_ms,
            },
        );

        let serialized = match serde_json::to_vec_pretty(&ledger) {
            Ok(bytes) => bytes,
            Err(e) => {
                return TrackerReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: TrackerOutcome::Failed {
                        reason: format!("serialize tracker ledger: {e}"),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        if let Err(e) = persist_bytes_atomic(&self.ledger_path, &serialized, MAX_STATE_FILE_BYTES) {
            return TrackerReceipt {
                adapter: self.adapter_name().to_string(),
                outcome: TrackerOutcome::Failed {
                    reason: format!("persist tracker ledger: {e}"),
                },
                recorded_at_ms: now_ms,
            };
        }

        TrackerReceipt {
            adapter: self.adapter_name().to_string(),
            outcome: TrackerOutcome::Created {
                issue_id,
                external_ref: Some(self.ledger_path.display().to_string()),
                idempotency_key: request.idempotency_key.clone(),
            },
            recorded_at_ms: now_ms,
        }
    }
}

/// Authorized external command tracker adapter.
///
/// Writes [`TrackerCreateRequest`] as JSON to stdin and expects a JSON
/// [`TrackerOutcome`] on stdout. Unparseable output after exit 0 is reported
/// as [`TrackerOutcome::Unknown`] so callers never mistake ambiguous output
/// for confirmed acceptance.
#[derive(Debug, Clone)]
pub struct CommandTrackerAdapter {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl CommandTrackerAdapter {
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

impl IncidentTrackerAdapter for CommandTrackerAdapter {
    fn adapter_name(&self) -> &'static str {
        "command"
    }

    fn create_or_reconcile(&self, request: &TrackerCreateRequest, now_ms: u64) -> TrackerReceipt {
        let payload = match serde_json::to_vec(request) {
            Ok(bytes) => bytes,
            Err(e) => {
                return TrackerReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: TrackerOutcome::Failed {
                        reason: format!("serialize tracker request: {e}"),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        let mut child = match Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                return TrackerReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: TrackerOutcome::Failed {
                        reason: format!("spawn tracker command '{}': {e}", self.program.display()),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&payload);
        }

        let output = match child.wait_with_output() {
            Ok(output) => output,
            Err(e) => {
                return TrackerReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: TrackerOutcome::Unknown {
                        reason: format!("wait for tracker command: {e}"),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        if let Ok(outcome) = serde_json::from_str::<TrackerOutcome>(&stdout) {
            return TrackerReceipt {
                adapter: self.adapter_name().to_string(),
                outcome,
                recorded_at_ms: now_ms,
            };
        }

        let outcome = match output.status.code() {
            Some(0) => TrackerOutcome::Unknown {
                reason: format!("tracker exited 0 without structured receipt: {stdout}"),
            },
            Some(77) => TrackerOutcome::Denied {
                reason: if stderr.is_empty() {
                    "tracker command denied request (exit 77)".to_string()
                } else {
                    stderr
                },
            },
            code => TrackerOutcome::Failed {
                reason: format!(
                    "tracker command failed (exit {:?}): {}",
                    code,
                    if stderr.is_empty() { &stdout } else { &stderr }
                ),
            },
        };

        TrackerReceipt {
            adapter: self.adapter_name().to_string(),
            outcome,
            recorded_at_ms: now_ms,
        }
    }
}

// ── External Notification Adapter & Receipts ─────────────────────────────────

/// Request handed to an authorized [`IncidentNotifierAdapter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRequest {
    pub incident_id: String,
    pub idempotency_key: String,
    pub artifact_rel_path: String,
    pub stable_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    pub summary: String,
}

/// Explicit outcome reported by a notification adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NotificationOutcome {
    Delivered {
        destination: String,
        receipt_id: String,
    },
    Disabled {
        reason: String,
    },
    Denied {
        reason: String,
    },
    Failed {
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

/// Receipt recorded for notification attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationReceipt {
    pub adapter: String,
    pub outcome: NotificationOutcome,
    pub recorded_at_ms: u64,
}

impl NotificationReceipt {
    #[must_use]
    pub fn is_delivered(&self) -> bool {
        matches!(self.outcome, NotificationOutcome::Delivered { .. })
    }
}

/// Separately authorized notification boundary.
pub trait IncidentNotifierAdapter: Send + Sync {
    fn adapter_name(&self) -> &'static str;
    fn notify(&self, request: &NotificationRequest, now_ms: u64) -> NotificationReceipt;
}

/// No-op notifier adapter when integration is disabled.
#[derive(Debug, Default)]
pub struct DisabledNotifierAdapter;

impl IncidentNotifierAdapter for DisabledNotifierAdapter {
    fn adapter_name(&self) -> &'static str {
        "disabled"
    }

    fn notify(&self, _request: &NotificationRequest, now_ms: u64) -> NotificationReceipt {
        NotificationReceipt {
            adapter: self.adapter_name().to_string(),
            outcome: NotificationOutcome::Disabled {
                reason: "notification integration is disabled".to_string(),
            },
            recorded_at_ms: now_ms,
        }
    }
}

/// File-backed notification sink that appends structured JSON receipts and
/// deduplicates by `idempotency_key`.
#[derive(Debug, Clone)]
pub struct FileSinkNotifierAdapter {
    pub sink_path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileNotificationSink {
    deliveries: BTreeMap<String, FileNotificationRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileNotificationRecord {
    receipt_id: String,
    incident_id: String,
    artifact_rel_path: String,
    stable_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issue_id: Option<String>,
    summary: String,
    delivered_at_ms: u64,
}

impl FileSinkNotifierAdapter {
    #[must_use]
    pub fn new(sink_path: impl Into<PathBuf>) -> Self {
        Self {
            sink_path: sink_path.into(),
        }
    }
}

impl IncidentNotifierAdapter for FileSinkNotifierAdapter {
    fn adapter_name(&self) -> &'static str {
        "file_sink"
    }

    fn notify(&self, request: &NotificationRequest, now_ms: u64) -> NotificationReceipt {
        let mut sink = if self.sink_path.exists() {
            match read_file_bounded(&self.sink_path, MAX_STATE_FILE_BYTES).and_then(|bytes| {
                serde_json::from_slice::<FileNotificationSink>(&bytes)
                    .map_err(|e| format!("parse notification sink: {e}"))
            }) {
                Ok(existing) => existing,
                Err(reason) => {
                    return NotificationReceipt {
                        adapter: self.adapter_name().to_string(),
                        outcome: NotificationOutcome::Failed { reason },
                        recorded_at_ms: now_ms,
                    };
                }
            }
        } else {
            FileNotificationSink::default()
        };

        if let Some(existing) = sink.deliveries.get(&request.idempotency_key) {
            return NotificationReceipt {
                adapter: self.adapter_name().to_string(),
                outcome: NotificationOutcome::Delivered {
                    destination: self.sink_path.display().to_string(),
                    receipt_id: existing.receipt_id.clone(),
                },
                recorded_at_ms: now_ms,
            };
        }

        let receipt_id = format!(
            "notify-{}",
            &sha256_bytes(request.idempotency_key.as_bytes())[..12]
        );
        sink.deliveries.insert(
            request.idempotency_key.clone(),
            FileNotificationRecord {
                receipt_id: receipt_id.clone(),
                incident_id: request.incident_id.clone(),
                artifact_rel_path: request.artifact_rel_path.clone(),
                stable_identity: request.stable_identity.clone(),
                issue_id: request.issue_id.clone(),
                summary: request.summary.clone(),
                delivered_at_ms: now_ms,
            },
        );

        let serialized = match serde_json::to_vec_pretty(&sink) {
            Ok(bytes) => bytes,
            Err(e) => {
                return NotificationReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: NotificationOutcome::Failed {
                        reason: format!("serialize notification sink: {e}"),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        if let Err(e) = persist_bytes_atomic(&self.sink_path, &serialized, MAX_STATE_FILE_BYTES) {
            return NotificationReceipt {
                adapter: self.adapter_name().to_string(),
                outcome: NotificationOutcome::Failed {
                    reason: format!("persist notification sink: {e}"),
                },
                recorded_at_ms: now_ms,
            };
        }

        NotificationReceipt {
            adapter: self.adapter_name().to_string(),
            outcome: NotificationOutcome::Delivered {
                destination: self.sink_path.display().to_string(),
                receipt_id,
            },
            recorded_at_ms: now_ms,
        }
    }
}

/// Authorized external command notifier adapter.
///
/// Writes [`NotificationRequest`] as JSON to stdin and parses a JSON
/// [`NotificationOutcome`] from stdout; exit 0 with unparseable output maps to
/// [`NotificationOutcome::Unknown`], exit 77 maps to [`NotificationOutcome::Denied`],
/// other non-zero exit codes map to [`NotificationOutcome::Failed`].
#[derive(Debug, Clone)]
pub struct CommandNotifierAdapter {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl CommandNotifierAdapter {
    #[must_use]
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

impl IncidentNotifierAdapter for CommandNotifierAdapter {
    fn adapter_name(&self) -> &'static str {
        "command"
    }

    fn notify(&self, request: &NotificationRequest, now_ms: u64) -> NotificationReceipt {
        let payload = match serde_json::to_vec(request) {
            Ok(bytes) => bytes,
            Err(e) => {
                return NotificationReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: NotificationOutcome::Failed {
                        reason: format!("serialize notification request: {e}"),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        let mut child = match Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                return NotificationReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: NotificationOutcome::Failed {
                        reason: format!("spawn notifier command '{}': {e}", self.program.display()),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&payload);
        }

        let output = match child.wait_with_output() {
            Ok(output) => output,
            Err(e) => {
                return NotificationReceipt {
                    adapter: self.adapter_name().to_string(),
                    outcome: NotificationOutcome::Unknown {
                        reason: format!("wait for notifier command: {e}"),
                    },
                    recorded_at_ms: now_ms,
                };
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

        if let Ok(outcome) = serde_json::from_str::<NotificationOutcome>(&stdout) {
            return NotificationReceipt {
                adapter: self.adapter_name().to_string(),
                outcome,
                recorded_at_ms: now_ms,
            };
        }

        let outcome = match output.status.code() {
            Some(0) => NotificationOutcome::Unknown {
                reason: format!("notifier exited 0 without structured receipt: {stdout}"),
            },
            Some(77) => NotificationOutcome::Denied {
                reason: if stderr.is_empty() {
                    "notifier command denied request (exit 77)".to_string()
                } else {
                    stderr
                },
            },
            code => NotificationOutcome::Failed {
                reason: format!(
                    "notifier command failed (exit {:?}): {}",
                    code,
                    if stderr.is_empty() { &stdout } else { &stderr }
                ),
            },
        };

        NotificationReceipt {
            adapter: self.adapter_name().to_string(),
            outcome,
            recorded_at_ms: now_ms,
        }
    }
}

// ── Durable Checkpoint & Operational Result ──────────────────────────────────

/// Durable step-level state persisted under `<corpus_dir>/.post-incident-state/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostIncidentRunState {
    pub incident_id: String,
    pub source_path: String,
    pub source_sha256: String,
    pub artifact_rel_path: String,
    pub artifact_sha256: String,
    pub stable_identity: String,
    pub original_event_count: usize,
    pub minimized_event_count: usize,
    pub redactions_applied: usize,
    pub harvested: bool,
    pub validated: bool,
    pub registered: bool,
    pub tracker_idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracker_receipt: Option<TrackerReceipt>,
    pub notifier_idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_receipt: Option<NotificationReceipt>,
    pub updated_at_ms: u64,
}

/// Complete machine-readable result of [`execute_operational_pipeline`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationalPipelineResult {
    pub pipeline: PipelineResult,
    pub artifact_usable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_full_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_identity: Option<String>,
    pub original_event_count: usize,
    pub minimized_event_count: usize,
    pub redactions_applied: usize,
    pub resumed_from_checkpoint: bool,
    pub interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracker_receipt: Option<TrackerReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_receipt: Option<NotificationReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_verified: Option<bool>,
}

/// Result of replaying a registered corpus regression entry against a candidate
/// `.ftoverride` package.
pub struct CorpusRegressionReplayResult {
    pub detail: ArtifactDetail,
    pub baseline_events: Vec<DecisionEvent>,
    pub counterfactual: CounterfactualDiffRunResult,
}

/// Load the durable retry/checkpoint state for an incident if present.
pub fn load_run_state(
    corpus_dir: &Path,
    incident_id: &str,
) -> Result<Option<PostIncidentRunState>, String> {
    let path = checkpoint_path(corpus_dir, incident_id);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = read_file_bounded(&path, MAX_STATE_FILE_BYTES)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| format!("parse checkpoint '{}': {e}", path.display()))
}

/// Replay a registered corpus entry from disk against a `.ftoverride` fix
/// package, verifying registry integrity before replaying.
pub fn replay_corpus_entry_with_override(
    corpus_dir: &Path,
    artifact_rel_path: &str,
    override_path: &Path,
) -> Result<CorpusRegressionReplayResult, String> {
    let manifest_path = corpus_dir.join("manifest.toml");
    let manifest_bytes = read_file_bounded(&manifest_path, MAX_STATE_FILE_BYTES)?;
    let manifest_toml = String::from_utf8(manifest_bytes)
        .map_err(|e| format!("manifest is not valid UTF-8: {e}"))?;
    let manifest = ArtifactManifest::from_toml(&manifest_toml)?;
    let registry = ArtifactRegistry::new(manifest, corpus_dir.to_path_buf());
    let detail = registry.inspect(artifact_rel_path)?;
    if !detail.file_exists || !detail.integrity_ok {
        return Err(format!(
            "corpus artifact '{artifact_rel_path}' failed integrity check (exists={}, integrity_ok={})",
            detail.file_exists, detail.integrity_ok
        ));
    }

    let artifact_path = corpus_dir.join(&detail.entry.path);
    let artifact_bytes = read_file_bounded(&artifact_path, MAX_REPLAY_ARTIFACT_BYTES)?;
    let artifact_str = String::from_utf8(artifact_bytes)
        .map_err(|e| format!("artifact is not valid UTF-8: {e}"))?;
    let extracted = parse_baseline_decision_stream(&artifact_str, false)
        .map_err(|e| format!("parse corpus artifact: {e}"))?;

    let override_bytes = read_file_bounded(override_path, MAX_OVERRIDE_FILE_BYTES)?;
    let override_toml = String::from_utf8(override_bytes)
        .map_err(|e| format!("override package is not valid UTF-8: {e}"))?;
    let pkg = OverridePackageLoader::load(&override_toml)
        .map_err(|e| format!("invalid .ftoverride package: {e}"))?;

    let mut opts = CounterfactualReplayOptions::from_extracted(&extracted);
    opts.source_artifact = Some(artifact_path.display().to_string());
    let runner = DiffRunner::new();
    let counterfactual = runner
        .run_counterfactual(&extracted.decisions, &pkg, &opts)
        .map_err(|e| format!("counterfactual replay failed: {e}"))?;

    Ok(CorpusRegressionReplayResult {
        detail,
        baseline_events: extracted.decisions,
        counterfactual,
    })
}

/// Execute the opt-in operational post-incident pipeline.
///
/// Guarantees:
/// - Reads and parses the real `.ftreplay` recording.
/// - Scrubs built-in secrets and explicit sensitive fixture markers BEFORE
///   persisting anything to the corpus, failing closed if any marker survives.
/// - Minimizes the trace around configured failing rules while keeping causal
///   context intact.
/// - Persists the sanitized regression artifact atomically under `<corpus_dir>`
///   and registers it in `<corpus_dir>/manifest.toml` via [`ArtifactRegistry`].
/// - Persists step-level checkpoints after artifact harvest, validation,
///   registration, tracker acceptance, and notification so retries resume
///   idempotently without duplicate artifacts or duplicate tracker issues.
/// - Keeps denied, failed, and unknown tracker/notification outcomes visible
///   while preserving the usable corpus artifact and retry checkpoint.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn execute_operational_pipeline(
    input: &PostIncidentInput,
    config: &OperationalPipelineConfig,
    tracker: &dyn IncidentTrackerAdapter,
    notifier: &dyn IncidentNotifierAdapter,
) -> OperationalPipelineResult {
    let mut steps = Vec::new();
    let ckpt_path = checkpoint_path(&config.corpus_dir, &input.incident_id);

    if let Err(err) = validate_input(input) {
        let mut pipeline = PipelineResult {
            incident_id: input.incident_id.clone(),
            success: false,
            steps: vec![],
            artifact_path: None,
            bead_id: None,
            total_duration_ms: 0,
            error: Some(err),
            simulated: false,
            real_delivery: false,
        };
        pipeline.real_delivery = false;
        return OperationalPipelineResult {
            pipeline,
            artifact_usable: false,
            artifact_rel_path: None,
            artifact_full_path: None,
            artifact_sha256: None,
            stable_identity: None,
            original_event_count: 0,
            minimized_event_count: 0,
            redactions_applied: 0,
            resumed_from_checkpoint: false,
            interrupted: false,
            checkpoint_path: None,
            tracker_receipt: None,
            notification_receipt: None,
            override_verified: None,
        };
    }

    let existing_state = match load_run_state(&config.corpus_dir, &input.incident_id) {
        Ok(state) => state,
        Err(err) => {
            return operational_early_failure(
                &input.incident_id,
                PipelineStep::HarvestArtifact,
                err,
                None,
            );
        }
    };
    let resumed_from_checkpoint = existing_state.is_some();

    // ── Step 1: HarvestArtifact (sanitize + minimize + atomic persist) ──────
    let harvest_start = Instant::now();
    let mut state = match existing_state {
        Some(prev)
            if prev.harvested
                && verify_existing_artifact(
                    &config.corpus_dir.join(&prev.artifact_rel_path),
                    &prev.artifact_sha256,
                ) =>
        {
            steps.push(StepResult {
                step: PipelineStep::HarvestArtifact,
                success: true,
                message: format!(
                    "Reused persisted sanitized artifact {} (sha256={})",
                    prev.artifact_rel_path, prev.artifact_sha256
                ),
                artifact_path: Some(prev.artifact_rel_path.clone()),
                bead_id: None,
                duration_ms: elapsed_ms(harvest_start),
            });
            prev
        }
        _ => match harvest_sanitize_and_persist(input, config) {
            Ok(fresh_state) => {
                if let Err(err) = save_run_state(&ckpt_path, &fresh_state) {
                    return operational_early_failure(
                        &input.incident_id,
                        PipelineStep::HarvestArtifact,
                        err,
                        Some(&fresh_state),
                    );
                }
                steps.push(StepResult {
                    step: PipelineStep::HarvestArtifact,
                    success: true,
                    message: format!(
                        "Harvested and sanitized {} -> {} events ({} redactions) to {}",
                        fresh_state.original_event_count,
                        fresh_state.minimized_event_count,
                        fresh_state.redactions_applied,
                        fresh_state.artifact_rel_path
                    ),
                    artifact_path: Some(fresh_state.artifact_rel_path.clone()),
                    bead_id: None,
                    duration_ms: elapsed_ms(harvest_start),
                });
                fresh_state
            }
            Err(err) => {
                return operational_early_failure(
                    &input.incident_id,
                    PipelineStep::HarvestArtifact,
                    err,
                    None,
                );
            }
        },
    };

    if config.interrupt_after == Some(PipelineStep::HarvestArtifact) {
        return finalize_operational_result(
            input,
            config,
            &ckpt_path,
            steps,
            &state,
            resumed_from_checkpoint,
            true,
            None,
        );
    }

    // ── Step 2: ValidateArtifact (integrity + parseability + optional diff) ─
    let validate_start = Instant::now();
    let override_verified = match validate_persisted_artifact(config, &state) {
        Ok(override_check) => {
            state.validated = true;
            state.updated_at_ms = config.now_ms;
            if let Err(err) = save_run_state(&ckpt_path, &state) {
                steps.push(StepResult {
                    step: PipelineStep::ValidateArtifact,
                    success: false,
                    message: err,
                    artifact_path: Some(state.artifact_rel_path.clone()),
                    bead_id: None,
                    duration_ms: elapsed_ms(validate_start),
                });
                return finalize_operational_result(
                    input,
                    config,
                    &ckpt_path,
                    steps,
                    &state,
                    resumed_from_checkpoint,
                    false,
                    override_check,
                );
            }
            steps.push(StepResult {
                step: PipelineStep::ValidateArtifact,
                success: true,
                message: match override_check {
                    Some(true) => format!(
                        "Validated artifact {} (sha256={}, events={}, counterfactual override verified)",
                        state.artifact_rel_path, state.artifact_sha256, state.minimized_event_count
                    ),
                    Some(false) => format!(
                        "Validated artifact {} (sha256={}, events={}, override matched 0 changes)",
                        state.artifact_rel_path, state.artifact_sha256, state.minimized_event_count
                    ),
                    None => format!(
                        "Validated artifact {} (sha256={}, events={})",
                        state.artifact_rel_path, state.artifact_sha256, state.minimized_event_count
                    ),
                },
                artifact_path: Some(state.artifact_rel_path.clone()),
                bead_id: None,
                duration_ms: elapsed_ms(validate_start),
            });
            override_check
        }
        Err(err) => {
            steps.push(StepResult {
                step: PipelineStep::ValidateArtifact,
                success: false,
                message: err,
                artifact_path: Some(state.artifact_rel_path.clone()),
                bead_id: None,
                duration_ms: elapsed_ms(validate_start),
            });
            return finalize_operational_result(
                input,
                config,
                &ckpt_path,
                steps,
                &state,
                resumed_from_checkpoint,
                false,
                None,
            );
        }
    };

    if config.interrupt_after == Some(PipelineStep::ValidateArtifact) {
        return finalize_operational_result(
            input,
            config,
            &ckpt_path,
            steps,
            &state,
            resumed_from_checkpoint,
            true,
            override_verified,
        );
    }

    // ── Step 3: RegisterArtifact (idempotent ArtifactRegistry + corpus) ─────
    let register_start = Instant::now();
    match register_in_corpus(config, &state) {
        Ok(already_registered) => {
            state.registered = true;
            state.updated_at_ms = config.now_ms;
            if let Err(err) = save_run_state(&ckpt_path, &state) {
                steps.push(StepResult {
                    step: PipelineStep::RegisterArtifact,
                    success: false,
                    message: err,
                    artifact_path: Some(state.artifact_rel_path.clone()),
                    bead_id: None,
                    duration_ms: elapsed_ms(register_start),
                });
                return finalize_operational_result(
                    input,
                    config,
                    &ckpt_path,
                    steps,
                    &state,
                    resumed_from_checkpoint,
                    false,
                    override_verified,
                );
            }
            steps.push(StepResult {
                step: PipelineStep::RegisterArtifact,
                success: true,
                message: if already_registered {
                    format!(
                        "Artifact {} already registered in manifest.toml with matching sha256 ({})",
                        state.artifact_rel_path, state.stable_identity
                    )
                } else {
                    format!(
                        "Registered artifact {} in manifest.toml ({})",
                        state.artifact_rel_path, state.stable_identity
                    )
                },
                artifact_path: Some(state.artifact_rel_path.clone()),
                bead_id: None,
                duration_ms: elapsed_ms(register_start),
            });
        }
        Err(err) => {
            steps.push(StepResult {
                step: PipelineStep::RegisterArtifact,
                success: false,
                message: err,
                artifact_path: Some(state.artifact_rel_path.clone()),
                bead_id: None,
                duration_ms: elapsed_ms(register_start),
            });
            return finalize_operational_result(
                input,
                config,
                &ckpt_path,
                steps,
                &state,
                resumed_from_checkpoint,
                false,
                override_verified,
            );
        }
    }

    if config.interrupt_after == Some(PipelineStep::RegisterArtifact) {
        return finalize_operational_result(
            input,
            config,
            &ckpt_path,
            steps,
            &state,
            resumed_from_checkpoint,
            true,
            override_verified,
        );
    }

    // ── Step 4: CreateBead (separately authorized tracker adapter) ──────────
    let tracker_start = Instant::now();
    let tracker_receipt = if let Some(prior) = state
        .tracker_receipt
        .as_ref()
        .filter(|r| r.is_accepted())
        .cloned()
    {
        steps.push(StepResult {
            step: PipelineStep::CreateBead,
            success: true,
            message: format!(
                "Reused accepted tracker receipt {} (idempotency_key={})",
                prior.issue_id().unwrap_or("unknown"),
                state.tracker_idempotency_key
            ),
            artifact_path: None,
            bead_id: prior.issue_id().map(ToOwned::to_owned),
            duration_ms: elapsed_ms(tracker_start),
        });
        prior
    } else {
        let receipt = match &config.integration_policy.tracker {
            IntegrationAuthorization::Disabled => TrackerReceipt {
                adapter: "disabled".to_string(),
                outcome: TrackerOutcome::Disabled {
                    reason: "tracker integration disabled by policy".to_string(),
                },
                recorded_at_ms: config.now_ms,
            },
            IntegrationAuthorization::Denied { reason } => TrackerReceipt {
                adapter: tracker.adapter_name().to_string(),
                outcome: TrackerOutcome::Denied {
                    reason: reason.clone(),
                },
                recorded_at_ms: config.now_ms,
            },
            IntegrationAuthorization::Authorized => {
                let req = TrackerCreateRequest {
                    incident_id: input.incident_id.clone(),
                    idempotency_key: state.tracker_idempotency_key.clone(),
                    artifact_rel_path: state.artifact_rel_path.clone(),
                    artifact_sha256: state.artifact_sha256.clone(),
                    stable_identity: state.stable_identity.clone(),
                    severity: input.severity.clone(),
                    description: input.description.clone(),
                    event_count: state.minimized_event_count,
                };
                tracker.create_or_reconcile(&req, config.now_ms)
            }
        };

        let (step_ok, msg) = match &receipt.outcome {
            TrackerOutcome::Created { issue_id, .. } => (
                true,
                format!("Created tracking issue {issue_id} via {}", receipt.adapter),
            ),
            TrackerOutcome::AlreadyExists { issue_id, .. } => (
                true,
                format!(
                    "Reconciled existing tracking issue {issue_id} via {}",
                    receipt.adapter
                ),
            ),
            TrackerOutcome::Disabled { reason } => {
                (true, format!("Tracker disabled (not delivered): {reason}"))
            }
            TrackerOutcome::Denied { reason } => (false, format!("Tracker denied: {reason}")),
            TrackerOutcome::Failed { reason } => (false, format!("Tracker failed: {reason}")),
            TrackerOutcome::Unknown { reason } => {
                (false, format!("Tracker outcome unknown: {reason}"))
            }
        };

        state.tracker_receipt = Some(receipt.clone());
        state.updated_at_ms = config.now_ms;
        let _ = save_run_state(&ckpt_path, &state);
        if let Some(issue_id) = receipt.issue_id() {
            let _ = update_incident_corpus_file(
                &config.corpus_dir,
                &input.incident_id,
                &state.artifact_rel_path,
                Some(issue_id),
                config.now_ms,
            );
        }

        steps.push(StepResult {
            step: PipelineStep::CreateBead,
            success: step_ok,
            message: msg,
            artifact_path: None,
            bead_id: receipt.issue_id().map(ToOwned::to_owned),
            duration_ms: elapsed_ms(tracker_start),
        });
        receipt
    };

    if config.interrupt_after == Some(PipelineStep::CreateBead) {
        return finalize_operational_result(
            input,
            config,
            &ckpt_path,
            steps,
            &state,
            resumed_from_checkpoint,
            true,
            override_verified,
        );
    }

    // ── Step 5: Notify (separately authorized notification adapter) ─────────
    let notify_start = Instant::now();
    if let Some(prior) = state
        .notification_receipt
        .as_ref()
        .filter(|r| r.is_delivered())
        .cloned()
    {
        let receipt_label = match &prior.outcome {
            NotificationOutcome::Delivered {
                destination,
                receipt_id,
            } => format!("Reused confirmed notification {receipt_id} to {destination}"),
            _ => "Reused confirmed notification".to_string(),
        };
        steps.push(StepResult {
            step: PipelineStep::Notify,
            success: true,
            message: receipt_label,
            artifact_path: None,
            bead_id: None,
            duration_ms: elapsed_ms(notify_start),
        });
    } else {
        let receipt = match &config.integration_policy.notifier {
            IntegrationAuthorization::Disabled => NotificationReceipt {
                adapter: "disabled".to_string(),
                outcome: NotificationOutcome::Disabled {
                    reason: "notification integration disabled by policy".to_string(),
                },
                recorded_at_ms: config.now_ms,
            },
            IntegrationAuthorization::Denied { reason } => NotificationReceipt {
                adapter: notifier.adapter_name().to_string(),
                outcome: NotificationOutcome::Denied {
                    reason: reason.clone(),
                },
                recorded_at_ms: config.now_ms,
            },
            IntegrationAuthorization::Authorized => {
                let req = NotificationRequest {
                    incident_id: input.incident_id.clone(),
                    idempotency_key: state.notifier_idempotency_key.clone(),
                    artifact_rel_path: state.artifact_rel_path.clone(),
                    stable_identity: state.stable_identity.clone(),
                    issue_id: tracker_receipt.issue_id().map(ToOwned::to_owned),
                    webhook_url: input.webhook_url.clone(),
                    summary: format!(
                        "Regression artifact {} ({}) registered for incident {}",
                        state.artifact_rel_path, state.stable_identity, input.incident_id
                    ),
                };
                notifier.notify(&req, config.now_ms)
            }
        };

        let (step_ok, msg) = match &receipt.outcome {
            NotificationOutcome::Delivered {
                destination,
                receipt_id,
            } => (
                true,
                format!("Notification delivered ({receipt_id}) to {destination}"),
            ),
            NotificationOutcome::Disabled { reason } => (
                true,
                format!("Notification disabled (not delivered): {reason}"),
            ),
            NotificationOutcome::Denied { reason } => {
                (false, format!("Notification denied: {reason}"))
            }
            NotificationOutcome::Failed { reason } => {
                (false, format!("Notification failed: {reason}"))
            }
            NotificationOutcome::Unknown { reason } => {
                (false, format!("Notification outcome unknown: {reason}"))
            }
        };

        state.notification_receipt = Some(receipt);
        state.updated_at_ms = config.now_ms;
        let _ = save_run_state(&ckpt_path, &state);

        steps.push(StepResult {
            step: PipelineStep::Notify,
            success: step_ok,
            message: msg,
            artifact_path: None,
            bead_id: None,
            duration_ms: elapsed_ms(notify_start),
        });
    }

    finalize_operational_result(
        input,
        config,
        &ckpt_path,
        steps,
        &state,
        resumed_from_checkpoint,
        false,
        override_verified,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_operational_result(
    input: &PostIncidentInput,
    config: &OperationalPipelineConfig,
    ckpt_path: &Path,
    steps: Vec<StepResult>,
    state: &PostIncidentRunState,
    resumed_from_checkpoint: bool,
    interrupted: bool,
    override_verified: Option<bool>,
) -> OperationalPipelineResult {
    let mut pipeline = PipelineResult::from_steps(input.incident_id.clone(), steps);
    pipeline.simulated = false;
    let tracker_delivered = state
        .tracker_receipt
        .as_ref()
        .is_some_and(TrackerReceipt::is_real_delivery);
    let notifier_delivered = state
        .notification_receipt
        .as_ref()
        .is_some_and(NotificationReceipt::is_delivered);
    pipeline.real_delivery = tracker_delivered || notifier_delivered;
    if interrupted {
        pipeline.success = false;
        pipeline.error = Some(format!(
            "interrupted after {:?}; checkpoint preserved at {}",
            config.interrupt_after,
            ckpt_path.display()
        ));
    }

    let full_path = config.corpus_dir.join(&state.artifact_rel_path);
    let artifact_usable =
        state.harvested && verify_existing_artifact(&full_path, &state.artifact_sha256);

    OperationalPipelineResult {
        pipeline,
        artifact_usable,
        artifact_rel_path: Some(state.artifact_rel_path.clone()),
        artifact_full_path: Some(full_path.display().to_string()),
        artifact_sha256: Some(state.artifact_sha256.clone()),
        stable_identity: Some(state.stable_identity.clone()),
        original_event_count: state.original_event_count,
        minimized_event_count: state.minimized_event_count,
        redactions_applied: state.redactions_applied,
        resumed_from_checkpoint,
        interrupted,
        checkpoint_path: Some(ckpt_path.display().to_string()),
        tracker_receipt: state.tracker_receipt.clone(),
        notification_receipt: state.notification_receipt.clone(),
        override_verified,
    }
}

fn operational_early_failure(
    incident_id: &str,
    step: PipelineStep,
    message: String,
    state: Option<&PostIncidentRunState>,
) -> OperationalPipelineResult {
    let steps = vec![StepResult {
        step,
        success: false,
        message,
        artifact_path: state.map(|s| s.artifact_rel_path.clone()),
        bead_id: None,
        duration_ms: 0,
    }];
    let mut pipeline = PipelineResult::from_steps(incident_id.to_string(), steps);
    pipeline.simulated = false;
    pipeline.real_delivery = false;
    OperationalPipelineResult {
        pipeline,
        artifact_usable: false,
        artifact_rel_path: state.map(|s| s.artifact_rel_path.clone()),
        artifact_full_path: None,
        artifact_sha256: state.map(|s| s.artifact_sha256.clone()),
        stable_identity: state.map(|s| s.stable_identity.clone()),
        original_event_count: state.map_or(0, |s| s.original_event_count),
        minimized_event_count: state.map_or(0, |s| s.minimized_event_count),
        redactions_applied: state.map_or(0, |s| s.redactions_applied),
        resumed_from_checkpoint: false,
        interrupted: false,
        checkpoint_path: None,
        tracker_receipt: None,
        notification_receipt: None,
        override_verified: None,
    }
}

fn harvest_sanitize_and_persist(
    input: &PostIncidentInput,
    config: &OperationalPipelineConfig,
) -> Result<PostIncidentRunState, String> {
    let source_path = Path::new(&input.recording_path);
    let source_bytes = read_file_bounded(source_path, MAX_REPLAY_ARTIFACT_BYTES)?;
    let source_sha256 = sha256_bytes(&source_bytes);
    let raw = String::from_utf8(source_bytes).map_err(|e| {
        format!(
            "source recording '{}' is not valid UTF-8: {e}",
            input.recording_path
        )
    })?;

    let extracted = parse_baseline_decision_stream(&raw, false)
        .map_err(|e| format!("parse source recording '{}': {e}", input.recording_path))?;
    if extracted.decisions.is_empty() {
        return Err(format!(
            "source recording '{}' contains zero decision events",
            input.recording_path
        ));
    }
    let original_event_count = extracted.decisions.len();

    let minimized = minimize_decisions(&extracted.decisions, &config.minimization);
    if minimized.is_empty() {
        return Err(format!(
            "minimization matched zero decisions for failing_rule_ids={:?}",
            config.minimization.failing_rule_ids
        ));
    }

    let (sanitized, redactions_applied) = sanitize_decisions(&minimized, &config.sanitization);
    let artifact_bytes = serde_json::to_vec_pretty(&sanitized)
        .map_err(|e| format!("serialize sanitized regression artifact: {e}"))?;

    // Fail closed if any configured sensitive fixture marker survived redaction.
    let artifact_text = String::from_utf8_lossy(&artifact_bytes);
    for marker in &config.sanitization.sensitive_markers {
        if !marker.is_empty() && artifact_text.contains(marker.as_str()) {
            return Err(format!(
                "sanitization failed closed: sensitive marker remained in serialized artifact (len={})",
                marker.len()
            ));
        }
    }

    let artifact_sha256 = sha256_bytes(&artifact_bytes);
    let safe_id = sanitize_path_component(&input.incident_id);
    let artifact_rel_path = format!("incidents/{safe_id}-{}.ftreplay", &artifact_sha256[..16]);
    let artifact_full_path = config.corpus_dir.join(&artifact_rel_path);
    persist_bytes_atomic(
        &artifact_full_path,
        &artifact_bytes,
        MAX_REPLAY_ARTIFACT_BYTES,
    )?;

    let stable_identity = format!("incident:{safe_id}:{}", &artifact_sha256[..16]);
    let tracker_idempotency_key = format!("tracker:{stable_identity}");
    let notifier_idempotency_key = format!("notify:{stable_identity}");

    Ok(PostIncidentRunState {
        incident_id: input.incident_id.clone(),
        source_path: input.recording_path.clone(),
        source_sha256,
        artifact_rel_path,
        artifact_sha256,
        stable_identity,
        original_event_count,
        minimized_event_count: sanitized.len(),
        redactions_applied,
        harvested: true,
        validated: false,
        registered: false,
        tracker_idempotency_key,
        tracker_receipt: None,
        notifier_idempotency_key,
        notification_receipt: None,
        updated_at_ms: config.now_ms,
    })
}

fn validate_persisted_artifact(
    config: &OperationalPipelineConfig,
    state: &PostIncidentRunState,
) -> Result<Option<bool>, String> {
    let full_path = config.corpus_dir.join(&state.artifact_rel_path);
    let bytes = read_file_bounded(&full_path, MAX_REPLAY_ARTIFACT_BYTES)?;
    let actual_sha = sha256_bytes(&bytes);
    if actual_sha != state.artifact_sha256 {
        return Err(format!(
            "persisted artifact checksum mismatch: expected {}, got {actual_sha}",
            state.artifact_sha256
        ));
    }

    let text = String::from_utf8(bytes)
        .map_err(|e| format!("persisted artifact is not valid UTF-8: {e}"))?;
    for marker in &config.sanitization.sensitive_markers {
        if !marker.is_empty() && text.contains(marker.as_str()) {
            return Err("persisted artifact still contains a sensitive marker".to_string());
        }
    }

    let extracted = parse_baseline_decision_stream(&text, false)
        .map_err(|e| format!("persisted artifact failed replay parse: {e}"))?;
    if extracted.decisions.is_empty() {
        return Err("persisted artifact contains zero replayable decisions".to_string());
    }

    if let Some(override_path) = &config.expected_override_path {
        let override_bytes = read_file_bounded(override_path, MAX_OVERRIDE_FILE_BYTES)?;
        let override_toml = String::from_utf8(override_bytes)
            .map_err(|e| format!("override package is not valid UTF-8: {e}"))?;
        let pkg = OverridePackageLoader::load(&override_toml)
            .map_err(|e| format!("invalid .ftoverride package: {e}"))?;
        let mut opts = CounterfactualReplayOptions::from_extracted(&extracted);
        opts.source_artifact = Some(full_path.display().to_string());
        let runner = DiffRunner::new();
        let diff_run = runner
            .run_counterfactual(&extracted.decisions, &pkg, &opts)
            .map_err(|e| format!("counterfactual override verification failed: {e}"))?;
        if diff_run.exit_code == ReplayExitCode::InvalidInput
            || diff_run.exit_code == ReplayExitCode::InternalError
        {
            return Err(format!(
                "counterfactual override replay returned exit {:?}",
                diff_run.exit_code
            ));
        }
        let applied_overrides = diff_run
            .replay
            .summary
            .overridden_replaced
            .saturating_add(diff_run.replay.summary.overridden_disabled);
        return Ok(Some(applied_overrides > 0));
    }

    Ok(None)
}

fn register_in_corpus(
    config: &OperationalPipelineConfig,
    state: &PostIncidentRunState,
) -> Result<bool, String> {
    let manifest_path = config.corpus_dir.join("manifest.toml");
    let manifest = if manifest_path.exists() {
        let bytes = read_file_bounded(&manifest_path, MAX_STATE_FILE_BYTES)?;
        let toml_str = String::from_utf8(bytes)
            .map_err(|e| format!("manifest.toml is not valid UTF-8: {e}"))?;
        ArtifactManifest::from_toml(&toml_str)?
    } else {
        ArtifactManifest::new()
    };

    let mut registry = ArtifactRegistry::new(manifest, config.corpus_dir.clone());
    let already_registered = if let Some(existing) =
        registry.manifest().find(&state.artifact_rel_path)
    {
        if existing.sha256 != state.artifact_sha256 {
            return Err(format!(
                "manifest already contains '{}' with conflicting sha256 (manifest={}, artifact={})",
                state.artifact_rel_path, existing.sha256, state.artifact_sha256
            ));
        }
        true
    } else {
        registry.add(
            &state.artifact_rel_path,
            &state.stable_identity,
            config.sensitivity_tier,
            config.now_ms,
        )?;
        false
    };

    let validation_errors = registry.validate();
    if !validation_errors.is_empty() {
        return Err(format!(
            "artifact registry validation failed: {validation_errors:?}"
        ));
    }

    let manifest_toml = registry.manifest().to_toml()?;
    persist_bytes_atomic(
        &manifest_path,
        manifest_toml.as_bytes(),
        MAX_STATE_FILE_BYTES,
    )?;

    update_incident_corpus_file(
        &config.corpus_dir,
        &state.incident_id,
        &state.artifact_rel_path,
        state
            .tracker_receipt
            .as_ref()
            .and_then(TrackerReceipt::issue_id),
        config.now_ms,
    )?;

    Ok(already_registered)
}

fn update_incident_corpus_file(
    corpus_dir: &Path,
    incident_id: &str,
    artifact_rel_path: &str,
    bead_id: Option<&str>,
    now_ms: u64,
) -> Result<(), String> {
    let corpus_path = corpus_dir.join(POST_INCIDENT_CORPUS_FILENAME);
    let mut corpus = if corpus_path.exists() {
        let bytes = read_file_bounded(&corpus_path, MAX_STATE_FILE_BYTES)?;
        serde_json::from_slice::<IncidentCorpus>(&bytes)
            .map_err(|e| format!("parse {}: {e}", corpus_path.display()))?
    } else {
        IncidentCorpus::new()
    };
    corpus.entries.insert(
        incident_id.to_string(),
        IncidentCorpusEntry {
            incident_id: incident_id.to_string(),
            artifact_path: Some(artifact_rel_path.to_string()),
            bead_id: bead_id.map(ToOwned::to_owned),
            status: IncidentCoverageStatus::Covered,
            registered_at: Some(now_ms.to_string()),
        },
    );
    let serialized = serde_json::to_vec_pretty(&corpus)
        .map_err(|e| format!("serialize {}: {e}", corpus_path.display()))?;
    persist_bytes_atomic(&corpus_path, &serialized, MAX_STATE_FILE_BYTES)
}

/// Minimize a decision trace around `policy.failing_rule_ids` while preserving
/// causal links (`triggered_by`, `overrides`, `parent_event_id`) and bounded
/// per-pane context.
#[must_use]
pub fn minimize_decisions(
    events: &[DecisionEvent],
    policy: &MinimizationPolicy,
) -> Vec<DecisionEvent> {
    if events.is_empty() {
        return Vec::new();
    }

    let mut keep_indices = BTreeSet::new();
    if policy.failing_rule_ids.is_empty() {
        for idx in 0..events.len() {
            keep_indices.insert(idx);
        }
    } else {
        let targets: BTreeSet<&str> = policy.failing_rule_ids.iter().map(String::as_str).collect();
        let mut by_pane: HashMap<u64, Vec<usize>> = HashMap::new();
        for (idx, ev) in events.iter().enumerate() {
            by_pane.entry(ev.pane_id).or_default().push(idx);
            if targets.contains(ev.rule_id.as_str()) {
                keep_indices.insert(idx);
            }
        }

        // Expand causal references (`triggered_by`, `overrides`, shared `parent_event_id`).
        let mut changed = true;
        while changed {
            changed = false;
            let snapshot: Vec<usize> = keep_indices.iter().copied().collect();
            for idx in snapshot {
                let ev = &events[idx];
                if let Some(trig) = ev.triggered_by.and_then(|v| usize::try_from(v).ok()) {
                    if trig < events.len() && keep_indices.insert(trig) {
                        changed = true;
                    }
                }
                if let Some(over) = ev.overrides.and_then(|v| usize::try_from(v).ok()) {
                    if over < events.len() && keep_indices.insert(over) {
                        changed = true;
                    }
                }
                if let Some(parent) = &ev.parent_event_id {
                    for (other_idx, other) in events.iter().enumerate() {
                        if other.parent_event_id.as_deref() == Some(parent.as_str())
                            && keep_indices.insert(other_idx)
                        {
                            changed = true;
                        }
                    }
                }
            }
        }

        // Include bounded adjacent events on each implicated pane.
        if policy.context_window > 0 {
            let seeds: Vec<usize> = keep_indices.iter().copied().collect();
            for idx in seeds {
                if let Some(pane_positions) = by_pane.get(&events[idx].pane_id) {
                    if let Some(pos) = pane_positions.iter().position(|&i| i == idx) {
                        let start = pos.saturating_sub(policy.context_window);
                        let end = (pos + policy.context_window).min(pane_positions.len() - 1);
                        for &neighbor in &pane_positions[start..=end] {
                            keep_indices.insert(neighbor);
                        }
                    }
                }
            }
        }
    }

    let mut kept_list: Vec<usize> = keep_indices.into_iter().collect();
    if let Some(limit) = policy.max_events {
        kept_list.truncate(limit);
    }

    // Remap `triggered_by` / `overrides` indices to the minimized slice.
    let index_map: HashMap<usize, u64> = kept_list
        .iter()
        .enumerate()
        .map(|(new_idx, &old_idx)| (old_idx, new_idx as u64))
        .collect();

    kept_list
        .into_iter()
        .map(|old_idx| {
            let mut ev = events[old_idx].clone();
            ev.triggered_by = ev
                .triggered_by
                .and_then(|v| usize::try_from(v).ok())
                .and_then(|old| index_map.get(&old).copied());
            ev.overrides = ev
                .overrides
                .and_then(|v| usize::try_from(v).ok())
                .and_then(|old| index_map.get(&old).copied());
            ev
        })
        .collect()
}

/// Sanitize a slice of decision events using FrankenTerm's built-in [`Redactor`]
/// and any explicit caller-supplied sensitive markers.
#[must_use]
pub fn sanitize_decisions(
    events: &[DecisionEvent],
    policy: &SanitizationPolicy,
) -> (Vec<DecisionEvent>, usize) {
    let redactor = policy.redact_builtin_secrets.then(Redactor::new);
    let mut redactions = 0usize;

    let scrub_string = |raw: &str, count: &mut usize| -> String {
        let mut current = if let Some(ref r) = redactor {
            let redacted = r.redact(raw);
            if redacted != raw {
                *count = count.saturating_add(1);
            }
            redacted
        } else {
            raw.to_string()
        };
        for marker in &policy.sensitive_markers {
            if !marker.is_empty() && current.contains(marker.as_str()) {
                let occurrences = current.matches(marker.as_str()).count();
                current = current.replace(marker.as_str(), REDACTION_PLACEHOLDER);
                *count = count.saturating_add(occurrences);
            }
        }
        current
    };

    let sanitized = events
        .iter()
        .map(|ev| {
            let mut out = ev.clone();
            out.input_summary = scrub_string(&out.input_summary, &mut redactions);
            if let Some(parent) = out.parent_event_id.as_deref() {
                out.parent_event_id = Some(scrub_string(parent, &mut redactions));
            }
            if policy.scrub_transient_fields {
                out.wall_clock_ms = 0;
                out.replay_run_id.clear();
            } else {
                out.replay_run_id = scrub_string(&out.replay_run_id, &mut redactions);
            }
            out
        })
        .collect();

    (sanitized, redactions)
}

fn checkpoint_path(corpus_dir: &Path, incident_id: &str) -> PathBuf {
    corpus_dir
        .join(POST_INCIDENT_STATE_DIR)
        .join(format!("{}.json", sanitize_path_component(incident_id)))
}

fn save_run_state(path: &Path, state: &PostIncidentRunState) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(state).map_err(|e| format!("serialize checkpoint state: {e}"))?;
    persist_bytes_atomic(path, &bytes, MAX_STATE_FILE_BYTES)
}

fn verify_existing_artifact(path: &Path, expected_sha256: &str) -> bool {
    if !path.is_file() {
        return false;
    }
    read_file_bounded(path, MAX_REPLAY_ARTIFACT_BYTES)
        .map(|bytes| sha256_bytes(&bytes) == expected_sha256)
        .unwrap_or(false)
}

fn sanitize_path_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "incident".to_string()
    } else {
        cleaned
    }
}

fn read_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("stat '{}': {e}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "file '{}' exceeds max size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read '{}': {e}", path.display()))?;
    if (bytes.len() as u64) > max_bytes {
        return Err(format!(
            "file '{}' grew past max size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(bytes)
}

fn persist_bytes_atomic(path: &Path, bytes: &[u8], max_bytes: u64) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir '{}': {e}", parent.display()))?;
    }
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    write_file_atomic_with_policy(
        path,
        bytes,
        AtomicWritePolicy::default().with_max_bytes(cap),
    )
    .map(|_| ())
    .map_err(|e| format!("atomic write '{}': {e}", path.display()))
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

// ── Incident Corpus ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentCorpusEntry {
    pub incident_id: String,
    pub artifact_path: Option<String>,
    pub bead_id: Option<String>,
    pub status: IncidentCoverageStatus,
    pub registered_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentCoverageStatus {
    Covered,
    Pending,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentCorpus {
    pub version: String,
    pub entries: BTreeMap<String, IncidentCorpusEntry>,
}

impl IncidentCorpus {
    #[must_use]
    pub fn new() -> Self {
        Self {
            version: INCIDENT_CORPUS_VERSION.into(),
            entries: BTreeMap::new(),
        }
    }

    /// Register an incident with its artifact.
    pub fn register(&mut self, incident_id: &str, artifact_path: &str, bead_id: &str) {
        self.entries.insert(
            incident_id.into(),
            IncidentCorpusEntry {
                incident_id: incident_id.into(),
                artifact_path: Some(artifact_path.into()),
                bead_id: Some(bead_id.into()),
                status: IncidentCoverageStatus::Covered,
                registered_at: Some("now".into()),
            },
        );
    }

    /// Register an incident without an artifact (gap).
    pub fn register_gap(&mut self, incident_id: &str) {
        self.entries
            .entry(incident_id.into())
            .or_insert_with(|| IncidentCorpusEntry {
                incident_id: incident_id.into(),
                artifact_path: None,
                bead_id: None,
                status: IncidentCoverageStatus::Missing,
                registered_at: None,
            });
    }

    /// Get coverage status for an incident.
    #[must_use]
    pub fn coverage(&self, incident_id: &str) -> IncidentCoverageStatus {
        self.entries
            .get(incident_id)
            .map_or(IncidentCoverageStatus::Missing, |e| e.status)
    }

    /// Detect gaps: incidents without artifacts.
    #[must_use]
    pub fn gaps(&self) -> Vec<&IncidentCorpusEntry> {
        self.entries
            .values()
            .filter(|e| e.status == IncidentCoverageStatus::Missing)
            .collect()
    }

    /// Count covered incidents.
    #[must_use]
    pub fn covered_count(&self) -> usize {
        self.entries
            .values()
            .filter(|e| e.status == IncidentCoverageStatus::Covered)
            .count()
    }

    /// Coverage percentage.
    #[must_use]
    pub fn coverage_percent(&self) -> f64 {
        if self.entries.is_empty() {
            return 100.0;
        }
        (self.covered_count() as f64 / self.entries.len() as f64) * 100.0
    }

    /// Generate coverage report.
    #[must_use]
    pub fn coverage_report(&self) -> CoverageReport {
        CoverageReport {
            total_incidents: self.entries.len(),
            covered: self.covered_count(),
            pending: self
                .entries
                .values()
                .filter(|e| e.status == IncidentCoverageStatus::Pending)
                .count(),
            missing: self.gaps().len(),
            coverage_percent: self.coverage_percent(),
            gap_incident_ids: self.gaps().iter().map(|e| e.incident_id.clone()).collect(),
        }
    }
}

impl Default for IncidentCorpus {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoverageReport {
    pub total_incidents: usize,
    pub covered: usize,
    pub pending: usize,
    pub missing: usize,
    pub coverage_percent: f64,
    pub gap_incident_ids: Vec<String>,
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_input() -> PostIncidentInput {
        PostIncidentInput {
            incident_id: "INC-001".into(),
            recording_path: "recordings/inc001.ftreplay".into(),
            severity: Some("high".into()),
            description: Some("Production crash".into()),
            resolved_at: Some("2026-01-01T12:00:00Z".into()),
            webhook_url: None,
        }
    }

    // ── Pipeline Step ────────────────────────────────────────────────────

    #[test]
    fn step_str_roundtrip() {
        for step in &ALL_STEPS {
            let s = step.as_str();
            let parsed = PipelineStep::from_str_step(s);
            assert_eq!(parsed, Some(*step));
        }
    }

    #[test]
    fn step_unknown_returns_none() {
        assert_eq!(PipelineStep::from_str_step("unknown"), None);
    }

    // ── Input Validation ─────────────────────────────────────────────────

    #[test]
    fn valid_input() {
        let input = sample_input();
        assert!(validate_input(&input).is_ok());
    }

    #[test]
    fn empty_incident_id_error() {
        let input = PostIncidentInput {
            incident_id: String::new(),
            recording_path: "test.ftreplay".into(),
            ..sample_input()
        };
        let result = validate_input(&input);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("incident_id"));
    }

    #[test]
    fn whitespace_incident_id_error() {
        let input = PostIncidentInput {
            incident_id: "   ".into(),
            recording_path: "test.ftreplay".into(),
            ..sample_input()
        };
        let result = validate_input(&input);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("incident_id"));
    }

    #[test]
    fn empty_recording_path_error() {
        let input = PostIncidentInput {
            recording_path: String::new(),
            ..sample_input()
        };
        let result = validate_input(&input);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("recording_path"));
    }

    #[test]
    fn whitespace_recording_path_error() {
        let input = PostIncidentInput {
            recording_path: "   ".into(),
            ..sample_input()
        };
        let result = validate_input(&input);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("recording_path"));
    }

    #[test]
    fn wrong_extension_error() {
        let input = PostIncidentInput {
            recording_path: "test.json".into(),
            ..sample_input()
        };
        let result = validate_input(&input);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains(".ftreplay"));
    }

    // ── Simulated Dry-Run Pipeline Execution ─────────────────────────────

    #[test]
    fn pipeline_success() {
        let input = sample_input();
        let result = execute_pipeline(&input);
        assert!(result.success);
        assert!(result.simulated);
        assert!(!result.real_delivery);
        assert_eq!(result.steps.len(), 5);
        assert!(result.artifact_path.is_some());
        assert!(result.bead_id.is_some());
        assert!(result.error.is_none());
    }

    #[test]
    fn pipeline_invalid_input_fails() {
        let input = PostIncidentInput {
            incident_id: String::new(),
            recording_path: "test.ftreplay".into(),
            ..sample_input()
        };
        let result = execute_pipeline(&input);
        assert!(!result.success);
        assert!(result.simulated);
        assert!(!result.real_delivery);
        assert!(result.error.is_some());
        assert_eq!(
            result.steps,
            [] as [crate::replay_post_incident::StepResult; 0]
        );
    }

    #[test]
    fn pipeline_artifact_path_contains_incident_id() {
        let input = sample_input();
        let result = execute_pipeline(&input);
        assert!(result.artifact_path.unwrap().contains("INC-001"));
    }

    #[test]
    fn pipeline_bead_id_contains_incident_id() {
        let input = sample_input();
        let result = execute_pipeline(&input);
        assert!(result.bead_id.unwrap().contains("INC-001"));
    }

    #[test]
    fn pipeline_total_duration_is_sum() {
        let input = sample_input();
        let result = execute_pipeline(&input);
        let sum: u64 = result.steps.iter().map(|s| s.duration_ms).sum();
        assert_eq!(result.total_duration_ms, sum);
    }

    #[test]
    fn pipeline_total_duration_saturates() {
        let result = PipelineResult::from_steps(
            "INC-SAT".to_string(),
            vec![
                StepResult {
                    step: PipelineStep::HarvestArtifact,
                    success: true,
                    message: "first".to_string(),
                    artifact_path: None,
                    bead_id: None,
                    duration_ms: u64::MAX,
                },
                StepResult {
                    step: PipelineStep::ValidateArtifact,
                    success: true,
                    message: "second".to_string(),
                    artifact_path: None,
                    bead_id: None,
                    duration_ms: 1,
                },
            ],
        );

        assert_eq!(result.total_duration_ms, u64::MAX);
        assert!(result.success);
    }

    #[test]
    fn pipeline_notify_step_is_skipped_without_webhook() {
        let input = sample_input();
        let result = execute_pipeline(&input);
        assert!(result.simulated);
        assert!(!result.real_delivery);
        let notify = result
            .steps
            .iter()
            .find(|step| step.step == PipelineStep::Notify)
            .expect("notify step present");
        assert!(notify.message.contains("skipped"));
        assert!(notify.message.contains("dry-run"));
    }

    #[test]
    fn pipeline_notify_step_is_visibly_simulated_when_configured() {
        let mut input = sample_input();
        input.webhook_url = Some("https://example.invalid/hook".into());
        let result = execute_pipeline(&input);
        assert!(result.simulated);
        assert!(!result.real_delivery);
        let notify = result
            .steps
            .iter()
            .find(|step| step.step == PipelineStep::Notify)
            .expect("notify step present");
        assert!(notify.message.contains("https://example.invalid/hook"));
        assert!(notify.message.contains("dry-run"));
        assert!(notify.message.contains("not delivered"));
    }

    #[test]
    fn pipeline_idempotent() {
        let input = sample_input();
        let r1 = execute_pipeline(&input);
        let r2 = execute_pipeline(&input);
        assert_eq!(r1.artifact_path, r2.artifact_path);
        assert_eq!(r1.bead_id, r2.bead_id);
    }

    #[test]
    fn pipeline_result_serde_roundtrip() {
        let input = sample_input();
        let result = execute_pipeline(&input);
        let json = serde_json::to_string(&result).unwrap();
        let restored: PipelineResult = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, result);
    }

    // ── Incident Corpus ──────────────────────────────────────────────────

    #[test]
    fn corpus_empty() {
        let corpus = IncidentCorpus::new();
        assert_eq!(corpus.entries.len(), 0);
        assert!((corpus.coverage_percent() - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn corpus_register_and_query() {
        let mut corpus = IncidentCorpus::new();
        corpus.register("INC-001", "/path/artifact.ftreplay", "bead-001");
        assert_eq!(corpus.coverage("INC-001"), IncidentCoverageStatus::Covered);
        assert_eq!(corpus.covered_count(), 1);
    }

    #[test]
    fn corpus_gap_detection() {
        let mut corpus = IncidentCorpus::new();
        corpus.register("INC-001", "/path/a.ftreplay", "bead-001");
        corpus.register_gap("INC-002");
        let gaps = corpus.gaps();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].incident_id, "INC-002");
    }

    #[test]
    fn corpus_coverage_percent() {
        let mut corpus = IncidentCorpus::new();
        corpus.register("INC-001", "/a.ftreplay", "b-001");
        corpus.register("INC-002", "/b.ftreplay", "b-002");
        corpus.register_gap("INC-003");
        let pct = corpus.coverage_percent();
        assert!((pct - 66.66666666666667).abs() < 0.1);
    }

    #[test]
    fn corpus_unknown_incident_is_missing() {
        let corpus = IncidentCorpus::new();
        assert_eq!(
            corpus.coverage("nonexistent"),
            IncidentCoverageStatus::Missing
        );
    }

    #[test]
    fn corpus_register_gap_idempotent() {
        let mut corpus = IncidentCorpus::new();
        corpus.register_gap("INC-001");
        corpus.register_gap("INC-001");
        assert_eq!(corpus.entries.len(), 1);
    }

    #[test]
    fn corpus_register_overwrites_gap() {
        let mut corpus = IncidentCorpus::new();
        corpus.register_gap("INC-001");
        assert_eq!(corpus.coverage("INC-001"), IncidentCoverageStatus::Missing);
        corpus.register("INC-001", "/a.ftreplay", "b-001");
        assert_eq!(corpus.coverage("INC-001"), IncidentCoverageStatus::Covered);
    }

    #[test]
    fn corpus_serde_roundtrip() {
        let mut corpus = IncidentCorpus::new();
        corpus.register("INC-001", "/a.ftreplay", "b-001");
        corpus.register_gap("INC-002");
        let json = serde_json::to_string(&corpus).unwrap();
        let restored: IncidentCorpus = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, corpus);
    }

    // ── Coverage Report ──────────────────────────────────────────────────

    #[test]
    fn coverage_report_counts() {
        let mut corpus = IncidentCorpus::new();
        corpus.register("INC-001", "/a.ftreplay", "b-001");
        corpus.register("INC-002", "/b.ftreplay", "b-002");
        corpus.register_gap("INC-003");
        let report = corpus.coverage_report();
        assert_eq!(report.total_incidents, 3);
        assert_eq!(report.covered, 2);
        assert_eq!(report.missing, 1);
        assert_eq!(report.gap_incident_ids, vec!["INC-003"]);
    }

    #[test]
    fn coverage_report_serde_roundtrip() {
        let mut corpus = IncidentCorpus::new();
        corpus.register("INC-001", "/a.ftreplay", "b-001");
        let report = corpus.coverage_report();
        let json = serde_json::to_string(&report).unwrap();
        let restored: CoverageReport = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.total_incidents, report.total_incidents);
        assert_eq!(restored.covered, report.covered);
    }

    // ── PostIncidentInput serde ──────────────────────────────────────────

    #[test]
    fn input_serde_roundtrip() {
        let input = sample_input();
        let json = serde_json::to_string(&input).unwrap();
        let restored: PostIncidentInput = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, input);
    }

    #[test]
    fn input_minimal_serde() {
        let input = PostIncidentInput {
            incident_id: "INC-002".into(),
            recording_path: "test.ftreplay".into(),
            severity: None,
            description: None,
            resolved_at: None,
            webhook_url: None,
        };
        let json = serde_json::to_string(&input).unwrap();
        assert!(!json.contains("severity"));
        let restored: PostIncidentInput = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, input);
    }

    // ── StepResult serde ─────────────────────────────────────────────────

    #[test]
    fn step_result_serde_roundtrip() {
        let step = StepResult {
            step: PipelineStep::HarvestArtifact,
            success: true,
            message: "ok".into(),
            artifact_path: Some("/path".into()),
            bead_id: None,
            duration_ms: 100,
        };
        let json = serde_json::to_string(&step).unwrap();
        let restored: StepResult = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, step);
    }
}
