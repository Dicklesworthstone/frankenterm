//! Mission-level Agent Mail coordination kernel.
//!
//! This module provides the transport surface for bridging mission-orchestration
//! coordination events into an Agent-Mail-compatible envelope flow. Its capabilities:
//!
//! - Emit structured lifecycle notices (`start`, `progress`, `handoff`)
//! - Convert mission conflict/deconfliction output into contention signals
//! - Consume inbox events and enforce ack-required coordination flows
//! - Carry deterministic mission/fleet/task metadata in every envelope
//!
//! # Integration status
//!
//! [`MissionMailCoordinator`] wires the supported mission coordination
//! lifecycle (start notice, conflict/contention signals from
//! [`crate::mission_loop::MissionLoop::detect_conflicts_and_coordinate`],
//! file reservations, required acknowledgements, and handoffs) into
//! [`MissionMailTransport`] (backed by [`crate::agent_mail_bridge::AgentMailBridge`]
//! when compiled with `--features agent-mail`) and persists failed deliveries
//! after the single allowed retry into the durable bounded redacted outbox
//! ([`crate::agent_mail_outbox::AgentMailOutboxStore`]).
//!
//! When built without `--features agent-mail` (the default feature set),
//! [`MissionMailCoordinator::disabled`] and [`agent_mail_feature_enabled`]
//! report `CoordinationDeliveryState::Disabled` explicitly instead of silently
//! claiming delivery or availability.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::agent_mail_outbox::{
    AgentMailOutboxEntry, AgentMailOutboxFailure, AgentMailOutboxReplayDryRun,
    AgentMailOutboxStore, AgentMailOutboxStoreConfig, AgentMailOutboxStoreError,
    AgentMailOutboxSurface, AgentMailOutboxSurfaceError, AgentMailOutboxWriteRequest,
    AgentMailRetryPolicy, CorruptOutboxEntry, FailureClass, MAX_BODY_PREVIEW_BYTES,
    MAX_BODY_RETAINED_BYTES, MAX_SUBJECT_BYTES, OutboxAgentIdentity,
    OutboxEntryReconciliationState, OutboxImportance, OutboxOutcomeCertainty, OutboxRecipients,
    OutboxState, ReservationIntent, SourceOperation, build_queued_outbox_entry_with_policy,
    classify_agent_mail_failure, dry_run_replay_outbox_entry, mark_outbox_entry_replay_failed,
    mark_outbox_entry_replayed, mark_outbox_entry_superseded, redact_outbox_text, sha256_hex,
};
use crate::fleet_launcher::{FleetLaunchStatus, LaunchOutcome, LaunchPlan, StartupStrategy};
use crate::mission_loop::ConflictDetectionReport;

const COORDINATION_ENVELOPE_MARKER: &str = "[ft-coordination-envelope]";
const COORDINATION_ENVELOPE_VERSION: u32 = 1;

/// Configuration for mission coordination mail behavior.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionAgentMailConfig {
    /// Deadline window for ack-required events.
    pub ack_timeout_ms: i64,
}

impl Default for MissionAgentMailConfig {
    fn default() -> Self {
        Self {
            ack_timeout_ms: 5 * 60 * 1000,
        }
    }
}

/// Mission/fleet/task context carried in coordination envelopes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MissionCoordinationContext {
    /// Mission identifier.
    pub mission_id: String,
    /// Optional fleet identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_id: Option<String>,
    /// Optional bead/task identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bead_id: Option<String>,
    /// Optional assignment identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<String>,
    /// Optional explicit thread id. If absent, one is derived deterministically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// Correlation id for end-to-end traceability.
    pub correlation_id: String,
    /// Optional scenario id (tests/e2e/drills).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scenario_id: Option<String>,
}

impl MissionCoordinationContext {
    /// Deterministically derive a canonical thread id when one is not provided.
    #[must_use]
    pub fn canonical_thread_id(&self) -> String {
        if let Some(thread_id) = self
            .thread_id
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            return thread_id.trim().to_string();
        }

        let mut tokens = vec![sanitize_token(&self.mission_id)];
        if let Some(fleet_id) = self
            .fleet_id
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            tokens.push(sanitize_token(fleet_id));
        }
        if let Some(bead_id) = self
            .bead_id
            .as_ref()
            .filter(|value| !value.trim().is_empty())
        {
            tokens.push(sanitize_token(bead_id));
        }
        format!("mission-{}", tokens.join("-"))
    }
}

/// Coordination event kind carried in envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationEventKind {
    /// Mission/fleet start announcement.
    StartNotice,
    /// In-flight progress announcement.
    ProgressUpdate,
    /// Ownership handoff announcement.
    Handoff,
    /// Contention/deconfliction signal.
    ContentionSignal,
    /// Acknowledgement of an ack-required coordination message.
    Acknowledgement,
}

impl CoordinationEventKind {
    #[must_use]
    fn subject_tag(self) -> &'static str {
        match self {
            Self::StartNotice => "start",
            Self::ProgressUpdate => "progress",
            Self::Handoff => "handoff",
            Self::ContentionSignal => "contention",
            Self::Acknowledgement => "ack",
        }
    }
}

/// Serialized coordination envelope embedded into message bodies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinationEnvelope {
    /// Envelope schema version.
    pub version: u32,
    /// Coordination event kind.
    pub event_kind: CoordinationEventKind,
    /// Whether receiver acknowledgement is required.
    pub ack_required: bool,
    /// Emission timestamp (Unix ms).
    pub emitted_at_ms: i64,
    /// Stable reason code.
    pub reason_code: String,
    /// Stable error code when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Mission/fleet/task context.
    pub context: MissionCoordinationContext,
    /// Arbitrary extra metadata.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, String>,
}

/// Event request accepted by the coordination kernel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinationEventRequest {
    /// Coordination event kind.
    pub kind: CoordinationEventKind,
    /// Human-readable summary for subject generation.
    pub summary: String,
    /// Human-readable body (envelope appended automatically).
    pub body: String,
    /// Recipients to notify.
    pub recipients: Vec<String>,
    /// Ack-required semantics.
    pub ack_required: bool,
    /// Context linkage.
    pub context: MissionCoordinationContext,
    /// Stable reason code.
    pub reason_code: String,
    /// Optional stable error code.
    pub error_code: Option<String>,
    /// Additional metadata.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, String>,
}

/// Transport-facing inbox message abstraction.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinationInboxMessage {
    /// Unique message id.
    pub id: Option<String>,
    /// Sender.
    pub from: Option<String>,
    /// Subject.
    pub subject: String,
    /// Body.
    pub body: String,
    /// Read/ack state from transport.
    pub read: bool,
    /// Optional thread id.
    pub thread_id: Option<String>,
    /// Optional transport timestamp.
    pub timestamp: Option<String>,
    /// Optional transport ack-required signal.
    pub ack_required: Option<bool>,
}

/// Rich identity-bound message send request passed to [`MissionMailTransport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionMailSendRequest {
    pub project_key: String,
    pub actor: String,
    pub to: String,
    pub thread_id: String,
    pub subject: String,
    pub body: String,
    pub ack_required: bool,
    pub operation_id: String,
    pub mission_id: String,
    pub task_id: Option<String>,
}

/// Classified transport error distinguishing pre-submit failures, ambiguous
/// post-submit outcomes, and revoked sender/contact permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionMailSendError {
    Unavailable(String),
    PermissionRevoked(String),
    RejectedBeforeSubmit(String),
    AmbiguousAfterSubmit(String),
}

impl MissionMailSendError {
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Unavailable(msg)
            | Self::PermissionRevoked(msg)
            | Self::RejectedBeforeSubmit(msg)
            | Self::AmbiguousAfterSubmit(msg) => msg,
        }
    }

    #[must_use]
    pub const fn is_ambiguous(&self) -> bool {
        matches!(self, Self::AmbiguousAfterSubmit(_))
    }

    #[must_use]
    pub const fn is_revoked(&self) -> bool {
        matches!(self, Self::PermissionRevoked(_))
    }
}

/// Authoritative operation lookup result for reconciling ambiguous deliveries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionOperationLookup {
    Found {
        message_id: String,
        acknowledged: bool,
    },
    NotFound,
    Unsupported {
        reason: String,
    },
}

/// Verified sender authority status prior to replay or submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionSenderAuthority {
    Active,
    Revoked { reason: String },
    Unknown { reason: String },
}

/// Mission file-reservation request bound to project, actor, TTL, and operation ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionReservationRequest {
    pub project_key: String,
    pub actor: String,
    pub mission_id: String,
    pub task_id: Option<String>,
    pub thread_id: String,
    pub paths: Vec<String>,
    pub exclusive: bool,
    pub ttl_seconds: u64,
    pub reason: String,
    pub operation_id: String,
}

/// Classified result of a file reservation request over [`MissionMailTransport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionReservationTransportOutcome {
    Granted {
        granted: Vec<String>,
        expires_at: Option<String>,
    },
    Conflict {
        conflicting_paths: Vec<String>,
    },
    PermissionRevoked(String),
    Unavailable(String),
    AmbiguousAfterSubmit(String),
}

/// Minimal transport contract for coordination mail.
pub trait MissionMailTransport {
    /// Send a message.
    fn send_message(&self, to: &str, subject: &str, body: &str) -> Result<String, String>;
    /// Fetch inbox contents for an agent.
    fn fetch_inbox(&self, agent_name: &str) -> Vec<CoordinationInboxMessage>;

    /// Whether the underlying transport binary/service is reachable.
    fn is_available(&self) -> bool {
        true
    }

    /// Send an identity-bound coordination message with classified failure modes.
    fn send_coordination_message(
        &self,
        request: &MissionMailSendRequest,
    ) -> Result<String, MissionMailSendError> {
        self.send_message(&request.to, &request.subject, &request.body)
            .map_err(|err| classify_legacy_send_error(&err))
    }

    /// Fetch inbox contents scoped to a project when supported.
    fn fetch_inbox_for_project(
        &self,
        agent_name: &str,
        _project_key: &str,
    ) -> Vec<CoordinationInboxMessage> {
        self.fetch_inbox(agent_name)
    }

    /// Authoritatively look up whether `operation_id` was accepted by the server.
    /// Defaults to `Unsupported` so ambiguous outcomes remain unresolved unless
    /// the transport provides an authoritative lookup.
    fn lookup_operation(
        &self,
        _project_key: &str,
        _operation_id: &str,
        _thread_id: Option<&str>,
        _recipient: &str,
    ) -> MissionOperationLookup {
        MissionOperationLookup::Unsupported {
            reason: "transport does not provide authoritative operation lookup".to_owned(),
        }
    }

    /// Verify that `actor` still has active authority in `project_key`.
    fn verify_sender_authority(&self, _project_key: &str, _actor: &str) -> MissionSenderAuthority {
        MissionSenderAuthority::Active
    }

    /// Request a file reservation over the transport.
    fn reserve_files(
        &self,
        _request: &MissionReservationRequest,
    ) -> MissionReservationTransportOutcome {
        MissionReservationTransportOutcome::Unavailable(
            "transport does not implement file reservations".to_owned(),
        )
    }

    /// Explicitly acknowledge a delivered message on the transport.
    fn ack_message(
        &self,
        _project_key: &str,
        _actor: &str,
        _message_id: &str,
        _thread_id: Option<&str>,
        _operation_id: Option<&str>,
    ) -> Result<(), MissionMailSendError> {
        Ok(())
    }
}

fn classify_legacy_send_error(err: &str) -> MissionMailSendError {
    let lower = err.to_ascii_lowercase();
    if lower.contains("revoked") || lower.contains("permission") || lower.contains("blocked") {
        MissionMailSendError::PermissionRevoked(err.to_owned())
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("ambiguous")
        || lower.contains("interrupted")
        || lower.contains("parse")
    {
        MissionMailSendError::AmbiguousAfterSubmit(err.to_owned())
    } else if lower.contains("unavailable")
        || lower.contains("not found")
        || lower.contains("refused")
        || lower.contains("unreachable")
    {
        MissionMailSendError::Unavailable(err.to_owned())
    } else {
        MissionMailSendError::RejectedBeforeSubmit(err.to_owned())
    }
}

/// Successful delivery metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchedCoordinationMessage {
    /// Recipient.
    pub recipient: String,
    /// Message id assigned by transport.
    pub message_id: String,
    /// Subject used for delivery.
    pub subject: String,
    /// Thread id carried in envelope.
    pub thread_id: String,
    /// Correlation id carried in envelope.
    pub correlation_id: String,
    /// Ack-required semantics.
    pub ack_required: bool,
    /// Ack deadline in Unix ms when `ack_required=true`.
    pub ack_deadline_ms: Option<i64>,
}

/// Failed delivery metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailedCoordinationMessage {
    /// Recipient that failed.
    pub recipient: String,
    /// Subject attempted.
    pub subject: String,
    /// Error text.
    pub error: String,
}

/// Aggregate dispatch report for one emission operation.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct MissionMailDispatchReport {
    /// Number of recipients attempted.
    pub attempted: usize,
    /// Successful deliveries.
    pub delivered: Vec<DispatchedCoordinationMessage>,
    /// Failed deliveries.
    pub failed: Vec<FailedCoordinationMessage>,
}

impl MissionMailDispatchReport {
    fn merge(&mut self, other: Self) {
        self.attempted += other.attempted;
        self.delivered.extend(other.delivered);
        self.failed.extend(other.failed);
    }
}

/// Parsed inbound coordination message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboundCoordinationMessage {
    /// Raw message id.
    pub message_id: Option<String>,
    /// Sender.
    pub from: Option<String>,
    /// Subject.
    pub subject: String,
    /// Read state.
    pub read: bool,
    /// Parsed envelope.
    pub envelope: CoordinationEnvelope,
}

/// Parse failure for a coordination-like inbox message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinationParseFailure {
    /// Message id.
    pub message_id: Option<String>,
    /// Subject.
    pub subject: String,
    /// Parse error.
    pub error: String,
}

/// Inbox consumption report.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct InboxConsumptionReport {
    /// Parsed coordination messages.
    pub parsed: Vec<InboundCoordinationMessage>,
    /// Parse failures.
    pub parse_failures: Vec<CoordinationParseFailure>,
    /// Raw inbox message count.
    pub raw_count: usize,
}

/// Ack-required pending item surfaced to receivers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingAcknowledgement {
    /// Message that requires acknowledgement.
    pub message_id: String,
    /// Reply target (original sender).
    pub reply_to: Option<String>,
    /// Thread id for acknowledgement routing.
    pub thread_id: String,
    /// Deadline for acknowledgement.
    pub deadline_ms: i64,
    /// Whether the deadline has elapsed.
    pub overdue: bool,
    /// Original envelope context.
    pub context: MissionCoordinationContext,
}

/// Ack-required collection report.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct AckRequirementReport {
    /// Pending ack items.
    pub pending: Vec<PendingAcknowledgement>,
    /// Parse failures from inbox consumption.
    pub parse_failures: Vec<CoordinationParseFailure>,
    /// Raw inbox message count.
    pub raw_count: usize,
}

/// Mission Agent Mail coordination kernel.
pub struct MissionAgentMailKernel<T: MissionMailTransport> {
    transport: T,
    config: MissionAgentMailConfig,
}

pub struct FleetLaunchProgressNotice<'a> {
    pub now_ms: i64,
    pub recipients: Vec<String>,
    pub launch_plan: &'a LaunchPlan,
    pub phase_index: u32,
    pub started_slots: usize,
    pub correlation_id: &'a str,
    pub scenario_id: Option<String>,
}

pub struct FleetLaunchOutcomeNotice<'a> {
    pub now_ms: i64,
    pub recipients: Vec<String>,
    pub launch_outcome: &'a LaunchOutcome,
    pub workspace_id: &'a str,
    pub domain: &'a str,
    pub generation: u64,
    pub correlation_id: &'a str,
    pub scenario_id: Option<String>,
}

impl<T: MissionMailTransport> MissionAgentMailKernel<T> {
    /// Create a new coordination kernel with default config.
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            config: MissionAgentMailConfig::default(),
        }
    }

    /// Create a new coordination kernel with explicit config.
    #[must_use]
    pub fn with_config(transport: T, config: MissionAgentMailConfig) -> Self {
        Self { transport, config }
    }

    /// Immutable access to configuration.
    #[must_use]
    pub fn config(&self) -> &MissionAgentMailConfig {
        &self.config
    }

    /// Emit a generic coordination event.
    #[must_use]
    pub fn emit_event_at(
        &self,
        now_ms: i64,
        mut request: CoordinationEventRequest,
    ) -> MissionMailDispatchReport {
        let recipients = canonicalize_recipients(&request.recipients);
        let mut report = MissionMailDispatchReport {
            attempted: recipients.len(),
            ..MissionMailDispatchReport::default()
        };

        if recipients.is_empty() {
            return report;
        }

        let thread_id = request.context.canonical_thread_id();
        request.context.thread_id = Some(thread_id.clone());

        let subject = render_subject(
            &request.context.mission_id,
            request.kind,
            request.summary.trim(),
        );
        let envelope = CoordinationEnvelope {
            version: COORDINATION_ENVELOPE_VERSION,
            event_kind: request.kind,
            ack_required: request.ack_required,
            emitted_at_ms: now_ms,
            reason_code: request.reason_code,
            error_code: request.error_code,
            context: request.context.clone(),
            metadata: request.metadata,
        };

        let serialized = match serde_json::to_string(&envelope) {
            Ok(serialized) => serialized,
            Err(err) => {
                for recipient in &recipients {
                    report.failed.push(FailedCoordinationMessage {
                        recipient: recipient.clone(),
                        subject: subject.clone(),
                        error: format!("envelope serialization failed: {err}"),
                    });
                }
                return report;
            }
        };
        let body = render_body(request.body.trim(), &serialized);

        for recipient in recipients {
            match self.transport.send_message(&recipient, &subject, &body) {
                Ok(message_id) => {
                    let ack_deadline = request
                        .ack_required
                        .then_some(now_ms.saturating_add(self.config.ack_timeout_ms));
                    debug!(
                        subsystem = "mission_agent_mail",
                        recipient = %recipient,
                        mission_id = %request.context.mission_id,
                        thread_id = %thread_id,
                        correlation_id = %request.context.correlation_id,
                        scenario_id = ?request.context.scenario_id,
                        reason_code = %envelope.reason_code,
                        error_code = ?envelope.error_code,
                        event_kind = ?request.kind,
                        ack_required = request.ack_required,
                        "coordination event delivered"
                    );
                    report.delivered.push(DispatchedCoordinationMessage {
                        recipient,
                        message_id,
                        subject: subject.clone(),
                        thread_id: thread_id.clone(),
                        correlation_id: request.context.correlation_id.clone(),
                        ack_required: request.ack_required,
                        ack_deadline_ms: ack_deadline,
                    });
                }
                Err(error) => {
                    warn!(
                        subsystem = "mission_agent_mail",
                        recipient = %recipient,
                        mission_id = %request.context.mission_id,
                        thread_id = %thread_id,
                        correlation_id = %request.context.correlation_id,
                        scenario_id = ?request.context.scenario_id,
                        reason_code = %envelope.reason_code,
                        error_code = ?envelope.error_code,
                        transport_error = %error,
                        "coordination event delivery failed"
                    );
                    report.failed.push(FailedCoordinationMessage {
                        recipient,
                        subject: subject.clone(),
                        error,
                    });
                }
            }
        }

        report
    }

    /// Emit a mission start notice (ack-required by default).
    #[must_use]
    pub fn emit_start_notice_at(
        &self,
        now_ms: i64,
        recipients: Vec<String>,
        context: MissionCoordinationContext,
        summary: &str,
        body: &str,
    ) -> MissionMailDispatchReport {
        self.emit_event_at(
            now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::StartNotice,
                summary: summary.to_string(),
                body: body.to_string(),
                recipients,
                ack_required: true,
                context,
                reason_code: "mission.start_notice".to_string(),
                error_code: None,
                metadata: HashMap::new(),
            },
        )
    }

    /// Emit a mission progress update.
    #[must_use]
    pub fn emit_progress_update_at(
        &self,
        now_ms: i64,
        recipients: Vec<String>,
        context: MissionCoordinationContext,
        summary: &str,
        body: &str,
    ) -> MissionMailDispatchReport {
        self.emit_event_at(
            now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::ProgressUpdate,
                summary: summary.to_string(),
                body: body.to_string(),
                recipients,
                ack_required: false,
                context,
                reason_code: "mission.progress_update".to_string(),
                error_code: None,
                metadata: HashMap::new(),
            },
        )
    }

    /// Emit a mission handoff notice (ack-required by default).
    #[must_use]
    pub fn emit_handoff_notice_at(
        &self,
        now_ms: i64,
        recipients: Vec<String>,
        context: MissionCoordinationContext,
        summary: &str,
        body: &str,
    ) -> MissionMailDispatchReport {
        self.emit_event_at(
            now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::Handoff,
                summary: summary.to_string(),
                body: body.to_string(),
                recipients,
                ack_required: true,
                context,
                reason_code: "mission.handoff".to_string(),
                error_code: None,
                metadata: HashMap::new(),
            },
        )
    }

    /// Emit a fleet-launch start notice derived from a launch plan.
    ///
    /// The emitted context and metadata link directly to fleet topology inputs
    /// so downstream schedulers/auditors can correlate launch intent with
    /// subsequent progress and outcome events.
    #[must_use]
    pub fn emit_fleet_launch_start_notice_at(
        &self,
        now_ms: i64,
        recipients: Vec<String>,
        launch_plan: &LaunchPlan,
        correlation_id: &str,
        scenario_id: Option<String>,
    ) -> MissionMailDispatchReport {
        let context = fleet_context_from_plan(launch_plan, correlation_id, scenario_id);
        let mut metadata = HashMap::new();
        metadata.insert("workspace_id".to_string(), launch_plan.workspace_id.clone());
        metadata.insert("domain".to_string(), launch_plan.domain.clone());
        metadata.insert("generation".to_string(), launch_plan.generation.to_string());
        metadata.insert(
            "strategy".to_string(),
            startup_strategy_label(launch_plan.strategy).to_string(),
        );
        metadata.insert(
            "planned_slots".to_string(),
            launch_plan.slots.len().to_string(),
        );

        self.emit_event_at(
            now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::StartNotice,
                summary: format!("fleet launch start: {}", launch_plan.name),
                body: format!(
                    "Launching fleet '{}' with {} planned slot(s).",
                    launch_plan.name,
                    launch_plan.slots.len()
                ),
                recipients,
                ack_required: true,
                context,
                reason_code: "mission.fleet_launch_start".to_string(),
                error_code: None,
                metadata,
            },
        )
    }

    /// Emit a fleet-launch progress update for a specific startup phase.
    #[must_use]
    pub fn emit_fleet_launch_progress_update_at(
        &self,
        notice: FleetLaunchProgressNotice<'_>,
    ) -> MissionMailDispatchReport {
        let context = fleet_context_from_plan(
            notice.launch_plan,
            notice.correlation_id,
            notice.scenario_id,
        );
        let mut metadata = HashMap::new();
        metadata.insert(
            "workspace_id".to_string(),
            notice.launch_plan.workspace_id.clone(),
        );
        metadata.insert("domain".to_string(), notice.launch_plan.domain.clone());
        metadata.insert(
            "generation".to_string(),
            notice.launch_plan.generation.to_string(),
        );
        metadata.insert(
            "strategy".to_string(),
            startup_strategy_label(notice.launch_plan.strategy).to_string(),
        );
        metadata.insert("phase_index".to_string(), notice.phase_index.to_string());
        metadata.insert(
            "started_slots".to_string(),
            notice.started_slots.to_string(),
        );
        metadata.insert(
            "total_slots".to_string(),
            notice.launch_plan.slots.len().to_string(),
        );

        self.emit_event_at(
            notice.now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::ProgressUpdate,
                summary: format!("fleet launch progress: {}", notice.launch_plan.name),
                body: format!(
                    "Phase {}: started {}/{} slot(s).",
                    notice.phase_index,
                    notice.started_slots,
                    notice.launch_plan.slots.len()
                ),
                recipients: notice.recipients,
                ack_required: false,
                context,
                reason_code: "mission.fleet_launch_progress".to_string(),
                error_code: None,
                metadata,
            },
        )
    }

    /// Emit a fleet-launch outcome notice derived from launch execution output.
    #[must_use]
    pub fn emit_fleet_launch_outcome_notice_at(
        &self,
        notice: FleetLaunchOutcomeNotice<'_>,
    ) -> MissionMailDispatchReport {
        let context = fleet_context_from_outcome(
            notice.launch_outcome,
            notice.workspace_id,
            notice.domain,
            notice.generation,
            notice.correlation_id,
            notice.scenario_id,
        );
        let mut metadata = HashMap::new();
        metadata.insert("workspace_id".to_string(), notice.workspace_id.to_string());
        metadata.insert("domain".to_string(), notice.domain.to_string());
        metadata.insert("generation".to_string(), notice.generation.to_string());
        metadata.insert(
            "status".to_string(),
            fleet_status_label(notice.launch_outcome.status).to_string(),
        );
        metadata.insert(
            "successful_slots".to_string(),
            notice.launch_outcome.successful_slots.to_string(),
        );
        metadata.insert(
            "failed_slots".to_string(),
            notice.launch_outcome.failed_slots.to_string(),
        );
        metadata.insert(
            "total_slots".to_string(),
            notice.launch_outcome.total_slots.to_string(),
        );

        self.emit_event_at(
            notice.now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::ProgressUpdate,
                summary: format!("fleet launch outcome: {}", notice.launch_outcome.name),
                body: format!(
                    "Launch outcome for '{}': status={}, success={}/{}, failed={}.",
                    notice.launch_outcome.name,
                    fleet_status_label(notice.launch_outcome.status),
                    notice.launch_outcome.successful_slots,
                    notice.launch_outcome.total_slots,
                    notice.launch_outcome.failed_slots
                ),
                recipients: notice.recipients,
                ack_required: false,
                context,
                reason_code: "mission.fleet_launch_outcome".to_string(),
                error_code: None,
                metadata,
            },
        )
    }

    /// Emit contention signals from mission-loop conflict detection output.
    #[must_use]
    pub fn emit_conflict_signals_at(
        &self,
        now_ms: i64,
        context: &MissionCoordinationContext,
        conflict_report: &ConflictDetectionReport,
    ) -> MissionMailDispatchReport {
        let mut aggregate = MissionMailDispatchReport::default();
        let mut conflict_reason_by_id: HashMap<&str, (&str, &str)> = HashMap::new();
        for conflict in &conflict_report.conflicts {
            conflict_reason_by_id.insert(
                &conflict.conflict_id,
                (&conflict.reason_code, &conflict.error_code),
            );
        }

        for message in &conflict_report.messages {
            let mut event_context = context.clone();
            if !message.thread_id.trim().is_empty() {
                event_context.thread_id = Some(message.thread_id.clone());
            }

            let (reason_code, error_code) = conflict_reason_by_id
                .get(message.conflict_id.as_str())
                .map_or(
                    ("mission.contention_detected", "robot.mission_contention"),
                    |value| *value,
                );

            let mut metadata = HashMap::new();
            metadata.insert("conflict_id".to_string(), message.conflict_id.clone());

            let partial = self.emit_event_at(
                now_ms,
                CoordinationEventRequest {
                    kind: CoordinationEventKind::ContentionSignal,
                    summary: message.subject.clone(),
                    body: message.body.clone(),
                    recipients: vec![message.recipient.clone()],
                    ack_required: true,
                    context: event_context,
                    reason_code: reason_code.to_string(),
                    error_code: Some(error_code.to_string()),
                    metadata,
                },
            );
            aggregate.merge(partial);
        }

        aggregate
    }

    /// Consume and parse coordination messages from inbox.
    #[must_use]
    pub fn consume_inbox(&self, agent_name: &str) -> InboxConsumptionReport {
        let inbox = self.transport.fetch_inbox(agent_name);
        let mut parsed = Vec::new();
        let mut parse_failures = Vec::new();

        for message in &inbox {
            match parse_envelope_from_body(&message.body) {
                Ok(envelope) => parsed.push(InboundCoordinationMessage {
                    message_id: message.id.clone(),
                    from: message.from.clone(),
                    subject: message.subject.clone(),
                    read: message.read,
                    envelope,
                }),
                Err(error) => {
                    if message.body.contains(COORDINATION_ENVELOPE_MARKER) {
                        warn!(
                            subsystem = "mission_agent_mail",
                            agent_name = %agent_name,
                            message_id = ?message.id,
                            subject = %message.subject,
                            parse_error = %error,
                            "failed to parse coordination envelope"
                        );
                        parse_failures.push(CoordinationParseFailure {
                            message_id: message.id.clone(),
                            subject: message.subject.clone(),
                            error,
                        });
                    }
                }
            }
        }

        InboxConsumptionReport {
            parsed,
            parse_failures,
            raw_count: inbox.len(),
        }
    }

    /// Collect unread ack-required coordination events that need acknowledgement.
    #[must_use]
    pub fn collect_pending_acknowledgements_at(
        &self,
        agent_name: &str,
        now_ms: i64,
    ) -> AckRequirementReport {
        let consumption = self.consume_inbox(agent_name);
        let pending = consumption
            .parsed
            .iter()
            .filter(|message| {
                !message.read
                    && message.envelope.ack_required
                    && message.envelope.event_kind != CoordinationEventKind::Acknowledgement
            })
            .map(|message| {
                let deadline_ms = message
                    .envelope
                    .emitted_at_ms
                    .saturating_add(self.config.ack_timeout_ms);
                PendingAcknowledgement {
                    message_id: message
                        .message_id
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string()),
                    reply_to: message.from.clone(),
                    thread_id: message.envelope.context.canonical_thread_id(),
                    deadline_ms,
                    overdue: now_ms > deadline_ms,
                    context: message.envelope.context.clone(),
                }
            })
            .collect::<Vec<_>>();

        AckRequirementReport {
            pending,
            parse_failures: consumption.parse_failures,
            raw_count: consumption.raw_count,
        }
    }

    /// Emit acknowledgement events for pending ack-required messages.
    #[must_use]
    pub fn emit_acknowledgements_at(
        &self,
        now_ms: i64,
        acknowledger: &str,
        pending: &[PendingAcknowledgement],
        note: &str,
    ) -> MissionMailDispatchReport {
        let mut report = MissionMailDispatchReport::default();

        for item in pending {
            let Some(reply_to) = item
                .reply_to
                .as_ref()
                .filter(|value| !value.trim().is_empty())
            else {
                report.failed.push(FailedCoordinationMessage {
                    recipient: "<missing>".to_string(),
                    subject: format!("[mission:{}][ack] acknowledgement", item.context.mission_id),
                    error: format!(
                        "cannot emit acknowledgement for message {}: missing sender",
                        item.message_id
                    ),
                });
                continue;
            };

            let mut metadata = HashMap::new();
            metadata.insert("ack_for_message_id".to_string(), item.message_id.clone());
            metadata.insert("acknowledged_by".to_string(), acknowledger.to_string());

            let mut context = item.context.clone();
            context.thread_id = Some(item.thread_id.clone());

            let body = if note.trim().is_empty() {
                format!(
                    "{acknowledger} acknowledged coordination message {}.",
                    item.message_id
                )
            } else {
                note.to_string()
            };

            let partial = self.emit_event_at(
                now_ms,
                CoordinationEventRequest {
                    kind: CoordinationEventKind::Acknowledgement,
                    summary: format!("ack {}", item.message_id),
                    body,
                    recipients: vec![reply_to.to_string()],
                    ack_required: false,
                    context,
                    reason_code: "mission.acknowledged".to_string(),
                    error_code: None,
                    metadata,
                },
            );
            report.merge(partial);
        }

        report
    }
}

fn render_subject(mission_id: &str, kind: CoordinationEventKind, summary: &str) -> String {
    let summary = if summary.is_empty() {
        "coordination event"
    } else {
        summary
    };
    format!(
        "[mission:{}][{}] {}",
        sanitize_token(mission_id),
        kind.subject_tag(),
        summary
    )
}

fn render_body(human_body: &str, serialized_envelope: &str) -> String {
    if human_body.is_empty() {
        format!("{COORDINATION_ENVELOPE_MARKER}\n{serialized_envelope}")
    } else {
        format!("{human_body}\n\n{COORDINATION_ENVELOPE_MARKER}\n{serialized_envelope}")
    }
}

fn parse_envelope_from_body(body: &str) -> Result<CoordinationEnvelope, String> {
    let Some(start) = body.rfind(COORDINATION_ENVELOPE_MARKER) else {
        return Err("coordination envelope marker not found".to_string());
    };
    let payload = body[start + COORDINATION_ENVELOPE_MARKER.len()..].trim();
    if payload.is_empty() {
        return Err("coordination envelope payload missing".to_string());
    }
    serde_json::from_str(payload).map_err(|err| format!("invalid coordination envelope: {err}"))
}

fn canonicalize_recipients(recipients: &[String]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for recipient in recipients {
        let trimmed = recipient.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_string());
        }
    }
    set.into_iter().collect()
}

fn sanitize_token(input: &str) -> String {
    let mut token = String::new();
    let mut previous_dash = false;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            token.push(ch.to_ascii_lowercase());
            previous_dash = false;
        } else if !previous_dash {
            token.push('-');
            previous_dash = true;
        }
    }
    token.trim_matches('-').to_string()
}

fn fleet_context_from_plan(
    launch_plan: &LaunchPlan,
    correlation_id: &str,
    scenario_id: Option<String>,
) -> MissionCoordinationContext {
    MissionCoordinationContext {
        mission_id: format!(
            "fleet-launch:{}:g{}",
            launch_plan.name, launch_plan.generation
        ),
        fleet_id: Some(launch_plan.name.clone()),
        bead_id: None,
        assignment_id: None,
        thread_id: Some(format!(
            "fleet-launch-{}-g{}",
            sanitize_token(&launch_plan.name),
            launch_plan.generation
        )),
        correlation_id: correlation_id.to_string(),
        scenario_id,
    }
}

fn fleet_context_from_outcome(
    launch_outcome: &LaunchOutcome,
    workspace_id: &str,
    domain: &str,
    generation: u64,
    correlation_id: &str,
    scenario_id: Option<String>,
) -> MissionCoordinationContext {
    MissionCoordinationContext {
        mission_id: format!(
            "fleet-launch:{}:{}:{}:g{}",
            workspace_id, domain, launch_outcome.name, generation
        ),
        fleet_id: Some(launch_outcome.name.clone()),
        bead_id: None,
        assignment_id: None,
        thread_id: Some(format!(
            "fleet-launch-{}-g{}",
            sanitize_token(&launch_outcome.name),
            generation
        )),
        correlation_id: correlation_id.to_string(),
        scenario_id,
    }
}

fn fleet_status_label(status: FleetLaunchStatus) -> &'static str {
    match status {
        FleetLaunchStatus::Complete => "complete",
        FleetLaunchStatus::Partial => "partial",
        FleetLaunchStatus::Failed => "failed",
    }
}

fn startup_strategy_label(strategy: StartupStrategy) -> &'static str {
    match strategy {
        StartupStrategy::Parallel => "parallel",
        StartupStrategy::Sequential => "sequential",
        StartupStrategy::Phased => "phased",
    }
}

/// Returns true when the crate was compiled with `--features agent-mail`.
#[must_use]
pub const fn agent_mail_feature_enabled() -> bool {
    cfg!(feature = "agent-mail")
}

/// Separate, unambiguous delivery/coordination outcome states reported by
/// [`MissionMailCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinationDeliveryState {
    /// `agent-mail` feature or mission coordination is disabled.
    Disabled,
    /// Transport unavailable and outbox persistence unavailable or full.
    Unavailable,
    /// Delivery failed after the allowed retry and was durably persisted in the outbox.
    Queued,
    /// Outcome after submission is ambiguous and remains unresolved pending authoritative lookup.
    AmbiguousUnresolved,
    /// Message delivered to transport; awaiting required recipient acknowledgement.
    DeliveredPendingAck,
    /// Delivered and explicitly acknowledged (or ack not required and confirmed delivered).
    Acknowledged,
    /// Refused due to revoked sender authority, expired reservation, or superseded intent.
    NeedsFreshDecision,
}

/// Identity of the local mission actor emitting or acknowledging coordination messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionActorIdentity {
    pub actor: String,
    pub project_key: String,
    pub program: String,
    pub model: String,
}

impl MissionActorIdentity {
    #[must_use]
    pub fn to_outbox_agent(&self) -> OutboxAgentIdentity {
        OutboxAgentIdentity {
            name: self.actor.clone(),
            program: self.program.clone(),
            model: self.model.clone(),
            project_key: self.project_key.clone(),
        }
    }
}

/// Per-recipient observed outcome from a coordinated mission lifecycle write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatedOperationOutcome {
    pub operation_id: String,
    pub project_key: String,
    pub actor: String,
    pub recipient: String,
    pub thread_id: String,
    pub mission_id: String,
    pub task_id: Option<String>,
    pub event_kind: CoordinationEventKind,
    pub ack_required: bool,
    pub state: CoordinationDeliveryState,
    pub message_id: Option<String>,
    pub replay_id: Option<String>,
    pub outbox_entry_path: Option<String>,
    pub detail: Option<String>,
}

/// Aggregate observation report for a mission lifecycle coordination call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatedDispatchReport {
    pub feature_enabled: bool,
    pub transport_available: bool,
    pub outcomes: Vec<CoordinatedOperationOutcome>,
}

impl CoordinatedDispatchReport {
    #[must_use]
    pub fn count_in_state(&self, state: CoordinationDeliveryState) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.state == state)
            .count()
    }
}

/// Observed outcome of a mission file reservation attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatedReservationOutcome {
    pub operation_id: String,
    pub project_key: String,
    pub actor: String,
    pub thread_id: String,
    pub mission_id: String,
    pub task_id: Option<String>,
    pub paths: Vec<String>,
    pub state: CoordinationDeliveryState,
    pub granted_paths: Vec<String>,
    pub conflicting_paths: Vec<String>,
    pub expires_at: Option<String>,
    pub replay_id: Option<String>,
    pub outbox_entry_path: Option<String>,
    pub detail: Option<String>,
}

/// Observed outcome of polling inbox messages and sending required acknowledgements.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatedAckReport {
    pub feature_enabled: bool,
    pub pending_found: usize,
    pub acknowledged: Vec<CoordinatedOperationOutcome>,
    pub unresolved: Vec<CoordinatedOperationOutcome>,
    pub parse_failures: Vec<CoordinationParseFailure>,
}

/// Per-entry reconciliation/replay result after restart recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxReplayOutcome {
    pub replay_id: String,
    pub operation_id: Option<String>,
    pub source_operation: SourceOperation,
    pub previous_state: OutboxState,
    pub new_state: OutboxState,
    pub delivery_state: CoordinationDeliveryState,
    pub delivered_message_id: Option<String>,
    pub detail: String,
}

/// Summary report returned by [`MissionMailCoordinator::recover_and_reconcile_outbox_at`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxReconciliationReport {
    pub feature_enabled: bool,
    pub recovered_valid: usize,
    pub corrupt_entries: Vec<CorruptOutboxEntry>,
    pub outcomes: Vec<OutboxReplayOutcome>,
}

/// Deterministic operation identity binding project, actor, mission, task,
/// thread, event kind, recipient, and correlation ID.
#[must_use]
pub fn derive_mission_operation_id(
    project_key: &str,
    actor: &str,
    context: &MissionCoordinationContext,
    event_kind: CoordinationEventKind,
    recipient: &str,
) -> String {
    let thread_id = context.canonical_thread_id();
    let task_id = context
        .bead_id
        .as_deref()
        .or(context.assignment_id.as_deref())
        .unwrap_or("");
    let seed = format!(
        "ft.mission_mail.op.v1\n{project_key}\n{actor}\n{}\n{task_id}\n{thread_id}\n{}\n{recipient}\n{}",
        context.mission_id,
        event_kind.subject_tag(),
        context.correlation_id,
    );
    let digest = sha256_hex(seed.as_bytes());
    format!("mop1-{}", &digest[..24])
}

/// Deterministic reservation operation identity binding project, actor, mission,
/// task, thread, paths, and correlation ID.
#[must_use]
pub fn derive_reservation_operation_id(
    project_key: &str,
    actor: &str,
    context: &MissionCoordinationContext,
    paths: &[String],
) -> String {
    let mut sorted_paths = paths.to_vec();
    sorted_paths.sort();
    let thread_id = context.canonical_thread_id();
    let task_id = context
        .bead_id
        .as_deref()
        .or(context.assignment_id.as_deref())
        .unwrap_or("");
    let seed = format!(
        "ft.mission_mail.reserve.v1\n{project_key}\n{actor}\n{}\n{task_id}\n{thread_id}\n{}\n{}",
        context.mission_id,
        sorted_paths.join(","),
        context.correlation_id,
    );
    let digest = sha256_hex(seed.as_bytes());
    format!("mres1-{}", &digest[..24])
}

/// Placeholder transport used when Agent Mail coordination is disabled
/// (including standard builds without `--features agent-mail`).
#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledMissionMailTransport;

impl MissionMailTransport for DisabledMissionMailTransport {
    fn send_message(&self, _to: &str, _subject: &str, _body: &str) -> Result<String, String> {
        Err("agent-mail coordination is disabled".to_owned())
    }

    fn fetch_inbox(&self, _agent_name: &str) -> Vec<CoordinationInboxMessage> {
        Vec::new()
    }

    fn is_available(&self) -> bool {
        false
    }
}

/// Production mission coordination coordinator bridging mission lifecycle events
/// into [`MissionMailTransport`] with bound identities, single-retry semantics,
/// durable redacted outbox persistence, restart recovery, and safe reconciliation.
pub struct MissionMailCoordinator<T: MissionMailTransport> {
    transport: Option<T>,
    outbox: AgentMailOutboxStore,
    actor: MissionActorIdentity,
    config: MissionAgentMailConfig,
    retry_policy: AgentMailRetryPolicy,
    feature_enabled: bool,
}

impl MissionMailCoordinator<DisabledMissionMailTransport> {
    /// Construct an explicitly disabled coordinator (always reports
    /// [`CoordinationDeliveryState::Disabled`], while still permitting read-only
    /// outbox inspection).
    #[must_use]
    pub fn disabled(
        workspace_root: impl Into<PathBuf>,
        actor: MissionActorIdentity,
        outbox_config: AgentMailOutboxStoreConfig,
    ) -> Self {
        Self {
            transport: None,
            outbox: AgentMailOutboxStore::new(workspace_root, outbox_config),
            actor,
            config: MissionAgentMailConfig::default(),
            retry_policy: AgentMailRetryPolicy::one_retry(),
            feature_enabled: false,
        }
    }
}

#[cfg(feature = "agent-mail")]
impl MissionMailCoordinator<crate::agent_mail_bridge::AgentMailBridge> {
    /// Construct a live mission coordinator wired to [`crate::agent_mail_bridge::AgentMailBridge`]
    /// and the workspace's durable bounded outbox under `.ft/agent-mail-outbox`.
    #[must_use]
    pub fn live_with_bridge(
        workspace_root: impl Into<PathBuf>,
        actor: MissionActorIdentity,
        bridge: crate::agent_mail_bridge::AgentMailBridge,
        outbox_config: AgentMailOutboxStoreConfig,
    ) -> Self {
        Self::new(workspace_root, actor, bridge, outbox_config)
    }
}

impl<T: MissionMailTransport> MissionMailCoordinator<T> {
    /// Construct a live coordinator backed by `transport` and a durable workspace
    /// outbox store.
    #[must_use]
    pub fn new(
        workspace_root: impl Into<PathBuf>,
        actor: MissionActorIdentity,
        transport: T,
        outbox_config: AgentMailOutboxStoreConfig,
    ) -> Self {
        Self {
            transport: Some(transport),
            outbox: AgentMailOutboxStore::new(workspace_root, outbox_config),
            actor,
            config: MissionAgentMailConfig::default(),
            retry_policy: AgentMailRetryPolicy::one_retry(),
            feature_enabled: true,
        }
    }

    /// Override mission mail configuration (e.g., acknowledgement timeout).
    #[must_use]
    pub fn with_config(mut self, config: MissionAgentMailConfig) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub const fn feature_enabled(&self) -> bool {
        self.feature_enabled && self.transport.is_some()
    }

    #[must_use]
    pub fn outbox_store(&self) -> &AgentMailOutboxStore {
        &self.outbox
    }

    #[must_use]
    pub fn actor(&self) -> &MissionActorIdentity {
        &self.actor
    }

    /// Load the canonical outbox surface view for this workspace.
    pub fn load_outbox_surface(
        &self,
    ) -> Result<AgentMailOutboxSurface, AgentMailOutboxSurfaceError> {
        self.outbox.load_surface()
    }

    /// Emit a mission start notice (ack-required) with bound thread, project,
    /// actor, task, and operation identity.
    pub fn emit_mission_start_at(
        &self,
        now_ms: i64,
        recipients: Vec<String>,
        context: MissionCoordinationContext,
        summary: &str,
        body: &str,
    ) -> CoordinatedDispatchReport {
        self.emit_coordinated_event_at(
            now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::StartNotice,
                summary: summary.to_owned(),
                body: body.to_owned(),
                recipients,
                ack_required: true,
                context,
                reason_code: "mission.start_notice".to_owned(),
                error_code: None,
                metadata: HashMap::new(),
            },
            SourceOperation::CoordinationNotice,
            OutboxImportance::High,
        )
    }

    /// Emit contention signals derived from a [`ConflictDetectionReport`]
    /// produced by [`crate::mission_loop::MissionLoop`].
    pub fn emit_mission_contention_at(
        &self,
        now_ms: i64,
        context: &MissionCoordinationContext,
        conflict_report: &ConflictDetectionReport,
    ) -> CoordinatedDispatchReport {
        let mut aggregate = CoordinatedDispatchReport {
            feature_enabled: self.feature_enabled(),
            transport_available: self
                .transport
                .as_ref()
                .is_some_and(MissionMailTransport::is_available),
            outcomes: Vec::new(),
        };
        let mut conflict_reason_by_id: HashMap<&str, (&str, &str)> = HashMap::new();
        for conflict in &conflict_report.conflicts {
            conflict_reason_by_id.insert(
                &conflict.conflict_id,
                (&conflict.reason_code, &conflict.error_code),
            );
        }
        for message in &conflict_report.messages {
            let mut event_context = context.clone();
            if !message.thread_id.trim().is_empty() {
                event_context.thread_id = Some(message.thread_id.clone());
            }
            let (reason_code, error_code) = conflict_reason_by_id
                .get(message.conflict_id.as_str())
                .map_or(
                    ("mission.contention_detected", "robot.mission_contention"),
                    |value| *value,
                );
            let mut metadata = HashMap::new();
            metadata.insert("conflict_id".to_owned(), message.conflict_id.clone());
            let partial = self.emit_coordinated_event_at(
                now_ms,
                CoordinationEventRequest {
                    kind: CoordinationEventKind::ContentionSignal,
                    summary: message.subject.clone(),
                    body: message.body.clone(),
                    recipients: vec![message.recipient.clone()],
                    ack_required: true,
                    context: event_context,
                    reason_code: reason_code.to_owned(),
                    error_code: Some(error_code.to_owned()),
                    metadata,
                },
                SourceOperation::CoordinationNotice,
                OutboxImportance::Urgent,
            );
            aggregate.outcomes.extend(partial.outcomes);
        }
        aggregate
    }

    /// Emit an ownership handoff notice (ack-required) with durable outbox
    /// fallback on failure after the allowed retry.
    pub fn emit_mission_handoff_at(
        &self,
        now_ms: i64,
        recipients: Vec<String>,
        context: MissionCoordinationContext,
        summary: &str,
        body: &str,
    ) -> CoordinatedDispatchReport {
        self.emit_coordinated_event_at(
            now_ms,
            CoordinationEventRequest {
                kind: CoordinationEventKind::Handoff,
                summary: summary.to_owned(),
                body: body.to_owned(),
                recipients,
                ack_required: true,
                context,
                reason_code: "mission.handoff".to_owned(),
                error_code: None,
                metadata: HashMap::new(),
            },
            SourceOperation::StaleOwnerHandoffNotice,
            OutboxImportance::High,
        )
    }

    /// Request exclusive/shared file reservations for a mission task, persisting
    /// a bounded redacted `FileReservation` intent with explicit expiry timestamp
    /// to the outbox when the transport fails after the allowed retry.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve_mission_files_at(
        &self,
        now_ms: i64,
        context: &MissionCoordinationContext,
        paths: Vec<String>,
        exclusive: bool,
        ttl_seconds: u64,
        reason: &str,
        fallback_recipients: Vec<String>,
    ) -> CoordinatedReservationOutcome {
        let thread_id = context.canonical_thread_id();
        let task_id = context
            .bead_id
            .clone()
            .or_else(|| context.assignment_id.clone());
        let operation_id = derive_reservation_operation_id(
            &self.actor.project_key,
            &self.actor.actor,
            context,
            &paths,
        );
        let now_utc = ms_to_utc(now_ms);
        let created_at = now_utc.to_rfc3339_opts(SecondsFormat::Secs, true);
        let ttl_i64 = i64::try_from(ttl_seconds).unwrap_or(i64::MAX);
        let expires_at =
            (now_utc + ChronoDuration::seconds(ttl_i64)).to_rfc3339_opts(SecondsFormat::Secs, true);

        let Some(transport) = &self.transport else {
            return CoordinatedReservationOutcome {
                operation_id,
                project_key: self.actor.project_key.clone(),
                actor: self.actor.actor.clone(),
                thread_id,
                mission_id: context.mission_id.clone(),
                task_id,
                paths,
                state: CoordinationDeliveryState::Disabled,
                granted_paths: Vec::new(),
                conflicting_paths: Vec::new(),
                expires_at: None,
                replay_id: None,
                outbox_entry_path: None,
                detail: Some("agent-mail coordination is disabled".to_owned()),
            };
        };

        let request = MissionReservationRequest {
            project_key: self.actor.project_key.clone(),
            actor: self.actor.actor.clone(),
            mission_id: context.mission_id.clone(),
            task_id: task_id.clone(),
            thread_id: thread_id.clone(),
            paths: paths.clone(),
            exclusive,
            ttl_seconds,
            reason: reason.to_owned(),
            operation_id: operation_id.clone(),
        };

        let mut last_detail = String::new();
        let mut certainty = OutboxOutcomeCertainty::NotSubmitted;
        let mut retry_count = 0u32;
        let max_attempts = 1 + self.retry_policy.retry_limit();

        for attempt in 0..max_attempts {
            match transport.reserve_files(&request) {
                MissionReservationTransportOutcome::Granted {
                    granted,
                    expires_at: server_expires,
                } => {
                    return CoordinatedReservationOutcome {
                        operation_id,
                        project_key: self.actor.project_key.clone(),
                        actor: self.actor.actor.clone(),
                        thread_id,
                        mission_id: context.mission_id.clone(),
                        task_id,
                        paths,
                        state: CoordinationDeliveryState::Acknowledged,
                        granted_paths: granted,
                        conflicting_paths: Vec::new(),
                        expires_at: server_expires.or(Some(expires_at)),
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: None,
                    };
                }
                MissionReservationTransportOutcome::Conflict { conflicting_paths } => {
                    return CoordinatedReservationOutcome {
                        operation_id,
                        project_key: self.actor.project_key.clone(),
                        actor: self.actor.actor.clone(),
                        thread_id,
                        mission_id: context.mission_id.clone(),
                        task_id,
                        paths,
                        state: CoordinationDeliveryState::NeedsFreshDecision,
                        granted_paths: Vec::new(),
                        conflicting_paths,
                        expires_at: None,
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: Some("reservation conflict; fresh decision required".to_owned()),
                    };
                }
                MissionReservationTransportOutcome::PermissionRevoked(msg) => {
                    return CoordinatedReservationOutcome {
                        operation_id,
                        project_key: self.actor.project_key.clone(),
                        actor: self.actor.actor.clone(),
                        thread_id,
                        mission_id: context.mission_id.clone(),
                        task_id,
                        paths,
                        state: CoordinationDeliveryState::NeedsFreshDecision,
                        granted_paths: Vec::new(),
                        conflicting_paths: Vec::new(),
                        expires_at: None,
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: Some(msg),
                    };
                }
                MissionReservationTransportOutcome::AmbiguousAfterSubmit(msg) => {
                    last_detail = msg;
                    certainty = OutboxOutcomeCertainty::AmbiguousAfterSubmit;
                    retry_count = self.retry_policy.retry_limit();
                    break;
                }
                MissionReservationTransportOutcome::Unavailable(msg) => {
                    last_detail = msg;
                    certainty = OutboxOutcomeCertainty::NotSubmitted;
                    retry_count = attempt;
                }
            }
        }

        let recipients_to = if fallback_recipients.is_empty() {
            vec![self.actor.actor.clone()]
        } else {
            canonicalize_recipients(&fallback_recipients)
        };
        let redacted_reason = redact_outbox_text(reason, MAX_BODY_PREVIEW_BYTES);
        let redacted_subject = redact_outbox_text(
            &format!(
                "[mission:{}][reserve] {}",
                context.mission_id, redacted_reason
            ),
            MAX_SUBJECT_BYTES,
        );
        let redacted_summary = redact_outbox_text(
            if last_detail.trim().is_empty() {
                "Agent Mail reservation unavailable after the allowed retry."
            } else {
                &last_detail
            },
            MAX_BODY_PREVIEW_BYTES,
        );
        let body_markdown = format!(
            "Reservation intent for paths={} ttl={}s op={}",
            paths.join(","),
            ttl_seconds,
            operation_id
        );
        let write_req = AgentMailOutboxWriteRequest {
            agent: self.actor.to_outbox_agent(),
            thread_id: Some(thread_id.clone()),
            recipients: OutboxRecipients {
                to: recipients_to,
                cc: Vec::new(),
                bcc: Vec::new(),
            },
            subject: redacted_subject.clone(),
            body_markdown: body_markdown.clone(),
            body_preview_redacted: Some(redact_outbox_text(&body_markdown, MAX_BODY_PREVIEW_BYTES)),
            importance: OutboxImportance::High,
            ack_required: false,
            attachments: Vec::new(),
            source_operation: SourceOperation::FileReservation,
            reservation_intent: Some(ReservationIntent {
                paths: paths.clone(),
                exclusive,
                ttl_seconds,
                reason_sha256: sha256_hex(reason.as_bytes()),
                reason_preview_redacted: Some(redacted_reason),
            }),
            beads_fallback: None,
            created_at: created_at.clone(),
        };
        let failure = AgentMailOutboxFailure {
            class: classify_agent_mail_failure(&redacted_summary),
            summary: redacted_summary.clone(),
            retry_count: retry_count.max(self.retry_policy.retry_limit()),
            last_attempt_at: created_at,
        };

        match build_queued_outbox_entry_with_policy(write_req, failure, self.retry_policy) {
            Ok(entry) => {
                let replay_id = entry.replay_id.clone();
                let rec_state = OutboxEntryReconciliationState {
                    replay_id: replay_id.clone(),
                    operation_id: operation_id.clone(),
                    project_key: self.actor.project_key.clone(),
                    actor: self.actor.actor.clone(),
                    mission_id: Some(context.mission_id.clone()),
                    task_id: task_id.clone(),
                    thread_id: Some(thread_id.clone()),
                    outcome_certainty: certainty,
                    reservation_expires_at: Some(expires_at.clone()),
                    reservation_superseded: false,
                    replay_subject_redacted: redacted_subject,
                    replay_body_redacted: redact_outbox_text(
                        &body_markdown,
                        usize::try_from(MAX_BODY_RETAINED_BYTES).unwrap_or(16 * 1024),
                    ),
                    envelope_json_redacted: None,
                };
                match self.outbox.enqueue(entry, rec_state) {
                    Ok(path) => CoordinatedReservationOutcome {
                        operation_id,
                        project_key: self.actor.project_key.clone(),
                        actor: self.actor.actor.clone(),
                        thread_id,
                        mission_id: context.mission_id.clone(),
                        task_id,
                        paths,
                        state: if certainty == OutboxOutcomeCertainty::AmbiguousAfterSubmit {
                            CoordinationDeliveryState::AmbiguousUnresolved
                        } else {
                            CoordinationDeliveryState::Queued
                        },
                        granted_paths: Vec::new(),
                        conflicting_paths: Vec::new(),
                        expires_at: Some(expires_at),
                        replay_id: Some(replay_id),
                        outbox_entry_path: Some(path.display().to_string()),
                        detail: Some(redacted_summary),
                    },
                    Err(err) => CoordinatedReservationOutcome {
                        operation_id,
                        project_key: self.actor.project_key.clone(),
                        actor: self.actor.actor.clone(),
                        thread_id,
                        mission_id: context.mission_id.clone(),
                        task_id,
                        paths,
                        state: CoordinationDeliveryState::Unavailable,
                        granted_paths: Vec::new(),
                        conflicting_paths: Vec::new(),
                        expires_at: None,
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: Some(err.to_string()),
                    },
                }
            }
            Err(err) => CoordinatedReservationOutcome {
                operation_id,
                project_key: self.actor.project_key.clone(),
                actor: self.actor.actor.clone(),
                thread_id,
                mission_id: context.mission_id.clone(),
                task_id,
                paths,
                state: CoordinationDeliveryState::Unavailable,
                granted_paths: Vec::new(),
                conflicting_paths: Vec::new(),
                expires_at: None,
                replay_id: None,
                outbox_entry_path: None,
                detail: Some(err.to_string()),
            },
        }
    }

    /// Core coordinated send with bound identities, single-retry on pre-submit
    /// failures, authoritative lookup reconciliation on ambiguous post-submit
    /// failures, and bounded redacted durable outbox persistence.
    pub fn emit_coordinated_event_at(
        &self,
        now_ms: i64,
        mut request: CoordinationEventRequest,
        source_operation: SourceOperation,
        importance: OutboxImportance,
    ) -> CoordinatedDispatchReport {
        let recipients = canonicalize_recipients(&request.recipients);
        let thread_id = request.context.canonical_thread_id();
        request.context.thread_id = Some(thread_id.clone());
        let task_id = request
            .context
            .bead_id
            .clone()
            .or_else(|| request.context.assignment_id.clone());

        let Some(transport) = &self.transport else {
            let outcomes = recipients
                .into_iter()
                .map(|recipient| {
                    let operation_id = derive_mission_operation_id(
                        &self.actor.project_key,
                        &self.actor.actor,
                        &request.context,
                        request.kind,
                        &recipient,
                    );
                    CoordinatedOperationOutcome {
                        operation_id,
                        project_key: self.actor.project_key.clone(),
                        actor: self.actor.actor.clone(),
                        recipient,
                        thread_id: thread_id.clone(),
                        mission_id: request.context.mission_id.clone(),
                        task_id: task_id.clone(),
                        event_kind: request.kind,
                        ack_required: request.ack_required,
                        state: CoordinationDeliveryState::Disabled,
                        message_id: None,
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: Some("agent-mail coordination is disabled".to_owned()),
                    }
                })
                .collect();
            return CoordinatedDispatchReport {
                feature_enabled: false,
                transport_available: false,
                outcomes,
            };
        };

        let transport_available = transport.is_available();
        let subject = render_subject(
            &request.context.mission_id,
            request.kind,
            request.summary.trim(),
        );
        let created_at = ms_to_utc(now_ms).to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut outcomes = Vec::with_capacity(recipients.len());

        for recipient in recipients {
            let operation_id = derive_mission_operation_id(
                &self.actor.project_key,
                &self.actor.actor,
                &request.context,
                request.kind,
                &recipient,
            );
            let mut metadata = request.metadata.clone();
            metadata.insert("project_key".to_owned(), self.actor.project_key.clone());
            metadata.insert("actor".to_owned(), self.actor.actor.clone());
            metadata.insert("operation_id".to_owned(), operation_id.clone());
            metadata.insert("thread_id".to_owned(), thread_id.clone());
            if let Some(task) = &task_id {
                metadata.insert("task_id".to_owned(), task.clone());
            }

            let envelope = CoordinationEnvelope {
                version: COORDINATION_ENVELOPE_VERSION,
                event_kind: request.kind,
                ack_required: request.ack_required,
                emitted_at_ms: now_ms,
                reason_code: request.reason_code.clone(),
                error_code: request.error_code.clone(),
                context: request.context.clone(),
                metadata,
            };
            let serialized_envelope = serde_json::to_string(&envelope).unwrap_or_default();
            let full_body = render_body(request.body.trim(), &serialized_envelope);

            let send_req = MissionMailSendRequest {
                project_key: self.actor.project_key.clone(),
                actor: self.actor.actor.clone(),
                to: recipient.clone(),
                thread_id: thread_id.clone(),
                subject: subject.clone(),
                body: full_body.clone(),
                ack_required: request.ack_required,
                operation_id: operation_id.clone(),
                mission_id: request.context.mission_id.clone(),
                task_id: task_id.clone(),
            };

            let outcome = self.dispatch_single_with_outbox(
                transport,
                &send_req,
                &envelope,
                &serialized_envelope,
                request.body.trim(),
                source_operation,
                importance,
                &created_at,
            );
            outcomes.push(outcome);
        }

        CoordinatedDispatchReport {
            feature_enabled: true,
            transport_available,
            outcomes,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_single_with_outbox(
        &self,
        transport: &T,
        send_req: &MissionMailSendRequest,
        envelope: &CoordinationEnvelope,
        serialized_envelope: &str,
        human_body: &str,
        source_operation: SourceOperation,
        importance: OutboxImportance,
        created_at: &str,
    ) -> CoordinatedOperationOutcome {
        let mut last_error: Option<MissionMailSendError> = None;
        let mut retry_count = 0u32;
        let max_attempts = 1 + self.retry_policy.retry_limit();

        let mut attempt = 0u32;
        while attempt < max_attempts {
            match transport.send_coordination_message(send_req) {
                Ok(message_id) => {
                    let state = if send_req.ack_required {
                        CoordinationDeliveryState::DeliveredPendingAck
                    } else {
                        CoordinationDeliveryState::Acknowledged
                    };
                    return CoordinatedOperationOutcome {
                        operation_id: send_req.operation_id.clone(),
                        project_key: send_req.project_key.clone(),
                        actor: send_req.actor.clone(),
                        recipient: send_req.to.clone(),
                        thread_id: send_req.thread_id.clone(),
                        mission_id: send_req.mission_id.clone(),
                        task_id: send_req.task_id.clone(),
                        event_kind: envelope.event_kind,
                        ack_required: send_req.ack_required,
                        state,
                        message_id: Some(message_id),
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: None,
                    };
                }
                Err(err) if err.is_revoked() => {
                    return CoordinatedOperationOutcome {
                        operation_id: send_req.operation_id.clone(),
                        project_key: send_req.project_key.clone(),
                        actor: send_req.actor.clone(),
                        recipient: send_req.to.clone(),
                        thread_id: send_req.thread_id.clone(),
                        mission_id: send_req.mission_id.clone(),
                        task_id: send_req.task_id.clone(),
                        event_kind: envelope.event_kind,
                        ack_required: send_req.ack_required,
                        state: CoordinationDeliveryState::NeedsFreshDecision,
                        message_id: None,
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: Some(redact_outbox_text(err.detail(), MAX_BODY_PREVIEW_BYTES)),
                    };
                }
                Err(err) if err.is_ambiguous() => {
                    // Never blindly retry an ambiguous post-submit failure:
                    // reconcile via authoritative lookup first!
                    match transport.lookup_operation(
                        &send_req.project_key,
                        &send_req.operation_id,
                        Some(&send_req.thread_id),
                        &send_req.to,
                    ) {
                        MissionOperationLookup::Found {
                            message_id,
                            acknowledged,
                        } => {
                            let state = if acknowledged || !send_req.ack_required {
                                CoordinationDeliveryState::Acknowledged
                            } else {
                                CoordinationDeliveryState::DeliveredPendingAck
                            };
                            return CoordinatedOperationOutcome {
                                operation_id: send_req.operation_id.clone(),
                                project_key: send_req.project_key.clone(),
                                actor: send_req.actor.clone(),
                                recipient: send_req.to.clone(),
                                thread_id: send_req.thread_id.clone(),
                                mission_id: send_req.mission_id.clone(),
                                task_id: send_req.task_id.clone(),
                                event_kind: envelope.event_kind,
                                ack_required: send_req.ack_required,
                                state,
                                message_id: Some(message_id),
                                replay_id: None,
                                outbox_entry_path: None,
                                detail: Some(
                                    "reconciled via authoritative operation lookup after ambiguous transport interruption".to_owned(),
                                ),
                            };
                        }
                        MissionOperationLookup::NotFound => {
                            // Server confirmed absence; allowed to execute remaining retry.
                            last_error =
                                Some(MissionMailSendError::Unavailable(err.detail().to_owned()));
                            retry_count = attempt;
                            attempt += 1;
                        }
                        MissionOperationLookup::Unsupported { reason } => {
                            // No authoritative lookup: persist as AmbiguousAfterSubmit
                            // and DO NOT duplicate delivery!
                            last_error = Some(MissionMailSendError::AmbiguousAfterSubmit(format!(
                                "{}; lookup unavailable: {reason}",
                                err.detail()
                            )));
                            retry_count = self.retry_policy.retry_limit();
                            break;
                        }
                    }
                }
                Err(err) => {
                    last_error = Some(err);
                    retry_count = attempt;
                    attempt += 1;
                }
            }
        }

        let err = last_error.unwrap_or_else(|| {
            MissionMailSendError::Unavailable("agent_mail transport failed".to_owned())
        });
        let certainty = if err.is_ambiguous() {
            OutboxOutcomeCertainty::AmbiguousAfterSubmit
        } else {
            OutboxOutcomeCertainty::NotSubmitted
        };
        let redacted_subject = redact_outbox_text(&send_req.subject, MAX_SUBJECT_BYTES);
        let redacted_preview = redact_outbox_text(human_body, MAX_BODY_PREVIEW_BYTES);
        let redacted_summary = redact_outbox_text(err.detail(), MAX_BODY_PREVIEW_BYTES);
        let max_retained_usize = usize::try_from(MAX_BODY_RETAINED_BYTES).unwrap_or(16 * 1024);
        let redacted_envelope_json = redact_outbox_text(
            serialized_envelope,
            max_retained_usize.saturating_sub(MAX_BODY_PREVIEW_BYTES + 64),
        );
        let replay_body_redacted = render_body(&redacted_preview, &redacted_envelope_json);
        let failure_class = match &err {
            MissionMailSendError::Unavailable(_) => {
                let classified = classify_agent_mail_failure(&redacted_summary);
                if classified == FailureClass::Unknown {
                    FailureClass::AgentMailUnavailable
                } else {
                    classified
                }
            }
            MissionMailSendError::PermissionRevoked(_) => FailureClass::ContactPermissionBlocked,
            MissionMailSendError::AmbiguousAfterSubmit(_) => {
                let classified = classify_agent_mail_failure(&redacted_summary);
                if classified == FailureClass::Unknown {
                    FailureClass::Timeout
                } else {
                    classified
                }
            }
            MissionMailSendError::RejectedBeforeSubmit(_) => {
                let classified = classify_agent_mail_failure(&redacted_summary);
                if classified == FailureClass::Unknown {
                    FailureClass::ApiError
                } else {
                    classified
                }
            }
        };

        let bounded_body_for_digest = if send_req.body.len() > max_retained_usize {
            &send_req.body[..send_req.body.floor_char_boundary(max_retained_usize)]
        } else {
            send_req.body.as_str()
        };

        let write_req = AgentMailOutboxWriteRequest {
            agent: self.actor.to_outbox_agent(),
            thread_id: Some(send_req.thread_id.clone()),
            recipients: OutboxRecipients {
                to: vec![send_req.to.clone()],
                cc: Vec::new(),
                bcc: Vec::new(),
            },
            subject: redacted_subject.clone(),
            body_markdown: bounded_body_for_digest.to_owned(),
            body_preview_redacted: Some(redacted_preview),
            importance,
            ack_required: send_req.ack_required,
            attachments: Vec::new(),
            source_operation,
            reservation_intent: None,
            beads_fallback: None,
            created_at: created_at.to_owned(),
        };
        let failure = AgentMailOutboxFailure {
            class: failure_class,
            summary: redacted_summary.clone(),
            retry_count: retry_count.max(self.retry_policy.retry_limit()),
            last_attempt_at: created_at.to_owned(),
        };

        match build_queued_outbox_entry_with_policy(write_req, failure, self.retry_policy) {
            Ok(entry) => {
                let replay_id = entry.replay_id.clone();
                let rec_state = OutboxEntryReconciliationState {
                    replay_id: replay_id.clone(),
                    operation_id: send_req.operation_id.clone(),
                    project_key: send_req.project_key.clone(),
                    actor: send_req.actor.clone(),
                    mission_id: Some(send_req.mission_id.clone()),
                    task_id: send_req.task_id.clone(),
                    thread_id: Some(send_req.thread_id.clone()),
                    outcome_certainty: certainty,
                    reservation_expires_at: None,
                    reservation_superseded: false,
                    replay_subject_redacted: redacted_subject,
                    replay_body_redacted,
                    envelope_json_redacted: Some(redacted_envelope_json),
                };
                match self.outbox.enqueue(entry, rec_state) {
                    Ok(path) => CoordinatedOperationOutcome {
                        operation_id: send_req.operation_id.clone(),
                        project_key: send_req.project_key.clone(),
                        actor: send_req.actor.clone(),
                        recipient: send_req.to.clone(),
                        thread_id: send_req.thread_id.clone(),
                        mission_id: send_req.mission_id.clone(),
                        task_id: send_req.task_id.clone(),
                        event_kind: envelope.event_kind,
                        ack_required: send_req.ack_required,
                        state: if certainty == OutboxOutcomeCertainty::AmbiguousAfterSubmit {
                            CoordinationDeliveryState::AmbiguousUnresolved
                        } else {
                            CoordinationDeliveryState::Queued
                        },
                        message_id: None,
                        replay_id: Some(replay_id),
                        outbox_entry_path: Some(path.display().to_string()),
                        detail: Some(redacted_summary),
                    },
                    Err(store_err) => CoordinatedOperationOutcome {
                        operation_id: send_req.operation_id.clone(),
                        project_key: send_req.project_key.clone(),
                        actor: send_req.actor.clone(),
                        recipient: send_req.to.clone(),
                        thread_id: send_req.thread_id.clone(),
                        mission_id: send_req.mission_id.clone(),
                        task_id: send_req.task_id.clone(),
                        event_kind: envelope.event_kind,
                        ack_required: send_req.ack_required,
                        state: CoordinationDeliveryState::Unavailable,
                        message_id: None,
                        replay_id: None,
                        outbox_entry_path: None,
                        detail: Some(store_err.to_string()),
                    },
                }
            }
            Err(writer_err) => CoordinatedOperationOutcome {
                operation_id: send_req.operation_id.clone(),
                project_key: send_req.project_key.clone(),
                actor: send_req.actor.clone(),
                recipient: send_req.to.clone(),
                thread_id: send_req.thread_id.clone(),
                mission_id: send_req.mission_id.clone(),
                task_id: send_req.task_id.clone(),
                event_kind: envelope.event_kind,
                ack_required: send_req.ack_required,
                state: CoordinationDeliveryState::Unavailable,
                message_id: None,
                replay_id: None,
                outbox_entry_path: None,
                detail: Some(writer_err.to_string()),
            },
        }
    }

    /// Poll `self.actor`'s inbox for unread ack-required mission messages in this
    /// project, call `transport.ack_message`, and emit bound `Acknowledgement`
    /// envelopes preserving thread, project, actor, task, and operation IDs.
    pub fn poll_and_acknowledge_at(&self, now_ms: i64, note: &str) -> CoordinatedAckReport {
        let Some(transport) = &self.transport else {
            return CoordinatedAckReport {
                feature_enabled: false,
                ..CoordinatedAckReport::default()
            };
        };

        let inbox = transport.fetch_inbox_for_project(&self.actor.actor, &self.actor.project_key);
        let mut parse_failures = Vec::new();
        let mut pending = Vec::new();
        for message in &inbox {
            match parse_envelope_from_body(&message.body) {
                Ok(envelope) => {
                    if !message.read
                        && envelope.ack_required
                        && envelope.event_kind != CoordinationEventKind::Acknowledgement
                    {
                        pending.push((message, envelope));
                    }
                }
                Err(error) => {
                    if message.body.contains(COORDINATION_ENVELOPE_MARKER) {
                        parse_failures.push(CoordinationParseFailure {
                            message_id: message.id.clone(),
                            subject: message.subject.clone(),
                            error,
                        });
                    }
                }
            }
        }

        let mut report = CoordinatedAckReport {
            feature_enabled: true,
            pending_found: pending.len(),
            acknowledged: Vec::new(),
            unresolved: Vec::new(),
            parse_failures,
        };

        for (message, envelope) in pending {
            let msg_id = message.id.clone().unwrap_or_else(|| "unknown".to_owned());
            let thread_id = envelope.context.canonical_thread_id();
            let orig_op_id = envelope.metadata.get("operation_id").cloned();
            let reply_to = message
                .from
                .clone()
                .or_else(|| envelope.metadata.get("actor").cloned());

            if let Err(ack_err) = transport.ack_message(
                &self.actor.project_key,
                &self.actor.actor,
                &msg_id,
                Some(&thread_id),
                orig_op_id.as_deref(),
            ) {
                report.unresolved.push(CoordinatedOperationOutcome {
                    operation_id: orig_op_id.unwrap_or_else(|| msg_id.clone()),
                    project_key: self.actor.project_key.clone(),
                    actor: self.actor.actor.clone(),
                    recipient: reply_to.unwrap_or_else(|| "<missing>".to_owned()),
                    thread_id,
                    mission_id: envelope.context.mission_id.clone(),
                    task_id: envelope
                        .context
                        .bead_id
                        .clone()
                        .or_else(|| envelope.context.assignment_id.clone()),
                    event_kind: CoordinationEventKind::Acknowledgement,
                    ack_required: false,
                    state: if ack_err.is_revoked() {
                        CoordinationDeliveryState::NeedsFreshDecision
                    } else {
                        CoordinationDeliveryState::Unavailable
                    },
                    message_id: Some(msg_id),
                    replay_id: None,
                    outbox_entry_path: None,
                    detail: Some(ack_err.detail().to_owned()),
                });
                continue;
            }

            let Some(reply_target) = reply_to.filter(|s| !s.trim().is_empty()) else {
                report.unresolved.push(CoordinatedOperationOutcome {
                    operation_id: orig_op_id.unwrap_or_else(|| msg_id.clone()),
                    project_key: self.actor.project_key.clone(),
                    actor: self.actor.actor.clone(),
                    recipient: "<missing>".to_owned(),
                    thread_id,
                    mission_id: envelope.context.mission_id.clone(),
                    task_id: envelope
                        .context
                        .bead_id
                        .clone()
                        .or_else(|| envelope.context.assignment_id.clone()),
                    event_kind: CoordinationEventKind::Acknowledgement,
                    ack_required: false,
                    state: CoordinationDeliveryState::Unavailable,
                    message_id: Some(msg_id),
                    replay_id: None,
                    outbox_entry_path: None,
                    detail: Some("missing sender on ack-required message".to_owned()),
                });
                continue;
            };

            let mut metadata = HashMap::new();
            metadata.insert("ack_for_message_id".to_owned(), msg_id.clone());
            metadata.insert("acknowledged_by".to_owned(), self.actor.actor.clone());
            if let Some(op_id) = orig_op_id {
                metadata.insert("ack_for_operation_id".to_owned(), op_id);
            }
            let mut ctx = envelope.context.clone();
            ctx.thread_id = Some(thread_id);
            let body = if note.trim().is_empty() {
                format!(
                    "{} acknowledged coordination message {msg_id}.",
                    self.actor.actor
                )
            } else {
                note.to_owned()
            };
            let dispatched = self.emit_coordinated_event_at(
                now_ms,
                CoordinationEventRequest {
                    kind: CoordinationEventKind::Acknowledgement,
                    summary: format!("ack {msg_id}"),
                    body,
                    recipients: vec![reply_target],
                    ack_required: false,
                    context: ctx,
                    reason_code: "mission.acknowledged".to_owned(),
                    error_code: None,
                    metadata,
                },
                SourceOperation::ReplyMessage,
                OutboxImportance::Normal,
            );
            for outcome in dispatched.outcomes {
                if outcome.state == CoordinationDeliveryState::Acknowledged {
                    report.acknowledged.push(outcome);
                } else {
                    report.unresolved.push(outcome);
                }
            }
        }

        report
    }

    /// Recover persisted outbox entries on restart, isolate corrupt files,
    /// enforce sender authority and reservation expiry/supersession gates,
    /// reconcile ambiguous post-submit outcomes before any replay, and replay
    /// only entries proven safe to deliver without duplication.
    pub fn recover_and_reconcile_outbox_at(
        &self,
        now_ms: i64,
        available_recipients: &[String],
        ack_available: bool,
    ) -> Result<OutboxReconciliationReport, AgentMailOutboxStoreError> {
        let recovered = self.outbox.recover()?;
        let now_utc = ms_to_utc(now_ms);
        let checked_at = now_utc.to_rfc3339_opts(SecondsFormat::Secs, true);
        let Some(transport) = &self.transport else {
            let outcomes = recovered
                .entries
                .iter()
                .map(|entry| OutboxReplayOutcome {
                    replay_id: entry.replay_id.clone(),
                    operation_id: recovered
                        .states
                        .get(&entry.replay_id)
                        .map(|s| s.operation_id.clone()),
                    source_operation: entry.source_operation,
                    previous_state: entry.state,
                    new_state: entry.state,
                    delivery_state: CoordinationDeliveryState::Disabled,
                    delivered_message_id: entry
                        .replay_receipt
                        .as_ref()
                        .and_then(|r| r.delivered_message_id.clone()),
                    detail: "agent-mail coordination is disabled; outbox inspected read-only"
                        .to_owned(),
                })
                .collect();
            return Ok(OutboxReconciliationReport {
                feature_enabled: false,
                recovered_valid: recovered.entries.len(),
                corrupt_entries: recovered.corrupt_entries,
                outcomes,
            });
        };

        let recovered_valid = recovered.entries.len();
        let mut outcomes = Vec::new();
        for entry in recovered.entries {
            if !matches!(
                entry.state,
                OutboxState::Queued | OutboxState::ReplayDryRunOk
            ) {
                continue;
            }
            let prev_state = entry.state;
            let state = recovered.states.get(&entry.replay_id).cloned();
            let op_id = state.as_ref().map(|s| s.operation_id.clone());

            // Gate 1: Verify sender authority before ANY replay or claim.
            if let MissionSenderAuthority::Revoked { reason } =
                transport.verify_sender_authority(&entry.agent.project_key, &entry.agent.name)
            {
                let summary = redact_outbox_text(
                    &format!("replay refused: sender authority revoked ({reason})"),
                    MAX_BODY_PREVIEW_BYTES,
                );
                let updated = mark_outbox_entry_replay_failed(entry, checked_at.clone(), &summary)?;
                self.outbox.update_entry(updated.clone(), state)?;
                outcomes.push(OutboxReplayOutcome {
                    replay_id: updated.replay_id,
                    operation_id: op_id,
                    source_operation: updated.source_operation,
                    previous_state: prev_state,
                    new_state: updated.state,
                    delivery_state: CoordinationDeliveryState::NeedsFreshDecision,
                    delivered_message_id: None,
                    detail: summary,
                });
                continue;
            }

            // Gate 2: Expired or superseded reservations MUST NOT be silently replayed.
            if matches!(
                entry.source_operation,
                SourceOperation::FileReservation | SourceOperation::ReleaseReservation
            ) {
                let expired = is_reservation_expired(&entry, state.as_ref(), now_utc);
                let superseded = state.as_ref().is_some_and(|s| s.reservation_superseded);
                if expired || superseded {
                    let reason = if superseded {
                        "reservation intent superseded; fresh decision required"
                    } else {
                        "reservation intent expired before replay; fresh decision required"
                    };
                    let updated = mark_outbox_entry_superseded(entry, reason)?;
                    let mut next_state = state;
                    if let Some(s) = &mut next_state {
                        s.reservation_superseded = true;
                    }
                    self.outbox.update_entry(updated.clone(), next_state)?;
                    outcomes.push(OutboxReplayOutcome {
                        replay_id: updated.replay_id,
                        operation_id: op_id,
                        source_operation: updated.source_operation,
                        previous_state: prev_state,
                        new_state: updated.state,
                        delivery_state: CoordinationDeliveryState::NeedsFreshDecision,
                        delivered_message_id: None,
                        detail: reason.to_owned(),
                    });
                    continue;
                }
            }

            // Gate 3: Reconcile ambiguous post-submit outcomes BEFORE replaying.
            let mut reconciled_message_id: Option<String> = None;
            if state.as_ref().is_some_and(|s| {
                s.outcome_certainty == OutboxOutcomeCertainty::AmbiguousAfterSubmit
            }) {
                let recipient = entry
                    .recipients
                    .to
                    .first()
                    .map(String::as_str)
                    .unwrap_or("");
                let lookup_op = op_id.as_deref().unwrap_or(&entry.replay_id);
                match transport.lookup_operation(
                    &entry.agent.project_key,
                    lookup_op,
                    entry.thread_id.as_deref(),
                    recipient,
                ) {
                    MissionOperationLookup::Found { message_id, .. } => {
                        reconciled_message_id = Some(message_id);
                    }
                    MissionOperationLookup::NotFound => {
                        // Confirmed absent on server; safe to fall through to dry-run + replay.
                    }
                    MissionOperationLookup::Unsupported { reason } => {
                        // Keep unresolved when no authoritative lookup exists: NEVER duplicate!
                        outcomes.push(OutboxReplayOutcome {
                            replay_id: entry.replay_id,
                            operation_id: op_id,
                            source_operation: entry.source_operation,
                            previous_state: prev_state,
                            new_state: entry.state,
                            delivery_state: CoordinationDeliveryState::AmbiguousUnresolved,
                            delivered_message_id: None,
                            detail: format!(
                                "ambiguous post-submit entry kept unresolved without authoritative lookup: {reason}"
                            ),
                        });
                        continue;
                    }
                }
            }

            // Gate 4: Dry-run validation (also transitions directly to Replayed if
            // authoritative lookup already confirmed `reconciled_message_id`).
            let dry_run = AgentMailOutboxReplayDryRun {
                checked_at: checked_at.clone(),
                available_recipients: available_recipients.to_vec(),
                ack_available,
                available_attachment_paths: entry
                    .attachments
                    .iter()
                    .map(|a| a.path.clone())
                    .collect(),
                delivered_message_id: reconciled_message_id.clone(),
            };
            let checked_entry = dry_run_replay_outbox_entry(entry, &dry_run)?;
            if checked_entry.state == OutboxState::Replayed {
                let mut next_state = state;
                if let Some(s) = &mut next_state {
                    s.outcome_certainty = OutboxOutcomeCertainty::ConfirmedDelivered;
                }
                let delivered_id = checked_entry
                    .replay_receipt
                    .as_ref()
                    .and_then(|r| r.delivered_message_id.clone());
                self.outbox
                    .update_entry(checked_entry.clone(), next_state)?;
                outcomes.push(OutboxReplayOutcome {
                    replay_id: checked_entry.replay_id,
                    operation_id: op_id,
                    source_operation: checked_entry.source_operation,
                    previous_state: prev_state,
                    new_state: checked_entry.state,
                    delivery_state: CoordinationDeliveryState::Acknowledged,
                    delivered_message_id: delivered_id,
                    detail: "reconciled existing server delivery without duplicate replay"
                        .to_owned(),
                });
                continue;
            }
            if checked_entry.state != OutboxState::ReplayDryRunOk {
                let fail_detail = checked_entry
                    .replay_receipt
                    .as_ref()
                    .and_then(|r| r.failure_summary.clone())
                    .unwrap_or_else(|| "replay dry-run failed".to_owned());
                self.outbox.update_entry(checked_entry.clone(), state)?;
                outcomes.push(OutboxReplayOutcome {
                    replay_id: checked_entry.replay_id,
                    operation_id: op_id,
                    source_operation: checked_entry.source_operation,
                    previous_state: prev_state,
                    new_state: checked_entry.state,
                    delivery_state: CoordinationDeliveryState::NeedsFreshDecision,
                    delivered_message_id: None,
                    detail: fail_detail,
                });
                continue;
            }

            // Persist dry-run-ok state before attempting replay transport call.
            self.outbox
                .update_entry(checked_entry.clone(), state.clone())?;

            // Gate 5: Execute replay over transport.
            if checked_entry.source_operation == SourceOperation::FileReservation {
                let Some(intent) = checked_entry.reservation_intent.clone() else {
                    let failed = mark_outbox_entry_replay_failed(
                        checked_entry,
                        checked_at.clone(),
                        "missing reservation_intent for replay",
                    )?;
                    self.outbox.update_entry(failed.clone(), state)?;
                    outcomes.push(OutboxReplayOutcome {
                        replay_id: failed.replay_id,
                        operation_id: op_id,
                        source_operation: failed.source_operation,
                        previous_state: prev_state,
                        new_state: failed.state,
                        delivery_state: CoordinationDeliveryState::NeedsFreshDecision,
                        delivered_message_id: None,
                        detail: "missing reservation_intent for replay".to_owned(),
                    });
                    continue;
                };
                let res_req = MissionReservationRequest {
                    project_key: checked_entry.agent.project_key.clone(),
                    actor: checked_entry.agent.name.clone(),
                    mission_id: state
                        .as_ref()
                        .and_then(|s| s.mission_id.clone())
                        .unwrap_or_else(|| "mission".to_owned()),
                    task_id: state.as_ref().and_then(|s| s.task_id.clone()),
                    thread_id: checked_entry
                        .thread_id
                        .clone()
                        .unwrap_or_else(|| "mission".to_owned()),
                    paths: intent.paths,
                    exclusive: intent.exclusive,
                    ttl_seconds: intent.ttl_seconds,
                    reason: intent
                        .reason_preview_redacted
                        .unwrap_or_else(|| "reservation replay".to_owned()),
                    operation_id: op_id
                        .clone()
                        .unwrap_or_else(|| checked_entry.replay_id.clone()),
                };
                match transport.reserve_files(&res_req) {
                    MissionReservationTransportOutcome::Granted { .. } => {
                        let delivered_id = format!("res-{}", res_req.operation_id);
                        let replayed = mark_outbox_entry_replayed(
                            checked_entry,
                            checked_at.clone(),
                            delivered_id.clone(),
                        )?;
                        let mut next_state = state;
                        if let Some(s) = &mut next_state {
                            s.outcome_certainty = OutboxOutcomeCertainty::ConfirmedDelivered;
                        }
                        self.outbox.update_entry(replayed.clone(), next_state)?;
                        outcomes.push(OutboxReplayOutcome {
                            replay_id: replayed.replay_id,
                            operation_id: op_id,
                            source_operation: replayed.source_operation,
                            previous_state: prev_state,
                            new_state: replayed.state,
                            delivery_state: CoordinationDeliveryState::Acknowledged,
                            delivered_message_id: Some(delivered_id),
                            detail: "reservation replayed and granted".to_owned(),
                        });
                    }
                    MissionReservationTransportOutcome::Conflict { conflicting_paths } => {
                        let summary = redact_outbox_text(
                            &format!(
                                "reservation replay conflict on {}",
                                conflicting_paths.join(",")
                            ),
                            MAX_BODY_PREVIEW_BYTES,
                        );
                        let failed = mark_outbox_entry_replay_failed(
                            checked_entry,
                            checked_at.clone(),
                            &summary,
                        )?;
                        self.outbox.update_entry(failed.clone(), state)?;
                        outcomes.push(OutboxReplayOutcome {
                            replay_id: failed.replay_id,
                            operation_id: op_id,
                            source_operation: failed.source_operation,
                            previous_state: prev_state,
                            new_state: failed.state,
                            delivery_state: CoordinationDeliveryState::NeedsFreshDecision,
                            delivered_message_id: None,
                            detail: summary,
                        });
                    }
                    MissionReservationTransportOutcome::PermissionRevoked(msg)
                    | MissionReservationTransportOutcome::Unavailable(msg)
                    | MissionReservationTransportOutcome::AmbiguousAfterSubmit(msg) => {
                        let summary = redact_outbox_text(&msg, MAX_BODY_PREVIEW_BYTES);
                        let failed = mark_outbox_entry_replay_failed(
                            checked_entry,
                            checked_at.clone(),
                            &summary,
                        )?;
                        self.outbox.update_entry(failed.clone(), state)?;
                        outcomes.push(OutboxReplayOutcome {
                            replay_id: failed.replay_id,
                            operation_id: op_id,
                            source_operation: failed.source_operation,
                            previous_state: prev_state,
                            new_state: failed.state,
                            delivery_state: CoordinationDeliveryState::NeedsFreshDecision,
                            delivered_message_id: None,
                            detail: summary,
                        });
                    }
                }
                continue;
            }

            let recipient = checked_entry
                .recipients
                .to
                .first()
                .cloned()
                .unwrap_or_default();
            let replay_subject = state
                .as_ref()
                .map(|s| s.replay_subject_redacted.clone())
                .unwrap_or_else(|| checked_entry.subject.clone());
            let replay_body = state
                .as_ref()
                .map(|s| s.replay_body_redacted.clone())
                .unwrap_or_else(|| {
                    checked_entry
                        .body_policy
                        .body_preview_redacted
                        .clone()
                        .unwrap_or_else(|| {
                            format!(
                                "Outbox replay digest {}",
                                checked_entry.body_policy.body_sha256
                            )
                        })
                });
            let replay_send_req = MissionMailSendRequest {
                project_key: checked_entry.agent.project_key.clone(),
                actor: checked_entry.agent.name.clone(),
                to: recipient,
                thread_id: checked_entry
                    .thread_id
                    .clone()
                    .unwrap_or_else(|| "mission".to_owned()),
                subject: replay_subject,
                body: replay_body,
                ack_required: checked_entry.ack_required,
                operation_id: op_id
                    .clone()
                    .unwrap_or_else(|| checked_entry.replay_id.clone()),
                mission_id: state
                    .as_ref()
                    .and_then(|s| s.mission_id.clone())
                    .unwrap_or_else(|| "mission".to_owned()),
                task_id: state.as_ref().and_then(|s| s.task_id.clone()),
            };

            match transport.send_coordination_message(&replay_send_req) {
                Ok(message_id) => {
                    let replayed = mark_outbox_entry_replayed(
                        checked_entry,
                        checked_at.clone(),
                        message_id.clone(),
                    )?;
                    let mut next_state = state;
                    if let Some(s) = &mut next_state {
                        s.outcome_certainty = OutboxOutcomeCertainty::ConfirmedDelivered;
                    }
                    self.outbox.update_entry(replayed.clone(), next_state)?;
                    outcomes.push(OutboxReplayOutcome {
                        replay_id: replayed.replay_id,
                        operation_id: op_id,
                        source_operation: replayed.source_operation,
                        previous_state: prev_state,
                        new_state: replayed.state,
                        delivery_state: if replayed.ack_required {
                            CoordinationDeliveryState::DeliveredPendingAck
                        } else {
                            CoordinationDeliveryState::Acknowledged
                        },
                        delivered_message_id: Some(message_id),
                        detail: "replayed outbox entry cleanly".to_owned(),
                    });
                }
                Err(err) if err.is_ambiguous() => {
                    let mut next_state = state;
                    if let Some(s) = &mut next_state {
                        s.outcome_certainty = OutboxOutcomeCertainty::AmbiguousAfterSubmit;
                    }
                    self.outbox
                        .update_entry(checked_entry.clone(), next_state)?;
                    outcomes.push(OutboxReplayOutcome {
                        replay_id: checked_entry.replay_id,
                        operation_id: op_id,
                        source_operation: checked_entry.source_operation,
                        previous_state: prev_state,
                        new_state: checked_entry.state,
                        delivery_state: CoordinationDeliveryState::AmbiguousUnresolved,
                        delivered_message_id: None,
                        detail: redact_outbox_text(err.detail(), MAX_BODY_PREVIEW_BYTES),
                    });
                }
                Err(err) => {
                    let summary = redact_outbox_text(err.detail(), MAX_BODY_PREVIEW_BYTES);
                    let failed = mark_outbox_entry_replay_failed(
                        checked_entry,
                        checked_at.clone(),
                        &summary,
                    )?;
                    self.outbox.update_entry(failed.clone(), state)?;
                    outcomes.push(OutboxReplayOutcome {
                        replay_id: failed.replay_id,
                        operation_id: op_id,
                        source_operation: failed.source_operation,
                        previous_state: prev_state,
                        new_state: failed.state,
                        delivery_state: if err.is_revoked() {
                            CoordinationDeliveryState::NeedsFreshDecision
                        } else {
                            CoordinationDeliveryState::Unavailable
                        },
                        delivered_message_id: None,
                        detail: summary,
                    });
                }
            }
        }

        Ok(OutboxReconciliationReport {
            feature_enabled: true,
            recovered_valid,
            corrupt_entries: recovered.corrupt_entries,
            outcomes,
        })
    }
}

fn ms_to_utc(now_ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(now_ms).unwrap_or_else(Utc::now)
}

fn is_reservation_expired(
    entry: &AgentMailOutboxEntry,
    state: Option<&OutboxEntryReconciliationState>,
    now_utc: DateTime<Utc>,
) -> bool {
    if let Some(expires_str) = state.and_then(|s| s.reservation_expires_at.as_deref())
        && let Ok(expires_at) = DateTime::parse_from_rfc3339(expires_str)
    {
        return now_utc >= expires_at.with_timezone(&Utc);
    }
    if let (Some(intent), Ok(created)) = (
        entry.reservation_intent.as_ref(),
        DateTime::parse_from_rfc3339(&entry.created_at),
    ) {
        let ttl_i64 = i64::try_from(intent.ttl_seconds).unwrap_or(i64::MAX);
        let expires_at = created.with_timezone(&Utc) + ChronoDuration::seconds(ttl_i64);
        return now_utc >= expires_at;
    }
    false
}

#[cfg(feature = "agent-mail")]
impl MissionMailTransport for crate::agent_mail_bridge::AgentMailBridge {
    fn send_message(&self, to: &str, subject: &str, body: &str) -> Result<String, String> {
        self.send_message(to, subject, body)
            .map(|id| id.as_str().to_string())
            .map_err(|err| err.to_string())
    }

    fn fetch_inbox(&self, agent_name: &str) -> Vec<CoordinationInboxMessage> {
        self.fetch_inbox(agent_name)
            .into_iter()
            .map(Into::into)
            .collect()
    }

    fn is_available(&self) -> bool {
        self.is_available()
    }

    fn send_coordination_message(
        &self,
        request: &MissionMailSendRequest,
    ) -> Result<String, MissionMailSendError> {
        let bridge_req = crate::agent_mail_bridge::BridgeSendRequest {
            project_key: Some(request.project_key.clone()),
            from: Some(request.actor.clone()),
            to: request.to.clone(),
            thread_id: Some(request.thread_id.clone()),
            subject: request.subject.clone(),
            body: request.body.clone(),
            ack_required: request.ack_required,
            operation_id: Some(request.operation_id.clone()),
            mission_id: Some(request.mission_id.clone()),
            task_id: request.task_id.clone(),
        };
        self.send_message_detailed(&bridge_req)
            .map(|id| id.as_str().to_owned())
            .map_err(|err| match err {
                crate::agent_mail_bridge::AgentMailBridgeSendError::Unavailable(m) => {
                    MissionMailSendError::Unavailable(m)
                }
                crate::agent_mail_bridge::AgentMailBridgeSendError::PermissionDenied(m) => {
                    MissionMailSendError::PermissionRevoked(m)
                }
                crate::agent_mail_bridge::AgentMailBridgeSendError::RejectedBeforeSubmit(m) => {
                    MissionMailSendError::RejectedBeforeSubmit(m)
                }
                crate::agent_mail_bridge::AgentMailBridgeSendError::AmbiguousOutcome(m) => {
                    MissionMailSendError::AmbiguousAfterSubmit(m)
                }
            })
    }

    fn fetch_inbox_for_project(
        &self,
        agent_name: &str,
        project_key: &str,
    ) -> Vec<CoordinationInboxMessage> {
        self.fetch_inbox_for_project(agent_name, Some(project_key))
            .into_iter()
            .map(Into::into)
            .collect()
    }

    fn lookup_operation(
        &self,
        project_key: &str,
        operation_id: &str,
        thread_id: Option<&str>,
        recipient: &str,
    ) -> MissionOperationLookup {
        match self.lookup_operation(project_key, operation_id, thread_id, recipient) {
            crate::agent_mail_bridge::BridgeOperationLookup::Found {
                message_id,
                acknowledged,
            } => MissionOperationLookup::Found {
                message_id,
                acknowledged,
            },
            crate::agent_mail_bridge::BridgeOperationLookup::NotFound => {
                MissionOperationLookup::NotFound
            }
            crate::agent_mail_bridge::BridgeOperationLookup::Unsupported { reason } => {
                MissionOperationLookup::Unsupported { reason }
            }
        }
    }

    fn verify_sender_authority(&self, project_key: &str, actor: &str) -> MissionSenderAuthority {
        match self.verify_sender_authority(project_key, actor) {
            crate::agent_mail_bridge::BridgeSenderAuthority::Active => {
                MissionSenderAuthority::Active
            }
            crate::agent_mail_bridge::BridgeSenderAuthority::Revoked { reason } => {
                MissionSenderAuthority::Revoked { reason }
            }
            crate::agent_mail_bridge::BridgeSenderAuthority::Unknown { reason } => {
                MissionSenderAuthority::Unknown { reason }
            }
        }
    }

    fn reserve_files(
        &self,
        request: &MissionReservationRequest,
    ) -> MissionReservationTransportOutcome {
        let bridge_req = crate::agent_mail_bridge::BridgeReservationRequest {
            project_key: request.project_key.clone(),
            actor: request.actor.clone(),
            paths: request.paths.clone(),
            exclusive: request.exclusive,
            ttl_seconds: request.ttl_seconds,
            reason: request.reason.clone(),
            operation_id: request.operation_id.clone(),
        };
        match self.reserve_files_detailed(&bridge_req) {
            crate::agent_mail_bridge::BridgeReservationOutcome::Granted {
                granted,
                expires_at,
            } => MissionReservationTransportOutcome::Granted {
                granted,
                expires_at,
            },
            crate::agent_mail_bridge::BridgeReservationOutcome::Conflict { conflicts } => {
                MissionReservationTransportOutcome::Conflict {
                    conflicting_paths: conflicts.into_iter().map(|c| c.path).collect(),
                }
            }
            crate::agent_mail_bridge::BridgeReservationOutcome::PermissionDenied(m) => {
                MissionReservationTransportOutcome::PermissionRevoked(m)
            }
            crate::agent_mail_bridge::BridgeReservationOutcome::Unavailable(m) => {
                MissionReservationTransportOutcome::Unavailable(m)
            }
            crate::agent_mail_bridge::BridgeReservationOutcome::AmbiguousOutcome(m) => {
                MissionReservationTransportOutcome::AmbiguousAfterSubmit(m)
            }
        }
    }

    fn ack_message(
        &self,
        project_key: &str,
        actor: &str,
        message_id: &str,
        thread_id: Option<&str>,
        operation_id: Option<&str>,
    ) -> Result<(), MissionMailSendError> {
        self.ack_message(project_key, actor, message_id, thread_id, operation_id)
            .map_err(|err| match err {
                crate::agent_mail_bridge::AgentMailBridgeSendError::Unavailable(m) => {
                    MissionMailSendError::Unavailable(m)
                }
                crate::agent_mail_bridge::AgentMailBridgeSendError::PermissionDenied(m) => {
                    MissionMailSendError::PermissionRevoked(m)
                }
                crate::agent_mail_bridge::AgentMailBridgeSendError::RejectedBeforeSubmit(m) => {
                    MissionMailSendError::RejectedBeforeSubmit(m)
                }
                crate::agent_mail_bridge::AgentMailBridgeSendError::AmbiguousOutcome(m) => {
                    MissionMailSendError::AmbiguousAfterSubmit(m)
                }
            })
    }
}

#[cfg(feature = "agent-mail")]
impl From<crate::agent_mail_bridge::MailMessage> for CoordinationInboxMessage {
    fn from(message: crate::agent_mail_bridge::MailMessage) -> Self {
        let ack_required = message
            .extra
            .get("ack_required")
            .and_then(serde_json::Value::as_bool);
        let thread_id = message
            .extra
            .get("thread_id")
            .or_else(|| message.extra.get("thread"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);

        Self {
            id: message.id,
            from: message.from,
            subject: message.subject,
            body: message.body,
            read: message.read,
            thread_id,
            timestamp: message.timestamp,
            ack_required,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::RefCell;
    use std::collections::HashSet;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct SentRecord {
        to: String,
        subject: String,
        body: String,
    }

    #[derive(Default)]
    struct MockTransport {
        sent: RefCell<Vec<SentRecord>>,
        inbox: RefCell<HashMap<String, Vec<CoordinationInboxMessage>>>,
        failing_recipients: RefCell<HashSet<String>>,
        next_id: RefCell<u64>,
    }

    impl MockTransport {
        fn fail_for(&self, recipient: &str) {
            self.failing_recipients
                .borrow_mut()
                .insert(recipient.to_string());
        }

        fn push_inbox(&self, agent_name: &str, message: CoordinationInboxMessage) {
            self.inbox
                .borrow_mut()
                .entry(agent_name.to_string())
                .or_default()
                .push(message);
        }

        fn sent(&self) -> Vec<SentRecord> {
            self.sent.borrow().clone()
        }
    }

    impl MissionMailTransport for MockTransport {
        fn send_message(&self, to: &str, subject: &str, body: &str) -> Result<String, String> {
            if self.failing_recipients.borrow().contains(to) {
                return Err("mock transport failure".to_string());
            }

            let mut next = self.next_id.borrow_mut();
            *next += 1;
            let id = format!("msg-{}", *next);
            self.sent.borrow_mut().push(SentRecord {
                to: to.to_string(),
                subject: subject.to_string(),
                body: body.to_string(),
            });
            Ok(id)
        }

        fn fetch_inbox(&self, agent_name: &str) -> Vec<CoordinationInboxMessage> {
            self.inbox
                .borrow()
                .get(agent_name)
                .cloned()
                .unwrap_or_default()
        }
    }

    fn sample_context() -> MissionCoordinationContext {
        MissionCoordinationContext {
            mission_id: "ft-3681t.3.4".to_string(),
            fleet_id: Some("fleet-alpha".to_string()),
            bead_id: Some("ft-3681t.3.4".to_string()),
            assignment_id: Some("assignment-1".to_string()),
            thread_id: None,
            correlation_id: "corr-123".to_string(),
            scenario_id: Some("scn-001".to_string()),
        }
    }

    #[test]
    fn canonical_thread_id_is_stable_and_sanitized() {
        let context = sample_context();
        assert_eq!(
            context.canonical_thread_id(),
            "mission-ft-3681t-3-4-fleet-alpha-ft-3681t-3-4"
        );
    }

    #[test]
    fn emit_event_deduplicates_recipients_and_tracks_delivery() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);

        let report = kernel.emit_event_at(
            10_000,
            CoordinationEventRequest {
                kind: CoordinationEventKind::StartNotice,
                summary: "start".to_string(),
                body: "mission started".to_string(),
                recipients: vec![
                    "AgentB".to_string(),
                    "AgentA".to_string(),
                    "AgentB".to_string(),
                    "   ".to_string(),
                ],
                ack_required: true,
                context: sample_context(),
                reason_code: "mission.start_notice".to_string(),
                error_code: None,
                metadata: HashMap::new(),
            },
        );

        assert_eq!(report.attempted, 2);
        assert_eq!(report.delivered.len(), 2);
        assert!(report.failed.is_empty());
        assert!(report.delivered.iter().all(|item| item.ack_required));
        assert!(
            report
                .delivered
                .iter()
                .all(|item| item.ack_deadline_ms == Some(310_000))
        );
    }

    #[test]
    fn emit_event_collects_partial_transport_failures() {
        let transport = MockTransport::default();
        transport.fail_for("AgentB");
        let kernel = MissionAgentMailKernel::new(transport);

        let report = kernel.emit_progress_update_at(
            20_000,
            vec!["AgentA".to_string(), "AgentB".to_string()],
            sample_context(),
            "progress",
            "slice 1 complete",
        );

        assert_eq!(report.attempted, 2);
        assert_eq!(report.delivered.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].recipient, "AgentB");
    }

    #[test]
    fn emit_conflict_signals_maps_deconfliction_payloads() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);
        let context = sample_context();

        let conflict_report = ConflictDetectionReport {
            cycle_id: 7,
            detected_at_ms: 50_000,
            conflicts: vec![crate::mission_loop::AssignmentConflict {
                conflict_id: "conflict-1".to_string(),
                conflict_type: crate::mission_loop::ConflictType::ConcurrentBeadClaim,
                involved_agents: vec!["AgentA".to_string(), "AgentB".to_string()],
                involved_beads: vec!["ft-3681t.3.4".to_string()],
                conflicting_paths: Vec::new(),
                detected_at_ms: 50_000,
                resolution: crate::mission_loop::ConflictResolution::PendingManualResolution,
                reason_code: "concurrent_bead_claim".to_string(),
                error_code: "FTM2002".to_string(),
            }],
            messages: vec![crate::mission_loop::DeconflictionMessage {
                recipient: "AgentA".to_string(),
                subject: "contention".to_string(),
                body: "Resolve claim collision".to_string(),
                thread_id: "ft-3681t.3.4".to_string(),
                importance: "high".to_string(),
                conflict_id: "conflict-1".to_string(),
            }],
            auto_resolved_count: 0,
            pending_resolution_count: 1,
        };

        let report = kernel.emit_conflict_signals_at(50_010, &context, &conflict_report);
        assert_eq!(report.attempted, 1);
        assert_eq!(report.delivered.len(), 1);

        let sent = kernel.transport.sent();
        assert_eq!(sent.len(), 1);
        let parsed = parse_envelope_from_body(&sent[0].body).expect("envelope must parse");
        assert_eq!(parsed.event_kind, CoordinationEventKind::ContentionSignal);
        assert_eq!(parsed.reason_code, "concurrent_bead_claim");
        assert_eq!(parsed.error_code.as_deref(), Some("FTM2002"));
        assert_eq!(
            parsed.metadata.get("conflict_id").map(String::as_str),
            Some("conflict-1")
        );
    }

    #[test]
    fn consume_inbox_parses_and_reports_invalid_envelopes() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);

        let envelope = CoordinationEnvelope {
            version: 1,
            event_kind: CoordinationEventKind::StartNotice,
            ack_required: true,
            emitted_at_ms: 1000,
            reason_code: "mission.start_notice".to_string(),
            error_code: None,
            context: sample_context(),
            metadata: HashMap::new(),
        };
        let serialized = serde_json::to_string(&envelope).unwrap();

        kernel.transport.push_inbox(
            "AgentA",
            CoordinationInboxMessage {
                id: Some("m1".to_string()),
                from: Some("AgentLead".to_string()),
                subject: "start".to_string(),
                body: render_body("hello", &serialized),
                read: false,
                thread_id: Some("ft-3681t.3.4".to_string()),
                timestamp: None,
                ack_required: Some(true),
            },
        );
        kernel.transport.push_inbox(
            "AgentA",
            CoordinationInboxMessage {
                id: Some("m2".to_string()),
                from: Some("AgentLead".to_string()),
                subject: "bad".to_string(),
                body: format!("{COORDINATION_ENVELOPE_MARKER}\n{{bad json}}"),
                read: false,
                thread_id: None,
                timestamp: None,
                ack_required: None,
            },
        );

        let report = kernel.consume_inbox("AgentA");
        assert_eq!(report.raw_count, 2);
        assert_eq!(report.parsed.len(), 1);
        assert_eq!(report.parse_failures.len(), 1);
    }

    #[test]
    fn collect_pending_acks_filters_read_and_ack_messages() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);

        let mut ctx = sample_context();
        ctx.thread_id = Some("ft-3681t.3.4".to_string());
        let mk_msg = |id: &str, kind: CoordinationEventKind, ack_required: bool, read: bool| {
            let envelope = CoordinationEnvelope {
                version: 1,
                event_kind: kind,
                ack_required,
                emitted_at_ms: 5000,
                reason_code: "mission.test".to_string(),
                error_code: None,
                context: ctx.clone(),
                metadata: HashMap::new(),
            };
            let serialized = serde_json::to_string(&envelope).unwrap();
            CoordinationInboxMessage {
                id: Some(id.to_string()),
                from: Some("Leader".to_string()),
                subject: "coordination".to_string(),
                body: render_body("body", &serialized),
                read,
                thread_id: Some("ft-3681t.3.4".to_string()),
                timestamp: None,
                ack_required: Some(ack_required),
            }
        };

        kernel.transport.push_inbox(
            "AgentA",
            mk_msg("m1", CoordinationEventKind::StartNotice, true, false),
        );
        kernel.transport.push_inbox(
            "AgentA",
            mk_msg("m2", CoordinationEventKind::Handoff, true, true),
        );
        kernel.transport.push_inbox(
            "AgentA",
            mk_msg("m3", CoordinationEventKind::ProgressUpdate, false, false),
        );
        kernel.transport.push_inbox(
            "AgentA",
            mk_msg("m4", CoordinationEventKind::Acknowledgement, true, false),
        );

        let pending = kernel.collect_pending_acknowledgements_at("AgentA", 305_100);
        assert_eq!(pending.pending.len(), 1);
        assert_eq!(pending.pending[0].message_id, "m1");
        assert!(pending.pending[0].overdue);
    }

    #[test]
    fn emit_acknowledgements_routes_to_original_sender() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);
        let context = sample_context();
        let pending = vec![PendingAcknowledgement {
            message_id: "m-123".to_string(),
            reply_to: Some("Leader".to_string()),
            thread_id: "ft-3681t.3.4".to_string(),
            deadline_ms: 10_000,
            overdue: false,
            context,
        }];

        let report = kernel.emit_acknowledgements_at(9_000, "AgentA", &pending, "ack");
        assert_eq!(report.delivered.len(), 1);
        assert!(report.failed.is_empty());

        let sent = kernel.transport.sent();
        assert_eq!(sent.len(), 1);
        let parsed = parse_envelope_from_body(&sent[0].body).expect("envelope parse");
        assert_eq!(parsed.event_kind, CoordinationEventKind::Acknowledgement);
        assert_eq!(
            parsed
                .metadata
                .get("ack_for_message_id")
                .map(String::as_str),
            Some("m-123")
        );
    }

    #[test]
    fn emit_acknowledgements_reports_missing_sender() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);
        let pending = vec![PendingAcknowledgement {
            message_id: "m-404".to_string(),
            reply_to: None,
            thread_id: "ft-3681t.3.4".to_string(),
            deadline_ms: 10_000,
            overdue: false,
            context: sample_context(),
        }];

        let report = kernel.emit_acknowledgements_at(9_000, "AgentA", &pending, "");
        assert!(report.delivered.is_empty());
        assert_eq!(report.failed.len(), 1);
    }

    fn sample_launch_plan() -> LaunchPlan {
        LaunchPlan {
            name: "fleet-alpha".to_string(),
            slots: Vec::new(),
            layout_template: None,
            strategy: crate::fleet_launcher::StartupStrategy::Phased,
            phases: Vec::new(),
            generation: 7,
            workspace_id: "ws-1".to_string(),
            domain: "local".to_string(),
            planned_at: 42,
            warnings: Vec::new(),
        }
    }

    fn sample_launch_outcome(status: FleetLaunchStatus) -> LaunchOutcome {
        LaunchOutcome {
            name: "fleet-alpha".to_string(),
            slot_outcomes: Vec::new(),
            status,
            registry_snapshot: Vec::new(),
            completed_at: 55,
            total_slots: 8,
            successful_slots: 6,
            failed_slots: 2,
            pre_launch_checkpoint: None,
            bootstrap_dispatches: Vec::new(),
        }
    }

    #[test]
    fn emit_fleet_launch_start_notice_includes_fleet_metadata() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);
        let plan = sample_launch_plan();

        let report = kernel.emit_fleet_launch_start_notice_at(
            1_000,
            vec!["AgentA".to_string()],
            &plan,
            "corr-fleet-1",
            Some("scenario-a".to_string()),
        );

        assert_eq!(report.delivered.len(), 1);
        let sent = kernel.transport.sent();
        let envelope = parse_envelope_from_body(&sent[0].body).expect("parse envelope");
        assert_eq!(envelope.reason_code, "mission.fleet_launch_start");
        assert_eq!(envelope.context.fleet_id.as_deref(), Some("fleet-alpha"));
        assert_eq!(
            envelope.metadata.get("planned_slots").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            envelope.metadata.get("generation").map(String::as_str),
            Some("7")
        );
        assert_eq!(
            envelope.metadata.get("strategy").map(String::as_str),
            Some("phased")
        );
    }

    #[test]
    fn emit_fleet_launch_outcome_notice_labels_status() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);
        let outcome = sample_launch_outcome(FleetLaunchStatus::Partial);

        let report = kernel.emit_fleet_launch_outcome_notice_at(FleetLaunchOutcomeNotice {
            now_ms: 2_000,
            recipients: vec!["AgentA".to_string()],
            launch_outcome: &outcome,
            workspace_id: "ws-1",
            domain: "local",
            generation: 7,
            correlation_id: "corr-fleet-2",
            scenario_id: Some("scenario-b".to_string()),
        });

        assert_eq!(report.delivered.len(), 1);
        let sent = kernel.transport.sent();
        let envelope = parse_envelope_from_body(&sent[0].body).expect("parse envelope");
        assert_eq!(envelope.reason_code, "mission.fleet_launch_outcome");
        assert_eq!(
            envelope.metadata.get("status").map(String::as_str),
            Some("partial")
        );
        assert_eq!(
            envelope
                .metadata
                .get("successful_slots")
                .map(String::as_str),
            Some("6")
        );
    }

    #[test]
    fn emit_fleet_launch_progress_update_includes_strategy_metadata() {
        let transport = MockTransport::default();
        let kernel = MissionAgentMailKernel::new(transport);
        let plan = sample_launch_plan();

        let report = kernel.emit_fleet_launch_progress_update_at(FleetLaunchProgressNotice {
            now_ms: 1_500,
            recipients: vec!["AgentA".to_string()],
            launch_plan: &plan,
            phase_index: 1,
            started_slots: 2,
            correlation_id: "corr-fleet-3",
            scenario_id: Some("scenario-c".to_string()),
        });

        assert_eq!(report.delivered.len(), 1);
        let sent = kernel.transport.sent();
        let envelope = parse_envelope_from_body(&sent[0].body).expect("parse envelope");
        assert_eq!(envelope.reason_code, "mission.fleet_launch_progress");
        assert_eq!(
            envelope.metadata.get("strategy").map(String::as_str),
            Some("phased")
        );
        assert_eq!(
            envelope.metadata.get("phase_index").map(String::as_str),
            Some("1")
        );
    }

    // ========================================================================
    // canonical_thread_id edge cases
    // ========================================================================

    #[test]
    fn canonical_thread_id_uses_explicit_when_provided() {
        let ctx = MissionCoordinationContext {
            mission_id: "m-1".to_string(),
            fleet_id: Some("fleet-1".to_string()),
            bead_id: Some("bead-1".to_string()),
            assignment_id: None,
            thread_id: Some("custom-thread".to_string()),
            correlation_id: "corr-1".to_string(),
            scenario_id: None,
        };
        assert_eq!(ctx.canonical_thread_id(), "custom-thread");
    }

    #[test]
    fn canonical_thread_id_trims_whitespace() {
        let ctx = MissionCoordinationContext {
            mission_id: "m-1".to_string(),
            fleet_id: None,
            bead_id: None,
            assignment_id: None,
            thread_id: Some("  padded-thread  ".to_string()),
            correlation_id: "corr-1".to_string(),
            scenario_id: None,
        };
        assert_eq!(ctx.canonical_thread_id(), "padded-thread");
    }

    #[test]
    fn canonical_thread_id_ignores_empty_explicit() {
        let ctx = MissionCoordinationContext {
            mission_id: "m-2".to_string(),
            fleet_id: None,
            bead_id: None,
            assignment_id: None,
            thread_id: Some("   ".to_string()),
            correlation_id: "corr-2".to_string(),
            scenario_id: None,
        };
        // Empty/whitespace-only thread_id falls back to derived
        assert!(ctx.canonical_thread_id().starts_with("mission-"));
        assert!(ctx.canonical_thread_id().contains("m-2"));
    }

    #[test]
    fn canonical_thread_id_includes_fleet_and_bead() {
        let ctx = MissionCoordinationContext {
            mission_id: "m-3".to_string(),
            fleet_id: Some("fleet-A".to_string()),
            bead_id: Some("ft-123".to_string()),
            assignment_id: None,
            thread_id: None,
            correlation_id: "corr-3".to_string(),
            scenario_id: None,
        };
        let tid = ctx.canonical_thread_id();
        assert!(tid.starts_with("mission-"));
        assert!(tid.contains("fleet"));
        assert!(tid.contains("ft-123") || tid.contains("ft_123"));
    }

    #[test]
    fn canonical_thread_id_mission_only() {
        let ctx = MissionCoordinationContext {
            mission_id: "solo-mission".to_string(),
            fleet_id: None,
            bead_id: None,
            assignment_id: None,
            thread_id: None,
            correlation_id: "corr-4".to_string(),
            scenario_id: None,
        };
        let tid = ctx.canonical_thread_id();
        assert!(tid.starts_with("mission-"));
        assert!(tid.contains("solo"));
    }

    // ========================================================================
    // Type serde roundtrips
    // ========================================================================

    #[test]
    fn coordination_event_kind_serde_roundtrip() {
        let kinds = [
            CoordinationEventKind::StartNotice,
            CoordinationEventKind::ProgressUpdate,
            CoordinationEventKind::Handoff,
            CoordinationEventKind::ContentionSignal,
            CoordinationEventKind::Acknowledgement,
        ];
        for kind in &kinds {
            let json = serde_json::to_string(kind).unwrap();
            let back: CoordinationEventKind = serde_json::from_str(&json).unwrap();
            assert_eq!(*kind, back);
        }
    }

    #[test]
    fn mission_agent_mail_config_serde_roundtrip() {
        let config = MissionAgentMailConfig {
            ack_timeout_ms: 30_000,
        };
        let json = serde_json::to_string(&config).unwrap();
        let back: MissionAgentMailConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ack_timeout_ms, 30_000);
    }

    #[test]
    fn mission_agent_mail_config_default() {
        let config = MissionAgentMailConfig::default();
        assert!(
            config.ack_timeout_ms > 0,
            "default ack_timeout_ms must be positive"
        );
    }

    #[test]
    fn coordination_context_serde_roundtrip() {
        let ctx = MissionCoordinationContext {
            mission_id: "m-serde".to_string(),
            fleet_id: Some("fleet-1".to_string()),
            bead_id: Some("ft-abc".to_string()),
            assignment_id: None,
            thread_id: None,
            correlation_id: "corr-serde".to_string(),
            scenario_id: Some("test-scenario".to_string()),
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let back: MissionCoordinationContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mission_id, "m-serde");
        assert_eq!(back.fleet_id.as_deref(), Some("fleet-1"));
        assert_eq!(back.bead_id.as_deref(), Some("ft-abc"));
        assert!(back.assignment_id.is_none());
        assert!(back.thread_id.is_none());
        assert_eq!(back.scenario_id.as_deref(), Some("test-scenario"));
    }
}
