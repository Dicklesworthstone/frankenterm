//! Agent Mail outage-spool entry contract, durable store, and read surface.
//!
//! The types here describe intended coordination writes captured while Agent
//! Mail is unavailable after the single allowed retry. They deliberately do not
//! claim delivery; replay state is recorded separately and remains auditable.
//!
//! # Integration status
//!
//! Both the durable bounded writer/recovery store ([`AgentMailOutboxStore`])
//! and the read surface ([`load_agent_mail_outbox_surface`]) are wired:
//! - Failed mission coordination deliveries persist redacted, schema-validated
//!   outbox entries atomically into `.ft/agent-mail-outbox/entries/` alongside
//!   `.ft/agent-mail-outbox/manifest.json` and sidecar reconciliation state in
//!   `.ft/agent-mail-outbox/state/`.
//! - `load_agent_mail_outbox_surface` (used by `ft robot agent-mail-outbox` and
//!   the MCP `wa://agent-mail/outbox` resource) automatically reads the live
//!   workspace spool manifest when present and falls back to the checked-in
//!   fixture manifest otherwise.

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const SCHEMA_VERSION: u8 = 1;
pub const CONTRACT_ID: &str = "ft.agent_mail_outbox_entry.v1";
pub const SOURCE_BEAD: &str = "ft-dezx8.1";
pub const SURFACE_CONTRACT_ID: &str = "ft.agent_mail_outbox_surface.v1";
pub const SURFACE_SOURCE_BEAD: &str = "ft-dezx8.4";
pub const DEFAULT_OUTBOX_MANIFEST_PATH: &str = "fixtures/agent-mail-outage-spool/manifest.json";
pub const LIVE_OUTBOX_DIR_REL: &str = ".ft/agent-mail-outbox";
pub const LIVE_OUTBOX_MANIFEST_REL: &str = ".ft/agent-mail-outbox/manifest.json";
pub const LIVE_OUTBOX_ENTRIES_DIR_REL: &str = ".ft/agent-mail-outbox/entries";
pub const LIVE_OUTBOX_STATE_DIR_REL: &str = ".ft/agent-mail-outbox/state";
pub const LIVE_OUTBOX_MANIFEST_CONTRACT_ID: &str = "ft.agent_mail_outbox_spool.manifest.v1";
pub const DEFAULT_OUTBOX_MAX_ENTRIES: usize = 256;
pub const DEFAULT_OUTBOX_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_SUBJECT_BYTES: usize = 200;
pub const MAX_BODY_PREVIEW_BYTES: usize = 512;
pub const MAX_BODY_RETAINED_BYTES: u64 = 16 * 1024;
pub const MAX_ATTACHMENT_REFS: usize = 16;
pub const MAX_ATTACHMENT_REF_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_RECIPIENTS: usize = 64;
pub const MIN_RESERVATION_TTL_SECONDS: u64 = 60;
pub const MAX_RESERVATION_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;
pub const AGENT_MAIL_RETRY_LIMIT: u32 = 1;
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
pub const OUTBOX_WRITER_DELIVERY_UNCLAIMED_NOTE: &str = "Queued in the Agent Mail fallback outbox after the allowed retry; Agent Mail delivery is not claimed until a replay receipt records delivery.";
pub const OUTBOX_WRITER_FALLBACK_GUIDANCE: [&str; 3] = [
    "Retry the Agent Mail operation once before queueing fallback intent.",
    "Persist the queued outbox entry with body digest or redacted preview only.",
    OUTBOX_WRITER_DELIVERY_UNCLAIMED_NOTE,
];
pub const FORBIDDEN_AGENT_MAIL_RECOVERY_COMMANDS: [&str; 7] = [
    "am service restart",
    "am service stop",
    "am doctor fix",
    "am doctor repair",
    "am doctor reconstruct",
    "kill am",
    "kill mcp-agent-mail",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMailOutboxSurface {
    pub schema_version: u8,
    pub contract_id: String,
    pub source_bead: String,
    pub input_refs: Vec<String>,
    pub summary: AgentMailOutboxSurfaceSummary,
    pub entries: Vec<AgentMailOutboxSurfaceEntry>,
    pub operator_explanations: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMailOutboxSurfaceSummary {
    pub total: usize,
    pub queued: usize,
    pub replayable: usize,
    pub replay_failed: usize,
    pub replayed: usize,
    pub superseded: usize,
    pub discarded_by_operator: usize,
    pub reservation_intents: usize,
    pub beads_fallbacks: usize,
    pub stale_owner_handoffs: usize,
    pub ack_required: usize,
    pub delivery_unclaimed: usize,
    pub by_failure_class: BTreeMap<String, usize>,
    pub by_source_operation: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMailOutboxSurfaceEntry {
    pub replay_id: String,
    pub created_at: String,
    pub agent_name: String,
    pub thread_id: Option<String>,
    pub state: OutboxState,
    pub replay_eligibility: OutboxReplayEligibility,
    pub delivery_claim: OutboxDeliveryClaim,
    pub source_operation: SourceOperation,
    pub failure_class: FailureClass,
    pub subject: String,
    pub recipients: OutboxSurfaceRecipients,
    pub ack_required: bool,
    pub body_sha256: String,
    pub body_preview_available: bool,
    pub attachment_count: usize,
    pub reservation_paths: Vec<String>,
    pub beads_fallback_bead: Option<String>,
    pub state_reason: Option<String>,
    pub replayed_at: Option<String>,
    pub delivered_message_id: Option<String>,
    pub failure_summary: Option<String>,
    pub operator_hint: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxReplayEligibility {
    QueuedNeedsDryRun,
    Replayable,
    FailedNeedsOperator,
    Delivered,
    Superseded,
    DiscardedByOperator,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxDeliveryClaim {
    NotDelivered,
    ReplayReadyNotDelivered,
    ReplayFailedNotDelivered,
    AgentMailDeliveryRecorded,
    SupersededNoDeliveryClaim,
    DiscardedNoDeliveryClaim,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxSurfaceRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc_count: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMailOutboxEntry {
    pub schema_version: u8,
    pub contract_id: String,
    pub source_bead: String,
    pub replay_id: String,
    pub created_at: String,
    pub agent: OutboxAgentIdentity,
    pub thread_id: Option<String>,
    pub recipients: OutboxRecipients,
    pub subject: String,
    pub body_policy: BodyPolicy,
    pub importance: OutboxImportance,
    pub ack_required: bool,
    pub attachments: Vec<AttachmentRef>,
    pub source_operation: SourceOperation,
    pub failure_reason: FailureReason,
    pub state: OutboxState,
    pub state_reason: Option<String>,
    pub operator_decision: Option<OperatorDecision>,
    pub replay_receipt: Option<ReplayReceipt>,
    pub retention: RetentionPolicy,
    pub reservation_intent: Option<ReservationIntent>,
    pub beads_fallback: Option<BeadsFallbackSummary>,
}

impl AgentMailOutboxEntry {
    pub fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(AgentMailOutboxValidationError::WrongSchemaVersion {
                found: self.schema_version,
            });
        }
        if self.contract_id != CONTRACT_ID {
            return Err(AgentMailOutboxValidationError::WrongContractId {
                found: self.contract_id.clone(),
            });
        }
        if self.source_bead != SOURCE_BEAD {
            return Err(AgentMailOutboxValidationError::WrongSourceBead {
                found: self.source_bead.clone(),
            });
        }

        validate_replay_id(&self.replay_id)?;
        validate_rfc3339_utc("created_at", &self.created_at)?;
        self.agent.validate()?;
        if let Some(thread_id) = &self.thread_id {
            validate_non_empty("thread_id", thread_id)?;
        }
        self.recipients.validate()?;
        validate_subject(&self.subject)?;
        self.body_policy.validate()?;
        if self.attachments.len() > MAX_ATTACHMENT_REFS {
            return Err(AgentMailOutboxValidationError::TooManyAttachments {
                count: self.attachments.len(),
            });
        }
        for attachment in &self.attachments {
            attachment.validate()?;
        }
        self.failure_reason.validate()?;
        self.validate_state()?;
        self.retention.validate()?;
        if let Some(intent) = &self.reservation_intent {
            intent.validate()?;
        }
        if let Some(fallback) = &self.beads_fallback {
            fallback.validate()?;
        }

        Ok(())
    }

    fn validate_state(&self) -> Result<(), AgentMailOutboxValidationError> {
        match self.state {
            OutboxState::Queued => {
                if self.operator_decision.is_some() || self.replay_receipt.is_some() {
                    return Err(AgentMailOutboxValidationError::InvalidState {
                        state: self.state,
                        reason: "queued entries must not carry replay or discard receipts",
                    });
                }
            }
            OutboxState::ReplayDryRunOk => {
                let receipt = self.replay_receipt.as_ref().ok_or(
                    AgentMailOutboxValidationError::MissingReplayReceipt { state: self.state },
                )?;
                receipt.require_dry_run_at(self.state)?;
            }
            OutboxState::Replayed => {
                let receipt = self.replay_receipt.as_ref().ok_or(
                    AgentMailOutboxValidationError::MissingReplayReceipt { state: self.state },
                )?;
                receipt.require_delivery(self.state)?;
            }
            OutboxState::ReplayFailed => {
                let receipt = self.replay_receipt.as_ref().ok_or(
                    AgentMailOutboxValidationError::MissingReplayReceipt { state: self.state },
                )?;
                receipt.require_failure(self.state)?;
            }
            OutboxState::Superseded => {
                require_optional_reason(self.state, self.state_reason.as_deref())?;
            }
            OutboxState::DiscardedByOperator => {
                let decision = self.operator_decision.as_ref().ok_or(
                    AgentMailOutboxValidationError::MissingOperatorDecision { state: self.state },
                )?;
                decision.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxAgentIdentity {
    pub name: String,
    pub program: String,
    pub model: String,
    pub project_key: String,
}

impl OutboxAgentIdentity {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        validate_non_empty("agent.name", &self.name)?;
        validate_non_empty("agent.program", &self.program)?;
        validate_non_empty("agent.model", &self.model)?;
        validate_non_empty("agent.project_key", &self.project_key)?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
}

impl OutboxRecipients {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        let count = self.to.len() + self.cc.len() + self.bcc.len();
        if count == 0 {
            return Err(AgentMailOutboxValidationError::MissingField("recipients"));
        }
        if count > MAX_RECIPIENTS {
            return Err(AgentMailOutboxValidationError::TooManyRecipients { count });
        }
        for recipient in self.to.iter().chain(&self.cc).chain(&self.bcc) {
            validate_recipient(recipient)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyPolicy {
    pub body_sha256: String,
    pub body_storage: BodyStoragePolicy,
    pub body_preview_redacted: Option<String>,
    pub body_byte_count: u64,
    pub max_retained_bytes: u64,
    pub raw_body_retained: bool,
}

impl BodyPolicy {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        validate_sha256("body_policy.body_sha256", &self.body_sha256)?;
        if self.raw_body_retained {
            return Err(AgentMailOutboxValidationError::RawBodyRetained);
        }
        if self.max_retained_bytes == 0 || self.max_retained_bytes > MAX_BODY_RETAINED_BYTES {
            return Err(AgentMailOutboxValidationError::UnboundedBody {
                byte_count: self.body_byte_count,
                max_retained_bytes: self.max_retained_bytes,
            });
        }
        if self.body_byte_count == 0 || self.body_byte_count > self.max_retained_bytes {
            return Err(AgentMailOutboxValidationError::UnboundedBody {
                byte_count: self.body_byte_count,
                max_retained_bytes: self.max_retained_bytes,
            });
        }
        if let Some(preview) = &self.body_preview_redacted {
            validate_preview(preview)?;
        }
        if self.body_storage == BodyStoragePolicy::BoundedMarkdown
            && self.body_preview_redacted.is_none()
        {
            return Err(AgentMailOutboxValidationError::MissingField(
                "body_policy.body_preview_redacted",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyStoragePolicy {
    DigestOnly,
    BoundedMarkdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub path: String,
    pub sha256: Option<String>,
    pub byte_count: u64,
    pub content_type: Option<String>,
    pub retention: AttachmentRetention,
}

impl AttachmentRef {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        validate_repo_relative_path("attachments.path", &self.path)?;
        if let Some(sha256) = &self.sha256 {
            validate_sha256("attachments.sha256", sha256)?;
        }
        if self.byte_count > MAX_ATTACHMENT_REF_BYTES {
            return Err(AgentMailOutboxValidationError::AttachmentTooLarge {
                path: self.path.clone(),
                byte_count: self.byte_count,
            });
        }
        if let Some(content_type) = &self.content_type {
            validate_non_empty("attachments.content_type", content_type)?;
            if content_type.contains('\n') || content_type.contains('\r') {
                return Err(AgentMailOutboxValidationError::InvalidText {
                    field: "attachments.content_type",
                    value: content_type.clone(),
                });
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRetention {
    ReferenceOnly,
    DigestOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureReason {
    pub class: FailureClass,
    pub summary: String,
    pub retry_count: u32,
    pub retry_limit: u32,
    pub last_attempt_at: String,
}

impl FailureReason {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        validate_non_empty("failure_reason.summary", &self.summary)?;
        validate_preview(&self.summary)?;
        if self.retry_count > self.retry_limit {
            return Err(AgentMailOutboxValidationError::InvalidRetryBudget {
                retry_count: self.retry_count,
                retry_limit: self.retry_limit,
            });
        }
        validate_rfc3339_utc("failure_reason.last_attempt_at", &self.last_attempt_at)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    AgentMailUnavailable,
    DatabaseRecoveryNotice,
    ApiUnreachable,
    ApiError,
    ReservationConflict,
    RegistrationFailed,
    ContactPermissionBlocked,
    AckUnavailable,
    Timeout,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceOperation {
    SendMessage,
    ReplyMessage,
    FileReservation,
    ReleaseReservation,
    BeadsStatusComment,
    BeadsCloseoutComment,
    StaleOwnerHandoffNotice,
    CoordinationNotice,
}

impl SourceOperation {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::SendMessage => "send_message",
            Self::ReplyMessage => "reply_message",
            Self::FileReservation => "file_reservation",
            Self::ReleaseReservation => "release_reservation",
            Self::BeadsStatusComment => "beads_status_comment",
            Self::BeadsCloseoutComment => "beads_closeout_comment",
            Self::StaleOwnerHandoffNotice => "stale_owner_handoff_notice",
            Self::CoordinationNotice => "coordination_notice",
        }
    }
}

impl FailureClass {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::AgentMailUnavailable => "agent_mail_unavailable",
            Self::DatabaseRecoveryNotice => "database_recovery_notice",
            Self::ApiUnreachable => "api_unreachable",
            Self::ApiError => "api_error",
            Self::ReservationConflict => "reservation_conflict",
            Self::RegistrationFailed => "registration_failed",
            Self::ContactPermissionBlocked => "contact_permission_blocked",
            Self::AckUnavailable => "ack_unavailable",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxImportance {
    Low,
    Normal,
    High,
    Urgent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxState {
    Queued,
    ReplayDryRunOk,
    Replayed,
    ReplayFailed,
    Superseded,
    DiscardedByOperator,
}

impl OutboxState {
    #[must_use]
    pub const fn wire_name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::ReplayDryRunOk => "replay_dry_run_ok",
            Self::Replayed => "replayed",
            Self::ReplayFailed => "replay_failed",
            Self::Superseded => "superseded",
            Self::DiscardedByOperator => "discarded_by_operator",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayReceipt {
    pub dry_run_at: Option<String>,
    pub replayed_at: Option<String>,
    pub delivered_message_id: Option<String>,
    pub failure_summary: Option<String>,
}

impl ReplayReceipt {
    fn require_dry_run_at(&self, state: OutboxState) -> Result<(), AgentMailOutboxValidationError> {
        let dry_run_at =
            self.dry_run_at
                .as_deref()
                .ok_or(AgentMailOutboxValidationError::InvalidState {
                    state,
                    reason: "replay_dry_run_ok requires dry_run_at",
                })?;
        validate_rfc3339_utc("replay_receipt.dry_run_at", dry_run_at)
    }

    fn require_delivery(&self, state: OutboxState) -> Result<(), AgentMailOutboxValidationError> {
        let replayed_at =
            self.replayed_at
                .as_deref()
                .ok_or(AgentMailOutboxValidationError::InvalidState {
                    state,
                    reason: "replayed requires replayed_at",
                })?;
        validate_rfc3339_utc("replay_receipt.replayed_at", replayed_at)?;
        let delivered_id = self.delivered_message_id.as_deref().ok_or(
            AgentMailOutboxValidationError::InvalidState {
                state,
                reason: "replayed requires delivered_message_id",
            },
        )?;
        validate_non_empty("replay_receipt.delivered_message_id", delivered_id)
    }

    fn require_failure(&self, state: OutboxState) -> Result<(), AgentMailOutboxValidationError> {
        let replayed_at =
            self.replayed_at
                .as_deref()
                .ok_or(AgentMailOutboxValidationError::InvalidState {
                    state,
                    reason: "replay_failed requires replayed_at",
                })?;
        validate_rfc3339_utc("replay_receipt.replayed_at", replayed_at)?;
        let failure = self.failure_summary.as_deref().ok_or(
            AgentMailOutboxValidationError::InvalidState {
                state,
                reason: "replay_failed requires failure_summary",
            },
        )?;
        validate_preview(failure)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorDecision {
    pub operator: String,
    pub decided_at: String,
    pub reason: String,
}

impl OperatorDecision {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        validate_non_empty("operator_decision.operator", &self.operator)?;
        validate_rfc3339_utc("operator_decision.decided_at", &self.decided_at)?;
        validate_preview(&self.reason)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    pub retain_until: String,
    pub automatic_discard: bool,
    pub redaction: Vec<RetentionRedaction>,
}

impl RetentionPolicy {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        validate_rfc3339_utc("retention.retain_until", &self.retain_until)?;
        if self.automatic_discard {
            return Err(AgentMailOutboxValidationError::AutomaticDiscard);
        }
        if self.redaction.is_empty() {
            return Err(AgentMailOutboxValidationError::MissingField(
                "retention.redaction",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionRedaction {
    BodyDigestOnly,
    BodyPreviewRedacted,
    AttachmentRefsOnly,
    BccAllowedForReplay,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationIntent {
    pub paths: Vec<String>,
    pub exclusive: bool,
    pub ttl_seconds: u64,
    pub reason_sha256: String,
    pub reason_preview_redacted: Option<String>,
}

impl ReservationIntent {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        if self.paths.is_empty() {
            return Err(AgentMailOutboxValidationError::MissingField(
                "reservation_intent.paths",
            ));
        }
        for path in &self.paths {
            validate_repo_relative_path("reservation_intent.paths", path)?;
        }
        if !(MIN_RESERVATION_TTL_SECONDS..=MAX_RESERVATION_TTL_SECONDS).contains(&self.ttl_seconds)
        {
            return Err(AgentMailOutboxValidationError::InvalidReservationTtl {
                ttl_seconds: self.ttl_seconds,
            });
        }
        validate_sha256("reservation_intent.reason_sha256", &self.reason_sha256)?;
        if let Some(preview) = &self.reason_preview_redacted {
            validate_preview(preview)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeadsFallbackSummary {
    pub bead_id: String,
    pub action: BeadsFallbackAction,
    pub comment_sha256: String,
    pub comment_preview_redacted: String,
}

impl BeadsFallbackSummary {
    fn validate(&self) -> Result<(), AgentMailOutboxValidationError> {
        if !self.bead_id.starts_with("ft-") {
            return Err(AgentMailOutboxValidationError::InvalidText {
                field: "beads_fallback.bead_id",
                value: self.bead_id.clone(),
            });
        }
        validate_sha256("beads_fallback.comment_sha256", &self.comment_sha256)?;
        validate_preview(&self.comment_preview_redacted)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeadsFallbackAction {
    CommentOnly,
    StatusTransition,
    CloseoutBlocked,
    CloseoutComplete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayIdSeed<'a> {
    pub project_key: &'a str,
    pub agent_name: &'a str,
    pub thread_id: Option<&'a str>,
    pub recipients_digest: &'a str,
    pub subject_digest: &'a str,
    pub body_digest: &'a str,
    pub source_operation: SourceOperation,
    pub created_at_bucket: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMailOutboxWriteRequest {
    pub agent: OutboxAgentIdentity,
    pub thread_id: Option<String>,
    pub recipients: OutboxRecipients,
    pub subject: String,
    pub body_markdown: String,
    pub body_preview_redacted: Option<String>,
    pub importance: OutboxImportance,
    pub ack_required: bool,
    pub attachments: Vec<AttachmentRef>,
    pub source_operation: SourceOperation,
    pub reservation_intent: Option<ReservationIntent>,
    pub beads_fallback: Option<BeadsFallbackSummary>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMailOutboxFailure {
    pub class: FailureClass,
    pub summary: String,
    pub retry_count: u32,
    pub last_attempt_at: String,
}

impl AgentMailOutboxFailure {
    #[must_use]
    pub fn classified(
        summary: impl Into<String>,
        retry_count: u32,
        last_attempt_at: impl Into<String>,
    ) -> Self {
        let summary = summary.into();
        Self {
            class: classify_agent_mail_failure(&summary),
            summary,
            retry_count,
            last_attempt_at: last_attempt_at.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMailOutboxReplayDryRun {
    pub checked_at: String,
    pub available_recipients: Vec<String>,
    pub ack_available: bool,
    pub available_attachment_paths: Vec<String>,
    pub delivered_message_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentMailRetryPolicy {
    retry_limit: u32,
}

impl AgentMailRetryPolicy {
    #[must_use]
    pub const fn one_retry() -> Self {
        Self {
            retry_limit: AGENT_MAIL_RETRY_LIMIT,
        }
    }

    #[must_use]
    pub const fn retry_limit(self) -> u32 {
        self.retry_limit
    }

    #[must_use]
    pub const fn retry_remaining(self, retry_count: u32) -> bool {
        retry_count < self.retry_limit
    }
}

impl Default for AgentMailRetryPolicy {
    fn default() -> Self {
        Self::one_retry()
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentMailOutboxWriterError {
    #[error(
        "Agent Mail retry budget still has {remaining} retry attempt(s); queueing would skip the required retry"
    )]
    RetryBudgetRemaining {
        retry_count: u32,
        retry_limit: u32,
        remaining: u32,
    },
    #[error("invalid UTC RFC3339 timestamp in {field}: {value}")]
    InvalidTimestamp { field: &'static str, value: String },
    #[error("reservation_intent is required for {operation:?}")]
    MissingReservationIntent { operation: SourceOperation },
    #[error(transparent)]
    Validation(#[from] AgentMailOutboxValidationError),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentMailOutboxReplayError {
    #[error("entry state {state:?} is not eligible for {transition}")]
    IneligibleState {
        state: OutboxState,
        transition: &'static str,
    },
    #[error("delivered message id mismatch: existing {existing}, requested {requested}")]
    DeliveredMessageIdMismatch { existing: String, requested: String },
    #[error(transparent)]
    Validation(#[from] AgentMailOutboxValidationError),
}

#[derive(Debug, Error)]
pub enum AgentMailOutboxSurfaceError {
    #[error("read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("parse {path} as JSON: {source}")]
    ParseJson {
        path: String,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Validation(#[from] AgentMailOutboxValidationError),
}

#[derive(Debug, Deserialize)]
struct AgentMailOutboxFixtureManifest {
    valid: Vec<String>,
}

pub fn build_queued_outbox_entry(
    request: AgentMailOutboxWriteRequest,
    failure: AgentMailOutboxFailure,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxWriterError> {
    build_queued_outbox_entry_with_policy(request, failure, AgentMailRetryPolicy::default())
}

pub fn build_queued_outbox_entry_with_policy(
    request: AgentMailOutboxWriteRequest,
    failure: AgentMailOutboxFailure,
    retry_policy: AgentMailRetryPolicy,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxWriterError> {
    if retry_policy.retry_remaining(failure.retry_count) {
        return Err(AgentMailOutboxWriterError::RetryBudgetRemaining {
            retry_count: failure.retry_count,
            retry_limit: retry_policy.retry_limit(),
            remaining: retry_policy.retry_limit() - failure.retry_count,
        });
    }
    if matches!(
        request.source_operation,
        SourceOperation::FileReservation | SourceOperation::ReleaseReservation
    ) && request.reservation_intent.is_none()
    {
        return Err(AgentMailOutboxWriterError::MissingReservationIntent {
            operation: request.source_operation,
        });
    }

    let created_at = parse_utc_timestamp("created_at", &request.created_at)?;
    parse_utc_timestamp("failure_reason.last_attempt_at", &failure.last_attempt_at)?;
    let body_digest = sha256_hex(request.body_markdown.as_bytes());
    let recipients_digest = recipients_digest(&request.recipients);
    let subject_digest = sha256_hex(request.subject.as_bytes());
    let replay_id = deterministic_replay_id(&ReplayIdSeed {
        project_key: &request.agent.project_key,
        agent_name: &request.agent.name,
        thread_id: request.thread_id.as_deref(),
        recipients_digest: &recipients_digest,
        subject_digest: &subject_digest,
        body_digest: &body_digest,
        source_operation: request.source_operation,
        created_at_bucket: &created_at_bucket(created_at),
    });
    let redaction = retention_redactions(&request);

    let entry = AgentMailOutboxEntry {
        schema_version: SCHEMA_VERSION,
        contract_id: CONTRACT_ID.to_owned(),
        source_bead: SOURCE_BEAD.to_owned(),
        replay_id,
        created_at: request.created_at,
        agent: request.agent,
        thread_id: request.thread_id,
        recipients: request.recipients,
        subject: request.subject,
        body_policy: BodyPolicy {
            body_sha256: body_digest,
            body_storage: BodyStoragePolicy::DigestOnly,
            body_preview_redacted: request.body_preview_redacted,
            body_byte_count: request.body_markdown.len() as u64,
            max_retained_bytes: MAX_BODY_RETAINED_BYTES,
            raw_body_retained: false,
        },
        importance: request.importance,
        ack_required: request.ack_required,
        attachments: request.attachments,
        source_operation: request.source_operation,
        failure_reason: FailureReason {
            class: failure.class,
            summary: failure.summary,
            retry_count: failure.retry_count,
            retry_limit: retry_policy.retry_limit(),
            last_attempt_at: failure.last_attempt_at,
        },
        state: OutboxState::Queued,
        state_reason: None,
        operator_decision: None,
        replay_receipt: None,
        retention: RetentionPolicy {
            retain_until: retain_until(created_at),
            automatic_discard: false,
            redaction,
        },
        reservation_intent: request.reservation_intent,
        beads_fallback: request.beads_fallback,
    };
    entry.validate()?;
    Ok(entry)
}

pub fn dry_run_replay_outbox_entry(
    entry: AgentMailOutboxEntry,
    dry_run: &AgentMailOutboxReplayDryRun,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxReplayError> {
    entry.validate()?;
    validate_replay_dry_run(dry_run)?;

    match entry.state {
        OutboxState::Queued => dry_run_queued_outbox_entry(entry, dry_run),
        OutboxState::ReplayDryRunOk => {
            if let Some(delivered_message_id) = &dry_run.delivered_message_id {
                mark_outbox_entry_replayed(
                    entry,
                    dry_run.checked_at.clone(),
                    delivered_message_id.clone(),
                )
            } else {
                Ok(entry)
            }
        }
        OutboxState::Replayed => {
            if let Some(delivered_message_id) = &dry_run.delivered_message_id {
                ensure_delivered_message_id_matches(&entry, delivered_message_id)?;
            }
            Ok(entry)
        }
        OutboxState::ReplayFailed => Ok(entry),
        OutboxState::Superseded | OutboxState::DiscardedByOperator => {
            Err(AgentMailOutboxReplayError::IneligibleState {
                state: entry.state,
                transition: "replay dry-run",
            })
        }
    }
}

pub fn mark_outbox_entry_replayed(
    mut entry: AgentMailOutboxEntry,
    replayed_at: impl Into<String>,
    delivered_message_id: impl Into<String>,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxReplayError> {
    entry.validate()?;
    let replayed_at = replayed_at.into();
    let delivered_message_id = delivered_message_id.into();
    validate_rfc3339_utc("replay_receipt.replayed_at", &replayed_at)?;
    validate_non_empty("replay_receipt.delivered_message_id", &delivered_message_id)?;

    match entry.state {
        OutboxState::ReplayDryRunOk => {
            let dry_run_at = entry
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.dry_run_at.clone());
            transition_to_replayed(&mut entry, dry_run_at, replayed_at, delivered_message_id)?;
            Ok(entry)
        }
        OutboxState::Replayed => {
            ensure_delivered_message_id_matches(&entry, &delivered_message_id)?;
            Ok(entry)
        }
        OutboxState::Queued
        | OutboxState::ReplayFailed
        | OutboxState::Superseded
        | OutboxState::DiscardedByOperator => Err(AgentMailOutboxReplayError::IneligibleState {
            state: entry.state,
            transition: "mark replayed",
        }),
    }
}

pub fn mark_outbox_entry_replay_failed(
    mut entry: AgentMailOutboxEntry,
    failed_at: impl Into<String>,
    failure_summary: impl Into<String>,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxReplayError> {
    entry.validate()?;
    let failed_at = failed_at.into();
    let failure_summary = failure_summary.into();
    validate_rfc3339_utc("replay_receipt.replayed_at", &failed_at)?;
    validate_preview(&failure_summary)?;

    match entry.state {
        OutboxState::Queued | OutboxState::ReplayDryRunOk => {
            transition_to_replay_failed(&mut entry, failed_at, failure_summary)?;
            Ok(entry)
        }
        OutboxState::ReplayFailed => Ok(entry),
        OutboxState::Replayed | OutboxState::Superseded | OutboxState::DiscardedByOperator => {
            Err(AgentMailOutboxReplayError::IneligibleState {
                state: entry.state,
                transition: "mark replay failed",
            })
        }
    }
}

pub fn mark_outbox_entry_superseded(
    mut entry: AgentMailOutboxEntry,
    reason: impl Into<String>,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxReplayError> {
    entry.validate()?;
    let reason = redact_outbox_text(&reason.into(), MAX_BODY_PREVIEW_BYTES);
    match entry.state {
        OutboxState::Queued | OutboxState::ReplayDryRunOk | OutboxState::ReplayFailed => {
            entry.state = OutboxState::Superseded;
            entry.state_reason = Some(reason);
            entry.operator_decision = None;
            entry.validate()?;
            Ok(entry)
        }
        OutboxState::Superseded => Ok(entry),
        OutboxState::Replayed | OutboxState::DiscardedByOperator => {
            Err(AgentMailOutboxReplayError::IneligibleState {
                state: entry.state,
                transition: "mark superseded",
            })
        }
    }
}

/// Classification of whether an outbox entry might already have reached the
/// remote Agent Mail server before the failure occurred.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxOutcomeCertainty {
    /// Failed cleanly before submission; safe to replay once dry-run & authority pass.
    NotSubmitted,
    /// Interrupted, timed out, or returned an unreadable response after submission;
    /// MUST reconcile via authoritative lookup before any replay attempt.
    AmbiguousAfterSubmit,
    /// Confirmed delivered via authoritative lookup or replay receipt.
    ConfirmedDelivered,
}

/// Sidecar reconciliation metadata persisted alongside an [`AgentMailOutboxEntry`].
///
/// Stored under `.ft/agent-mail-outbox/state/<replay_id>.json` so the canonical
/// entry JSON under `.ft/agent-mail-outbox/entries/<replay_id>.json` stays 100%
/// compliant with `ft-agent-mail-outbox-entry.json` (`additionalProperties: false`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEntryReconciliationState {
    pub replay_id: String,
    pub operation_id: String,
    pub project_key: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub outcome_certainty: OutboxOutcomeCertainty,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_expires_at: Option<String>,
    #[serde(default)]
    pub reservation_superseded: bool,
    pub replay_subject_redacted: String,
    pub replay_body_redacted: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envelope_json_redacted: Option<String>,
}

/// Configuration for the durable bounded [`AgentMailOutboxStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentMailOutboxStoreConfig {
    pub max_entries: usize,
    pub max_total_bytes: u64,
}

impl Default for AgentMailOutboxStoreConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_OUTBOX_MAX_ENTRIES,
            max_total_bytes: DEFAULT_OUTBOX_MAX_TOTAL_BYTES,
        }
    }
}

/// Record of a corrupt or schema-invalid entry encountered during outbox recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorruptOutboxEntry {
    pub path: String,
    pub reason: String,
}

/// Result of recovering persisted outbox state from disk after a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxRecoveryReport {
    pub entries: Vec<AgentMailOutboxEntry>,
    pub states: BTreeMap<String, OutboxEntryReconciliationState>,
    pub corrupt_entries: Vec<CorruptOutboxEntry>,
    pub total_bytes: u64,
    pub queue_limit_entries: usize,
    pub queue_limit_bytes: u64,
}

#[derive(Debug, Error)]
pub enum AgentMailOutboxStoreError {
    #[error(
        "Agent Mail outbox queue limit reached ({current_entries}/{max_entries} entries, {current_bytes}/{max_total_bytes} bytes); refusing new entry without discarding existing records"
    )]
    QueueFull {
        current_entries: usize,
        max_entries: usize,
        current_bytes: u64,
        max_total_bytes: u64,
    },
    #[error("outbox entry {replay_id} not found in store")]
    NotFound { replay_id: String },
    #[error("I/O error for {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("JSON serialization error for {path}: {source}")]
    Json {
        path: String,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Validation(#[from] AgentMailOutboxValidationError),
    #[error(transparent)]
    Replay(#[from] AgentMailOutboxReplayError),
}

#[derive(Debug, Serialize, Deserialize)]
struct LiveOutboxManifest {
    schema_version: u8,
    contract_id: String,
    valid: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    corrupt_entries: Vec<CorruptOutboxEntry>,
    max_entries: usize,
    max_total_bytes: u64,
}

/// Durable, bounded, atomic filesystem store for Agent Mail fallback outbox entries.
#[derive(Clone, Debug)]
pub struct AgentMailOutboxStore {
    workspace_root: PathBuf,
    config: AgentMailOutboxStoreConfig,
}

impl AgentMailOutboxStore {
    /// Open or target the workspace's live Agent Mail outbox store under
    /// `.ft/agent-mail-outbox`.
    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>, config: AgentMailOutboxStoreConfig) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            config,
        }
    }

    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    #[must_use]
    pub fn config(&self) -> AgentMailOutboxStoreConfig {
        self.config
    }

    #[must_use]
    pub fn manifest_path(&self) -> PathBuf {
        self.workspace_root.join(LIVE_OUTBOX_MANIFEST_REL)
    }

    #[must_use]
    pub fn entries_dir(&self) -> PathBuf {
        self.workspace_root.join(LIVE_OUTBOX_ENTRIES_DIR_REL)
    }

    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.workspace_root.join(LIVE_OUTBOX_STATE_DIR_REL)
    }

    fn entry_rel_path(replay_id: &str) -> String {
        format!("{LIVE_OUTBOX_ENTRIES_DIR_REL}/{replay_id}.json")
    }

    fn entry_path(&self, replay_id: &str) -> PathBuf {
        self.workspace_root.join(Self::entry_rel_path(replay_id))
    }

    fn state_path(&self, replay_id: &str) -> PathBuf {
        self.state_dir().join(format!("{replay_id}.json"))
    }

    /// Persist a validated outbox entry and its reconciliation state atomically,
    /// enforcing bounded queue entry and byte caps without ever auto-discarding
    /// existing records.
    pub fn enqueue(
        &self,
        entry: AgentMailOutboxEntry,
        state: OutboxEntryReconciliationState,
    ) -> Result<PathBuf, AgentMailOutboxStoreError> {
        entry.validate()?;
        if state.replay_id != entry.replay_id {
            return Err(AgentMailOutboxStoreError::Validation(
                AgentMailOutboxValidationError::InvalidReplayId {
                    value: state.replay_id,
                },
            ));
        }

        let entry_bytes = serde_json::to_vec_pretty(&entry).map_err(|source| {
            AgentMailOutboxStoreError::Json {
                path: Self::entry_rel_path(&entry.replay_id),
                source,
            }
        })?;
        let state_bytes = serde_json::to_vec_pretty(&state).map_err(|source| {
            AgentMailOutboxStoreError::Json {
                path: format!("{LIVE_OUTBOX_STATE_DIR_REL}/{}.json", entry.replay_id),
                source,
            }
        })?;

        let existing = self.recover()?;
        let already_present = existing
            .entries
            .iter()
            .any(|item| item.replay_id == entry.replay_id);
        let new_record_bytes = (entry_bytes.len() + state_bytes.len()) as u64;
        let existing_count = existing.entries.len();
        let projected_count = if already_present {
            existing_count
        } else {
            existing_count + 1
        };
        let projected_bytes = existing.total_bytes.saturating_add(new_record_bytes);

        if (!already_present && projected_count > self.config.max_entries)
            || projected_bytes > self.config.max_total_bytes
        {
            return Err(AgentMailOutboxStoreError::QueueFull {
                current_entries: existing_count,
                max_entries: self.config.max_entries,
                current_bytes: existing.total_bytes,
                max_total_bytes: self.config.max_total_bytes,
            });
        }

        self.ensure_dirs()?;
        let entry_path = self.entry_path(&entry.replay_id);
        let state_path = self.state_path(&entry.replay_id);
        atomic_write_bytes(&entry_path, &entry_bytes)?;
        atomic_write_bytes(&state_path, &state_bytes)?;

        let mut valid_paths: BTreeSet<String> = existing
            .entries
            .iter()
            .map(|item| Self::entry_rel_path(&item.replay_id))
            .collect();
        valid_paths.insert(Self::entry_rel_path(&entry.replay_id));
        self.write_manifest(valid_paths.into_iter().collect(), existing.corrupt_entries)?;

        Ok(entry_path)
    }

    /// Atomically update an existing persisted entry and (optionally) its
    /// reconciliation state.
    pub fn update_entry(
        &self,
        entry: AgentMailOutboxEntry,
        state: Option<OutboxEntryReconciliationState>,
    ) -> Result<(), AgentMailOutboxStoreError> {
        entry.validate()?;
        let entry_path = self.entry_path(&entry.replay_id);
        if !entry_path.is_file() {
            return Err(AgentMailOutboxStoreError::NotFound {
                replay_id: entry.replay_id,
            });
        }
        let entry_bytes = serde_json::to_vec_pretty(&entry).map_err(|source| {
            AgentMailOutboxStoreError::Json {
                path: Self::entry_rel_path(&entry.replay_id),
                source,
            }
        })?;
        atomic_write_bytes(&entry_path, &entry_bytes)?;
        if let Some(state) = state {
            let state_bytes = serde_json::to_vec_pretty(&state).map_err(|source| {
                AgentMailOutboxStoreError::Json {
                    path: format!("{LIVE_OUTBOX_STATE_DIR_REL}/{}.json", entry.replay_id),
                    source,
                }
            })?;
            atomic_write_bytes(&self.state_path(&entry.replay_id), &state_bytes)?;
        }
        let recovered = self.recover()?;
        let valid_paths = recovered
            .entries
            .iter()
            .map(|item| Self::entry_rel_path(&item.replay_id))
            .collect();
        self.write_manifest(valid_paths, recovered.corrupt_entries)?;
        Ok(())
    }

    /// Mark an existing persisted entry as `Superseded` (e.g. expired or
    /// superseded reservation requiring a fresh decision).
    pub fn mark_superseded(
        &self,
        replay_id: &str,
        reason: &str,
    ) -> Result<AgentMailOutboxEntry, AgentMailOutboxStoreError> {
        let recovered = self.recover()?;
        let Some(entry) = recovered
            .entries
            .into_iter()
            .find(|item| item.replay_id == replay_id)
        else {
            return Err(AgentMailOutboxStoreError::NotFound {
                replay_id: replay_id.to_owned(),
            });
        };
        let updated = mark_outbox_entry_superseded(entry, reason)?;
        let mut next_state = recovered.states.get(replay_id).cloned();
        if let Some(state) = &mut next_state {
            state.reservation_superseded = true;
        }
        self.update_entry(updated.clone(), next_state)?;
        Ok(updated)
    }

    /// Recover all valid outbox entries and sidecar reconciliation states from
    /// disk, isolating any corrupt files without crashing or silently discarding.
    pub fn recover(&self) -> Result<OutboxRecoveryReport, AgentMailOutboxStoreError> {
        let mut entries_by_id: BTreeMap<String, AgentMailOutboxEntry> = BTreeMap::new();
        let mut states: BTreeMap<String, OutboxEntryReconciliationState> = BTreeMap::new();
        let mut corrupt_entries = Vec::new();
        let mut total_bytes = 0u64;

        let entries_dir = self.entries_dir();
        if entries_dir.is_dir() {
            let mut file_paths = Vec::new();
            let dir_iter = std::fs::read_dir(&entries_dir).map_err(|source| {
                AgentMailOutboxStoreError::Io {
                    path: outbox_input_ref(&self.workspace_root, &entries_dir),
                    source,
                }
            })?;
            for item in dir_iter {
                let item = item.map_err(|source| AgentMailOutboxStoreError::Io {
                    path: outbox_input_ref(&self.workspace_root, &entries_dir),
                    source,
                })?;
                let path = item.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("json") && path.is_file() {
                    file_paths.push(path);
                }
            }
            file_paths.sort();

            for path in file_paths {
                let rel = outbox_input_ref(&self.workspace_root, &path);
                let bytes = match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        corrupt_entries.push(CorruptOutboxEntry {
                            path: rel,
                            reason: format!("read error: {err}"),
                        });
                        continue;
                    }
                };
                total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                let entry: AgentMailOutboxEntry = match serde_json::from_slice(&bytes) {
                    Ok(entry) => entry,
                    Err(err) => {
                        corrupt_entries.push(CorruptOutboxEntry {
                            path: rel,
                            reason: format!("malformed JSON: {err}"),
                        });
                        continue;
                    }
                };
                if let Err(err) = entry.validate() {
                    corrupt_entries.push(CorruptOutboxEntry {
                        path: rel,
                        reason: format!("schema validation failed: {err}"),
                    });
                    continue;
                }
                let state_path = self.state_path(&entry.replay_id);
                if state_path.is_file() {
                    match std::fs::read(&state_path) {
                        Ok(state_bytes) => {
                            total_bytes = total_bytes.saturating_add(state_bytes.len() as u64);
                            match serde_json::from_slice::<OutboxEntryReconciliationState>(
                                &state_bytes,
                            ) {
                                Ok(state) if state.replay_id == entry.replay_id => {
                                    states.insert(entry.replay_id.clone(), state);
                                }
                                Ok(_) => {
                                    corrupt_entries.push(CorruptOutboxEntry {
                                        path: outbox_input_ref(&self.workspace_root, &state_path),
                                        reason: "reconciliation state replay_id mismatch"
                                            .to_owned(),
                                    });
                                }
                                Err(err) => {
                                    corrupt_entries.push(CorruptOutboxEntry {
                                        path: outbox_input_ref(&self.workspace_root, &state_path),
                                        reason: format!("malformed reconciliation state: {err}"),
                                    });
                                }
                            }
                        }
                        Err(err) => {
                            corrupt_entries.push(CorruptOutboxEntry {
                                path: outbox_input_ref(&self.workspace_root, &state_path),
                                reason: format!("read reconciliation state failed: {err}"),
                            });
                        }
                    }
                }
                entries_by_id.insert(entry.replay_id.clone(), entry);
            }
        }

        let mut entries: Vec<AgentMailOutboxEntry> = entries_by_id.into_values().collect();
        entries.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.replay_id.cmp(&right.replay_id))
        });

        Ok(OutboxRecoveryReport {
            entries,
            states,
            corrupt_entries,
            total_bytes,
            queue_limit_entries: self.config.max_entries,
            queue_limit_bytes: self.config.max_total_bytes,
        })
    }

    /// Initialize an empty live spool manifest if none exists so both the robot
    /// CLI and MCP resource readers can inspect an explicitly empty live outbox.
    pub fn ensure_initialized(&self) -> Result<(), AgentMailOutboxStoreError> {
        self.ensure_dirs()?;
        if !self.manifest_path().is_file() {
            self.write_manifest(Vec::new(), Vec::new())?;
        }
        Ok(())
    }

    /// Load the canonical surface view for this store through the exact reader
    /// used by `ft robot agent-mail-outbox` and MCP `wa://agent-mail/outbox`.
    pub fn load_surface(&self) -> Result<AgentMailOutboxSurface, AgentMailOutboxSurfaceError> {
        load_agent_mail_outbox_surface(
            &self.workspace_root,
            Some(Path::new(LIVE_OUTBOX_MANIFEST_REL)),
            &[],
        )
    }

    fn ensure_dirs(&self) -> Result<(), AgentMailOutboxStoreError> {
        for dir in [self.entries_dir(), self.state_dir()] {
            std::fs::create_dir_all(&dir).map_err(|source| AgentMailOutboxStoreError::Io {
                path: outbox_input_ref(&self.workspace_root, &dir),
                source,
            })?;
        }
        Ok(())
    }

    fn write_manifest(
        &self,
        mut valid: Vec<String>,
        corrupt_entries: Vec<CorruptOutboxEntry>,
    ) -> Result<(), AgentMailOutboxStoreError> {
        valid.sort();
        valid.dedup();
        let manifest = LiveOutboxManifest {
            schema_version: SCHEMA_VERSION,
            contract_id: LIVE_OUTBOX_MANIFEST_CONTRACT_ID.to_owned(),
            valid,
            corrupt_entries,
            max_entries: self.config.max_entries,
            max_total_bytes: self.config.max_total_bytes,
        };
        let bytes = serde_json::to_vec_pretty(&manifest).map_err(|source| {
            AgentMailOutboxStoreError::Json {
                path: LIVE_OUTBOX_MANIFEST_REL.to_owned(),
                source,
            }
        })?;
        atomic_write_bytes(&self.manifest_path(), &bytes)
    }
}

fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<(), AgentMailOutboxStoreError> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|source| AgentMailOutboxStoreError::Io {
        path: parent.display().to_string(),
        source,
    })?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("outbox");
    let pid = std::process::id();
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{seq}.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|source| AgentMailOutboxStoreError::Io {
            path: tmp_path.display().to_string(),
            source,
        })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|source| AgentMailOutboxStoreError::Io {
            path: tmp_path.display().to_string(),
            source,
        })?;
    drop(file);
    std::fs::rename(&tmp_path, target).map_err(|source| AgentMailOutboxStoreError::Io {
        path: target.display().to_string(),
        source,
    })?;
    Ok(())
}

/// Sanitize and bound arbitrary coordination text (subjects, previews, error
/// summaries, reservation reasons) so persisted outbox records never retain
/// secret-like tokens, ANSI control sequences, or raw pane markers.
#[must_use]
pub fn redact_outbox_text(input: &str, max_bytes: usize) -> String {
    let stripped_ansi = strip_ansi_sequences(input);
    let cleaned_ctrl: String = stripped_ansi
        .chars()
        .map(|ch| match ch {
            '\0' | '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();

    let mut sanitized_tokens = Vec::new();
    let mut redact_next_after_bearer = false;
    for token in cleaned_ctrl.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if redact_next_after_bearer {
            sanitized_tokens.push("[redacted]".to_owned());
            redact_next_after_bearer = false;
            continue;
        }
        if lower == "bearer" {
            sanitized_tokens.push("Bearer".to_owned());
            redact_next_after_bearer = true;
            continue;
        }
        if contains_secret_like(token) {
            sanitized_tokens.push("[redacted-secret]".to_owned());
            continue;
        }
        sanitized_tokens.push(token.to_owned());
    }

    let mut joined = sanitized_tokens.join(" ");
    for marker in [
        "pane_text",
        "raw pane",
        "terminal scrollback",
        "ft robot get-text",
    ] {
        joined = replace_case_insensitive(&joined, marker, "[redacted-pane-ref]");
    }
    if contains_secret_like(&joined) {
        "[redacted-secret]".clone_into(&mut joined);
    }
    if contains_raw_pane_text_marker(&joined) {
        "[redacted-pane-ref]".clone_into(&mut joined);
    }

    let bounded = truncate_utf8_bytes(joined.trim(), max_bytes.max(16));
    if bounded.trim().is_empty() {
        "[redacted]".to_owned()
    } else {
        bounded
    }
}

fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    let lower_haystack = haystack.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0usize;
    while let Some(pos) = lower_haystack[cursor..].find(&lower_needle) {
        let start = cursor + pos;
        let end = start + lower_needle.len();
        if haystack.is_char_boundary(start) && haystack.is_char_boundary(end) {
            out.push_str(&haystack[cursor..start]);
            out.push_str(replacement);
            cursor = end;
        } else {
            break;
        }
    }
    out.push_str(&haystack[cursor..]);
    out
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].trim_end().to_owned()
}

pub fn load_agent_mail_outbox_surface(
    workspace_root: &Path,
    manifest_path: Option<&Path>,
    entry_paths: &[PathBuf],
) -> Result<AgentMailOutboxSurface, AgentMailOutboxSurfaceError> {
    // Fail closed on path traversal (ft-0uzlr class). The manifest and entry
    // paths are caller-supplied through `ft robot agent-mail-outbox`, an
    // AI-drivable surface; without containment a caller could point them at an
    // absolute path or escape the workspace with `..` and turn this read-only
    // review command into an arbitrary-file probe / unbounded-read DoS. Every
    // input path that reaches `std::fs::read` below must be a workspace-
    // relative path with no escaping components. The default manifest is a
    // trusted in-tree const but is workspace-relative and validates anyway.
    if let Some(path) = manifest_path {
        validate_outbox_input_path("manifest", path)?;
    }
    for path in entry_paths {
        validate_outbox_input_path("entry", path)?;
    }

    let manifest_path = match manifest_path {
        Some(path) => path.to_path_buf(),
        None => {
            let live_manifest = PathBuf::from(LIVE_OUTBOX_MANIFEST_REL);
            if resolve_outbox_input_path(workspace_root, &live_manifest).is_file() {
                live_manifest
            } else {
                PathBuf::from(DEFAULT_OUTBOX_MANIFEST_PATH)
            }
        }
    };
    let manifest_path = resolve_outbox_input_path(workspace_root, &manifest_path);
    let manifest_ref = outbox_input_ref(workspace_root, &manifest_path);
    let manifest_bytes =
        std::fs::read(&manifest_path).map_err(|source| AgentMailOutboxSurfaceError::Read {
            path: manifest_ref.clone(),
            source,
        })?;
    let manifest: AgentMailOutboxFixtureManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|source| AgentMailOutboxSurfaceError::ParseJson {
            path: manifest_ref.clone(),
            source,
        })?;

    // The manifest's own `valid` list also reaches `std::fs::read`; a
    // workspace manifest could still name an escaping path, so guard each.
    for path in &manifest.valid {
        validate_repo_relative_path("manifest.valid", path)?;
    }

    let mut input_paths = manifest
        .valid
        .iter()
        .map(PathBuf::from)
        .chain(entry_paths.iter().cloned())
        .map(|path| resolve_outbox_input_path(workspace_root, &path))
        .collect::<Vec<_>>();
    input_paths.sort();
    input_paths.dedup();

    let mut entries = Vec::with_capacity(input_paths.len());
    let mut input_refs = vec![manifest_ref];
    for path in input_paths {
        let input_ref = outbox_input_ref(workspace_root, &path);
        let bytes = std::fs::read(&path).map_err(|source| AgentMailOutboxSurfaceError::Read {
            path: input_ref.clone(),
            source,
        })?;
        let entry: AgentMailOutboxEntry = serde_json::from_slice(&bytes).map_err(|source| {
            AgentMailOutboxSurfaceError::ParseJson {
                path: input_ref.clone(),
                source,
            }
        })?;
        entries.push(entry);
        input_refs.push(input_ref);
    }

    build_agent_mail_outbox_surface(&entries, input_refs).map_err(Into::into)
}

pub fn build_agent_mail_outbox_surface(
    entries: &[AgentMailOutboxEntry],
    mut input_refs: Vec<String>,
) -> Result<AgentMailOutboxSurface, AgentMailOutboxValidationError> {
    input_refs.sort();
    input_refs.dedup();

    let mut summary = AgentMailOutboxSurfaceSummary::default();
    let mut surface_entries = Vec::with_capacity(entries.len());

    for entry in entries {
        entry.validate()?;
        summary.total += 1;
        increment_counter(
            &mut summary.by_failure_class,
            entry.failure_reason.class.wire_name(),
        );
        increment_counter(
            &mut summary.by_source_operation,
            entry.source_operation.wire_name(),
        );
        if entry.reservation_intent.is_some() {
            summary.reservation_intents += 1;
        }
        if entry.beads_fallback.is_some() {
            summary.beads_fallbacks += 1;
        }
        if entry.source_operation == SourceOperation::StaleOwnerHandoffNotice {
            summary.stale_owner_handoffs += 1;
        }
        if entry.ack_required {
            summary.ack_required += 1;
        }

        let surface_entry = build_agent_mail_outbox_surface_entry(entry);
        match surface_entry.replay_eligibility {
            OutboxReplayEligibility::QueuedNeedsDryRun => summary.queued += 1,
            OutboxReplayEligibility::Replayable => summary.replayable += 1,
            OutboxReplayEligibility::FailedNeedsOperator => summary.replay_failed += 1,
            OutboxReplayEligibility::Delivered => summary.replayed += 1,
            OutboxReplayEligibility::Superseded => summary.superseded += 1,
            OutboxReplayEligibility::DiscardedByOperator => summary.discarded_by_operator += 1,
        }
        if surface_entry.delivery_claim != OutboxDeliveryClaim::AgentMailDeliveryRecorded {
            summary.delivery_unclaimed += 1;
        }
        surface_entries.push(surface_entry);
    }

    surface_entries.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.replay_id.cmp(&right.replay_id))
    });

    Ok(AgentMailOutboxSurface {
        schema_version: SCHEMA_VERSION,
        contract_id: SURFACE_CONTRACT_ID.to_owned(),
        source_bead: SURFACE_SOURCE_BEAD.to_owned(),
        input_refs,
        operator_explanations: outbox_surface_operator_explanations(&summary),
        summary,
        entries: surface_entries,
    })
}

fn resolve_outbox_input_path(workspace_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root.join(path)
    }
}

fn outbox_input_ref(workspace_root: &Path, path: &Path) -> String {
    path.strip_prefix(workspace_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn increment_counter(counters: &mut BTreeMap<String, usize>, key: &str) {
    *counters.entry(key.to_owned()).or_insert(0) += 1;
}

fn build_agent_mail_outbox_surface_entry(
    entry: &AgentMailOutboxEntry,
) -> AgentMailOutboxSurfaceEntry {
    let (replay_eligibility, delivery_claim, operator_hint) = outbox_surface_state_semantics(entry);
    let recipients = OutboxSurfaceRecipients {
        to: entry.recipients.to.clone(),
        cc: entry.recipients.cc.clone(),
        bcc_count: entry.recipients.bcc.len(),
        total: entry.recipients.to.len() + entry.recipients.cc.len() + entry.recipients.bcc.len(),
    };
    let replay_receipt = entry.replay_receipt.as_ref();
    let reservation_paths = entry
        .reservation_intent
        .as_ref()
        .map(|intent| intent.paths.clone())
        .unwrap_or_default();
    let beads_fallback_bead = entry
        .beads_fallback
        .as_ref()
        .map(|fallback| fallback.bead_id.clone());

    AgentMailOutboxSurfaceEntry {
        replay_id: entry.replay_id.clone(),
        created_at: entry.created_at.clone(),
        agent_name: entry.agent.name.clone(),
        thread_id: entry.thread_id.clone(),
        state: entry.state,
        replay_eligibility,
        delivery_claim,
        source_operation: entry.source_operation,
        failure_class: entry.failure_reason.class,
        subject: entry.subject.clone(),
        recipients,
        ack_required: entry.ack_required,
        body_sha256: entry.body_policy.body_sha256.clone(),
        body_preview_available: entry.body_policy.body_preview_redacted.is_some(),
        attachment_count: entry.attachments.len(),
        reservation_paths,
        beads_fallback_bead,
        state_reason: entry.state_reason.clone(),
        replayed_at: replay_receipt.and_then(|receipt| receipt.replayed_at.clone()),
        delivered_message_id: replay_receipt
            .and_then(|receipt| receipt.delivered_message_id.clone()),
        failure_summary: replay_receipt.and_then(|receipt| receipt.failure_summary.clone()),
        operator_hint,
    }
}

fn outbox_surface_state_semantics(
    entry: &AgentMailOutboxEntry,
) -> (OutboxReplayEligibility, OutboxDeliveryClaim, String) {
    match entry.state {
        OutboxState::Queued => (
            OutboxReplayEligibility::QueuedNeedsDryRun,
            OutboxDeliveryClaim::NotDelivered,
            "Queued after the allowed Agent Mail retry; run replay dry-run before delivery."
                .to_owned(),
        ),
        OutboxState::ReplayDryRunOk => (
            OutboxReplayEligibility::Replayable,
            OutboxDeliveryClaim::ReplayReadyNotDelivered,
            "Dry-run verifier passed; eligible for exactly-once replay if contact policy still allows it."
                .to_owned(),
        ),
        OutboxState::ReplayFailed => (
            OutboxReplayEligibility::FailedNeedsOperator,
            OutboxDeliveryClaim::ReplayFailedNotDelivered,
            "Replay verifier failed; inspect failure_summary and do not replay automatically."
                .to_owned(),
        ),
        OutboxState::Replayed => (
            OutboxReplayEligibility::Delivered,
            OutboxDeliveryClaim::AgentMailDeliveryRecorded,
            "Agent Mail delivery is recorded by replay receipt and delivered_message_id."
                .to_owned(),
        ),
        OutboxState::Superseded => (
            OutboxReplayEligibility::Superseded,
            OutboxDeliveryClaim::SupersededNoDeliveryClaim,
            "Superseded by Beads fallback or operator context; keep as audit evidence only."
                .to_owned(),
        ),
        OutboxState::DiscardedByOperator => (
            OutboxReplayEligibility::DiscardedByOperator,
            OutboxDeliveryClaim::DiscardedNoDeliveryClaim,
            "Discarded by an operator decision; retain audit trail and do not replay.".to_owned(),
        ),
    }
}

fn outbox_surface_operator_explanations(summary: &AgentMailOutboxSurfaceSummary) -> Vec<String> {
    let mut explanations = vec![OUTBOX_WRITER_DELIVERY_UNCLAIMED_NOTE.to_owned()];
    if summary.replayable > 0 {
        explanations.push(
            "replay_dry_run_ok entries are replayable candidates, not delivered messages."
                .to_owned(),
        );
    }
    if summary.replay_failed > 0 {
        explanations.push(
            "replay_failed entries require operator review before any later retry.".to_owned(),
        );
    }
    if summary.reservation_intents > 0 {
        explanations.push(
            "reservation_intent rows are stale-owner or ownership hints; they do not acquire live reservations."
                .to_owned(),
        );
    }
    if summary.beads_fallbacks > 0 {
        explanations.push(
            "beads_fallback rows show durable Beads coordination and remain distinct from Agent Mail delivery."
                .to_owned(),
        );
    }
    if summary.stale_owner_handoffs > 0 {
        explanations.push(
            "stale_owner_handoff_notice rows surface intended handoffs separately from delivered Agent Mail."
                .to_owned(),
        );
    }
    explanations
}

#[must_use]
pub fn deterministic_replay_id(seed: &ReplayIdSeed<'_>) -> String {
    let mut hasher = Sha256::new();
    for part in [
        CONTRACT_ID,
        seed.project_key,
        seed.agent_name,
        seed.thread_id.unwrap_or(""),
        seed.recipients_digest,
        seed.subject_digest,
        seed.body_digest,
        seed.source_operation.wire_name(),
        seed.created_at_bucket,
    ] {
        hasher.update(part.len().to_string().as_bytes());
        hasher.update(b":");
        hasher.update(part.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hex::encode(hasher.finalize());
    format!("amq1-{}", &digest[..24])
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[must_use]
pub fn classify_agent_mail_failure(summary: &str) -> FailureClass {
    let lower = summary.to_ascii_lowercase();
    if lower.contains("contact") && (lower.contains("blocked") || lower.contains("permission")) {
        FailureClass::ContactPermissionBlocked
    } else if lower.contains("ack")
        && (lower.contains("unavailable") || lower.contains("missing") || lower.contains("failed"))
    {
        FailureClass::AckUnavailable
    } else if lower.contains("database")
        && (lower.contains("recovery") || lower.contains("recover"))
    {
        FailureClass::DatabaseRecoveryNotice
    } else if lower.contains("registration") && lower.contains("fail") {
        FailureClass::RegistrationFailed
    } else if lower.contains("timeout") || lower.contains("timed out") {
        FailureClass::Timeout
    } else if lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("unreachable")
    {
        FailureClass::ApiUnreachable
    } else if lower.contains("agent mail") && lower.contains("unavailable") {
        FailureClass::AgentMailUnavailable
    } else if lower.contains("reservation") && lower.contains("conflict") {
        FailureClass::ReservationConflict
    } else if lower.contains("api")
        && (lower.contains("error") || lower.contains("failed") || lower.contains("unavailable"))
    {
        FailureClass::ApiError
    } else {
        FailureClass::Unknown
    }
}

fn parse_utc_timestamp(
    field: &'static str,
    value: &str,
) -> Result<DateTime<Utc>, AgentMailOutboxWriterError> {
    if !value.ends_with('Z') {
        return Err(AgentMailOutboxWriterError::InvalidTimestamp {
            field,
            value: value.to_owned(),
        });
    }
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|_| AgentMailOutboxWriterError::InvalidTimestamp {
            field,
            value: value.to_owned(),
        })
}

fn created_at_bucket(created_at: DateTime<Utc>) -> String {
    created_at.format("%Y-%m-%dT%H:%MZ").to_string()
}

fn retain_until(created_at: DateTime<Utc>) -> String {
    (created_at + Duration::days(DEFAULT_RETENTION_DAYS)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn recipients_digest(recipients: &OutboxRecipients) -> String {
    let mut parts = Vec::new();
    push_recipient_parts(&mut parts, "to", &recipients.to);
    push_recipient_parts(&mut parts, "cc", &recipients.cc);
    push_recipient_parts(&mut parts, "bcc", &recipients.bcc);
    sha256_hex(parts.join("\n").as_bytes())
}

fn push_recipient_parts(parts: &mut Vec<String>, role: &str, recipients: &[String]) {
    let mut recipients = recipients.to_vec();
    recipients.sort();
    for recipient in recipients {
        parts.push(format!("{role}:{recipient}"));
    }
}

fn retention_redactions(request: &AgentMailOutboxWriteRequest) -> Vec<RetentionRedaction> {
    let mut redactions = vec![RetentionRedaction::BodyDigestOnly];
    if request.body_preview_redacted.is_some() {
        redactions.push(RetentionRedaction::BodyPreviewRedacted);
    }
    redactions.push(RetentionRedaction::AttachmentRefsOnly);
    if !request.recipients.bcc.is_empty() {
        redactions.push(RetentionRedaction::BccAllowedForReplay);
    }
    redactions
}

fn dry_run_queued_outbox_entry(
    mut entry: AgentMailOutboxEntry,
    dry_run: &AgentMailOutboxReplayDryRun,
) -> Result<AgentMailOutboxEntry, AgentMailOutboxReplayError> {
    if let Some(delivered_message_id) = &dry_run.delivered_message_id {
        transition_to_replayed(
            &mut entry,
            Some(dry_run.checked_at.clone()),
            dry_run.checked_at.clone(),
            delivered_message_id.clone(),
        )?;
        return Ok(entry);
    }

    let blockers = replay_dry_run_blockers(&entry, dry_run);
    if !blockers.is_empty() {
        transition_to_replay_failed(&mut entry, dry_run.checked_at.clone(), blockers.join("; "))?;
        return Ok(entry);
    }

    entry.state = OutboxState::ReplayDryRunOk;
    entry.state_reason = None;
    entry.operator_decision = None;
    entry.replay_receipt = Some(ReplayReceipt {
        dry_run_at: Some(dry_run.checked_at.clone()),
        replayed_at: None,
        delivered_message_id: None,
        failure_summary: None,
    });
    entry.validate()?;
    Ok(entry)
}

fn replay_dry_run_blockers(
    entry: &AgentMailOutboxEntry,
    dry_run: &AgentMailOutboxReplayDryRun,
) -> Vec<String> {
    let available_recipients: BTreeSet<&str> = dry_run
        .available_recipients
        .iter()
        .map(String::as_str)
        .collect();
    let unavailable_recipients = entry
        .recipients
        .to
        .iter()
        .chain(&entry.recipients.cc)
        .chain(&entry.recipients.bcc)
        .filter(|recipient| !available_recipients.contains(recipient.as_str()))
        .count();

    let available_attachment_paths: BTreeSet<&str> = dry_run
        .available_attachment_paths
        .iter()
        .map(String::as_str)
        .collect();
    let unavailable_attachments = entry
        .attachments
        .iter()
        .filter(|attachment| !available_attachment_paths.contains(attachment.path.as_str()))
        .count();

    let mut blockers = Vec::new();
    if unavailable_recipients > 0 {
        blockers.push(format!(
            "recipient/contact unavailable for replay ({unavailable_recipients} missing)"
        ));
    }
    if entry.ack_required && !dry_run.ack_available {
        blockers.push("ack_required replay blocked because ack delivery is unavailable".to_owned());
    }
    if entry.source_operation == SourceOperation::ReplyMessage && entry.thread_id.is_none() {
        blockers.push("reply replay blocked because thread_id is required".to_owned());
    }
    if unavailable_attachments > 0 {
        blockers.push(format!(
            "attachment unavailable for replay ({unavailable_attachments} missing)"
        ));
    }
    blockers
}

fn transition_to_replayed(
    entry: &mut AgentMailOutboxEntry,
    dry_run_at: Option<String>,
    replayed_at: String,
    delivered_message_id: String,
) -> Result<(), AgentMailOutboxReplayError> {
    entry.state = OutboxState::Replayed;
    entry.state_reason = None;
    entry.operator_decision = None;
    entry.replay_receipt = Some(ReplayReceipt {
        dry_run_at,
        replayed_at: Some(replayed_at),
        delivered_message_id: Some(delivered_message_id),
        failure_summary: None,
    });
    entry.validate()?;
    Ok(())
}

fn transition_to_replay_failed(
    entry: &mut AgentMailOutboxEntry,
    replayed_at: String,
    failure_summary: String,
) -> Result<(), AgentMailOutboxReplayError> {
    let dry_run_at = entry
        .replay_receipt
        .as_ref()
        .and_then(|receipt| receipt.dry_run_at.clone());
    entry.state = OutboxState::ReplayFailed;
    entry.state_reason = None;
    entry.operator_decision = None;
    entry.replay_receipt = Some(ReplayReceipt {
        dry_run_at,
        replayed_at: Some(replayed_at),
        delivered_message_id: None,
        failure_summary: Some(failure_summary),
    });
    entry.validate()?;
    Ok(())
}

fn ensure_delivered_message_id_matches(
    entry: &AgentMailOutboxEntry,
    delivered_message_id: &str,
) -> Result<(), AgentMailOutboxReplayError> {
    let existing = entry
        .replay_receipt
        .as_ref()
        .and_then(|receipt| receipt.delivered_message_id.as_deref())
        .ok_or(AgentMailOutboxValidationError::InvalidState {
            state: entry.state,
            reason: "replayed requires delivered_message_id",
        })?;
    if existing == delivered_message_id {
        Ok(())
    } else {
        Err(AgentMailOutboxReplayError::DeliveredMessageIdMismatch {
            existing: existing.to_owned(),
            requested: delivered_message_id.to_owned(),
        })
    }
}

fn validate_replay_dry_run(
    dry_run: &AgentMailOutboxReplayDryRun,
) -> Result<(), AgentMailOutboxReplayError> {
    validate_rfc3339_utc("replay_dry_run.checked_at", &dry_run.checked_at)?;
    for recipient in &dry_run.available_recipients {
        validate_recipient(recipient)?;
    }
    for path in &dry_run.available_attachment_paths {
        validate_repo_relative_path("replay_dry_run.available_attachment_paths", path)?;
    }
    if let Some(delivered_message_id) = &dry_run.delivered_message_id {
        validate_non_empty("replay_dry_run.delivered_message_id", delivered_message_id)?;
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentMailOutboxValidationError {
    #[error("wrong schema_version {found}; expected {SCHEMA_VERSION}")]
    WrongSchemaVersion { found: u8 },
    #[error("wrong contract_id {found}; expected {CONTRACT_ID}")]
    WrongContractId { found: String },
    #[error("wrong source_bead {found}; expected {SOURCE_BEAD}")]
    WrongSourceBead { found: String },
    #[error("missing required field {0}")]
    MissingField(&'static str),
    #[error("invalid replay_id {value}")]
    InvalidReplayId { value: String },
    #[error("invalid UTC RFC3339 timestamp in {field}: {value}")]
    InvalidTimestamp { field: &'static str, value: String },
    #[error("invalid SHA-256 digest in {field}: {value}")]
    InvalidSha256 { field: &'static str, value: String },
    #[error("invalid text in {field}: {value}")]
    InvalidText { field: &'static str, value: String },
    #[error("subject is too long: {len} bytes")]
    SubjectTooLong { len: usize },
    #[error("too many recipients: {count}")]
    TooManyRecipients { count: usize },
    #[error("too many attachment references: {count}")]
    TooManyAttachments { count: usize },
    #[error("unsafe repository-relative path in {field}: {value}")]
    UnsafePath { field: &'static str, value: String },
    #[error("raw body retention is forbidden")]
    RawBodyRetained,
    #[error("body retention is unbounded: {byte_count} bytes with max {max_retained_bytes}")]
    UnboundedBody {
        byte_count: u64,
        max_retained_bytes: u64,
    },
    #[error("body preview is too large: {size} bytes")]
    BodyPreviewTooLarge { size: usize },
    #[error("body preview contains secret-like content")]
    SensitiveBodyPreview,
    #[error("body preview contains raw pane text markers")]
    RawPaneText,
    #[error("attachment {path} is too large: {byte_count} bytes")]
    AttachmentTooLarge { path: String, byte_count: u64 },
    #[error("invalid retry budget: retry_count {retry_count}, retry_limit {retry_limit}")]
    InvalidRetryBudget { retry_count: u32, retry_limit: u32 },
    #[error("invalid {state:?} state: {reason}")]
    InvalidState {
        state: OutboxState,
        reason: &'static str,
    },
    #[error("{state:?} requires an operator decision")]
    MissingOperatorDecision { state: OutboxState },
    #[error("{state:?} requires a replay receipt")]
    MissingReplayReceipt { state: OutboxState },
    #[error("automatic discard is forbidden; discard requires an operator decision")]
    AutomaticDiscard,
    #[error("invalid reservation TTL: {ttl_seconds}")]
    InvalidReservationTtl { ttl_seconds: u64 },
}

fn validate_non_empty(
    field: &'static str,
    value: &str,
) -> Result<(), AgentMailOutboxValidationError> {
    if value.trim().is_empty() {
        return Err(AgentMailOutboxValidationError::MissingField(field));
    }
    if value.contains('\0') {
        return Err(AgentMailOutboxValidationError::InvalidText {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn validate_recipient(recipient: &str) -> Result<(), AgentMailOutboxValidationError> {
    validate_non_empty("recipients", recipient)?;
    if recipient.contains('/') || recipient.contains('\\') || recipient.contains('@') {
        return Err(AgentMailOutboxValidationError::InvalidText {
            field: "recipients",
            value: recipient.to_owned(),
        });
    }
    Ok(())
}

fn validate_subject(subject: &str) -> Result<(), AgentMailOutboxValidationError> {
    validate_non_empty("subject", subject)?;
    let len = subject.len();
    if len > MAX_SUBJECT_BYTES {
        return Err(AgentMailOutboxValidationError::SubjectTooLong { len });
    }
    if contains_secret_like(subject) || contains_raw_pane_text_marker(subject) {
        return Err(AgentMailOutboxValidationError::InvalidText {
            field: "subject",
            value: subject.to_owned(),
        });
    }
    Ok(())
}

fn validate_preview(preview: &str) -> Result<(), AgentMailOutboxValidationError> {
    validate_non_empty("body_preview_redacted", preview)?;
    let size = preview.len();
    if size > MAX_BODY_PREVIEW_BYTES {
        return Err(AgentMailOutboxValidationError::BodyPreviewTooLarge { size });
    }
    if contains_secret_like(preview) {
        return Err(AgentMailOutboxValidationError::SensitiveBodyPreview);
    }
    if contains_raw_pane_text_marker(preview) {
        return Err(AgentMailOutboxValidationError::RawPaneText);
    }
    Ok(())
}

fn validate_rfc3339_utc(
    field: &'static str,
    value: &str,
) -> Result<(), AgentMailOutboxValidationError> {
    if !value.ends_with('Z') || DateTime::parse_from_rfc3339(value).is_err() {
        return Err(AgentMailOutboxValidationError::InvalidTimestamp {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn validate_replay_id(value: &str) -> Result<(), AgentMailOutboxValidationError> {
    let Some(suffix) = value.strip_prefix("amq1-") else {
        return Err(AgentMailOutboxValidationError::InvalidReplayId {
            value: value.to_owned(),
        });
    };
    if suffix.len() != 24 || !suffix.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(AgentMailOutboxValidationError::InvalidReplayId {
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn validate_sha256(field: &'static str, value: &str) -> Result<(), AgentMailOutboxValidationError> {
    if value.len() != 64 || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(AgentMailOutboxValidationError::InvalidSha256 {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

/// Fail-closed guard for a caller-supplied filesystem input path (the
/// `--manifest` / `--entry` arguments). Rejects non-UTF-8 paths outright and
/// otherwise delegates to [`validate_repo_relative_path`], so the path must be
/// a workspace-relative path with no absolute prefix, `~`, backslash, URL
/// scheme, or `.`/`..`/empty component before it can reach `std::fs::read`.
fn validate_outbox_input_path(
    field: &'static str,
    path: &Path,
) -> Result<(), AgentMailOutboxValidationError> {
    let value = path
        .to_str()
        .ok_or_else(|| AgentMailOutboxValidationError::UnsafePath {
            field,
            value: path.to_string_lossy().into_owned(),
        })?;
    validate_repo_relative_path(field, value)
}

fn validate_repo_relative_path(
    field: &'static str,
    value: &str,
) -> Result<(), AgentMailOutboxValidationError> {
    if value.is_empty()
        || value.starts_with('/')
        || value.starts_with('~')
        || value.contains('\\')
        || value.contains("://")
    {
        return Err(AgentMailOutboxValidationError::UnsafePath {
            field,
            value: value.to_owned(),
        });
    }
    let parts: Vec<&str> = value.split('/').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == ".." || *part == ".git")
    {
        return Err(AgentMailOutboxValidationError::UnsafePath {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn require_optional_reason(
    state: OutboxState,
    reason: Option<&str>,
) -> Result<(), AgentMailOutboxValidationError> {
    let Some(reason) = reason else {
        return Err(AgentMailOutboxValidationError::InvalidState {
            state,
            reason: "state_reason is required",
        });
    };
    validate_preview(reason)
}

fn contains_secret_like(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "sk-",
        "ghp_",
        "github_pat_",
        "xoxb-",
        "akia",
        "-----begin",
        "password=",
        "token=",
        "secret=",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn contains_raw_pane_text_marker(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("pane_text")
        || lower.contains("raw pane")
        || lower.contains("terminal scrollback")
        || lower.contains("ft robot get-text")
        || value.contains("\u{1b}[")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest() -> String {
        "0123456789abcdef".repeat(4)
    }

    fn valid_entry() -> AgentMailOutboxEntry {
        AgentMailOutboxEntry {
            schema_version: SCHEMA_VERSION,
            contract_id: CONTRACT_ID.to_owned(),
            source_bead: SOURCE_BEAD.to_owned(),
            replay_id: "amq1-0123456789abcdef01234567".to_owned(),
            created_at: "2026-05-29T13:35:00Z".to_owned(),
            agent: OutboxAgentIdentity {
                name: "IvoryCreek".to_owned(),
                program: "codex-cli".to_owned(),
                model: "gpt-5-codex".to_owned(),
                project_key: "/Users/jemanuel/projects/frankenterm".to_owned(),
            },
            thread_id: Some("ft-dezx8.1".to_owned()),
            recipients: OutboxRecipients {
                to: vec!["SapphireCardinal".to_owned()],
                cc: Vec::new(),
                bcc: Vec::new(),
            },
            subject: "ft-dezx8.1 fallback coordination".to_owned(),
            body_policy: BodyPolicy {
                body_sha256: digest(),
                body_storage: BodyStoragePolicy::DigestOnly,
                body_preview_redacted: Some("Coordination body stored by digest only.".to_owned()),
                body_byte_count: 128,
                max_retained_bytes: 4096,
                raw_body_retained: false,
            },
            importance: OutboxImportance::Normal,
            ack_required: false,
            attachments: Vec::new(),
            source_operation: SourceOperation::SendMessage,
            failure_reason: FailureReason {
                class: FailureClass::AgentMailUnavailable,
                summary: "Agent Mail API unavailable after the allowed retry.".to_owned(),
                retry_count: 1,
                retry_limit: 1,
                last_attempt_at: "2026-05-29T13:35:10Z".to_owned(),
            },
            state: OutboxState::Queued,
            state_reason: None,
            operator_decision: None,
            replay_receipt: None,
            retention: RetentionPolicy {
                retain_until: "2026-06-28T13:35:00Z".to_owned(),
                automatic_discard: false,
                redaction: vec![
                    RetentionRedaction::BodyDigestOnly,
                    RetentionRedaction::BodyPreviewRedacted,
                    RetentionRedaction::AttachmentRefsOnly,
                ],
            },
            reservation_intent: None,
            beads_fallback: None,
        }
    }

    fn valid_write_request() -> AgentMailOutboxWriteRequest {
        AgentMailOutboxWriteRequest {
            agent: OutboxAgentIdentity {
                name: "IvoryCreek".to_owned(),
                program: "codex-cli".to_owned(),
                model: "gpt-5-codex".to_owned(),
                project_key: "/Users/jemanuel/projects/frankenterm".to_owned(),
            },
            thread_id: Some("ft-dezx8.2".to_owned()),
            recipients: OutboxRecipients {
                to: vec!["SapphireCardinal".to_owned()],
                cc: vec!["YellowHorse".to_owned()],
                bcc: Vec::new(),
            },
            subject: "ft-dezx8.2 fallback coordination".to_owned(),
            body_markdown: "Agent Mail send failed after retry; queueing fallback intent."
                .to_owned(),
            body_preview_redacted: Some(
                "Agent Mail send failed after retry; queueing fallback intent.".to_owned(),
            ),
            importance: OutboxImportance::Normal,
            ack_required: false,
            attachments: Vec::new(),
            source_operation: SourceOperation::SendMessage,
            reservation_intent: None,
            beads_fallback: None,
            created_at: "2026-05-29T14:05:33Z".to_owned(),
        }
    }

    fn valid_replay_dry_run() -> AgentMailOutboxReplayDryRun {
        AgentMailOutboxReplayDryRun {
            checked_at: "2026-05-29T14:10:00Z".to_owned(),
            available_recipients: vec!["SapphireCardinal".to_owned()],
            ack_available: true,
            available_attachment_paths: Vec::new(),
            delivered_message_id: None,
        }
    }

    fn valid_fixture_payloads() -> [&'static str; 10] {
        [
            include_str!(
                "../../../fixtures/agent-mail-outage-spool/valid/agent-mail-unavailable.json"
            ),
            include_str!("../../../fixtures/agent-mail-outage-spool/valid/send-timeout.json"),
            include_str!("../../../fixtures/agent-mail-outage-spool/valid/contact-blocked.json"),
            include_str!(
                "../../../fixtures/agent-mail-outage-spool/valid/ack-required-message.json"
            ),
            include_str!("../../../fixtures/agent-mail-outage-spool/valid/reservation-intent.json"),
            include_str!(
                "../../../fixtures/agent-mail-outage-spool/valid/reservation-conflict.json"
            ),
            include_str!(
                "../../../fixtures/agent-mail-outage-spool/valid/beads-fallback-closeout.json"
            ),
            include_str!(
                "../../../fixtures/agent-mail-outage-spool/valid/stale-owner-handoff.json"
            ),
            include_str!("../../../fixtures/agent-mail-outage-spool/valid/replayed-send.json"),
            include_str!(
                "../../../fixtures/agent-mail-outage-spool/valid/writer-adapter-queued-send.json"
            ),
        ]
    }

    fn valid_fixture_entries() -> Vec<AgentMailOutboxEntry> {
        valid_fixture_payloads()
            .into_iter()
            .map(|fixture| serde_json::from_str(fixture).expect("fixture parses"))
            .collect()
    }

    #[test]
    fn valid_fixture_entries_pass_validation() {
        for entry in valid_fixture_entries() {
            entry.validate().expect("fixture validates");
        }
    }

    #[test]
    fn outbox_surface_summarizes_replay_and_fallback_state() {
        let surface = build_agent_mail_outbox_surface(
            &valid_fixture_entries(),
            vec![
                "fixtures/agent-mail-outage-spool/valid/*.json".to_owned(),
                "fixtures/agent-mail-outage-spool/manifest.json".to_owned(),
            ],
        )
        .expect("surface builds from valid fixtures");

        assert_eq!(surface.contract_id, SURFACE_CONTRACT_ID);
        assert_eq!(surface.source_bead, SURFACE_SOURCE_BEAD);
        assert_eq!(surface.summary.total, 10);
        assert_eq!(surface.summary.queued, 6);
        assert_eq!(surface.summary.replayable, 1);
        assert_eq!(surface.summary.replay_failed, 1);
        assert_eq!(surface.summary.replayed, 1);
        assert_eq!(surface.summary.superseded, 1);
        assert_eq!(surface.summary.delivery_unclaimed, 9);
        assert_eq!(surface.summary.reservation_intents, 2);
        assert_eq!(surface.summary.beads_fallbacks, 4);
        assert_eq!(surface.summary.stale_owner_handoffs, 1);
        assert_eq!(surface.summary.ack_required, 1);
        assert_eq!(
            surface
                .summary
                .by_failure_class
                .get("agent_mail_unavailable"),
            Some(&3)
        );
        assert_eq!(
            surface.summary.by_source_operation.get("send_message"),
            Some(&6)
        );
        assert_eq!(
            surface.summary.by_source_operation.get("file_reservation"),
            Some(&2)
        );
        assert_eq!(surface.summary.by_failure_class.get("timeout"), Some(&1));
        assert_eq!(
            surface.summary.by_failure_class.get("reservation_conflict"),
            Some(&1)
        );
        assert!(
            surface
                .operator_explanations
                .iter()
                .any(|explanation| explanation.contains("delivery is not claimed"))
        );
        assert!(
            surface
                .operator_explanations
                .iter()
                .any(|explanation| explanation.contains("reservation_intent"))
        );
    }

    #[test]
    fn outbox_surface_loader_reads_manifest_and_entries() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let surface = load_agent_mail_outbox_surface(&workspace_root, None, &[])
            .expect("default fixture manifest loads");

        assert_eq!(surface.summary.total, 10);
        assert!(
            surface
                .input_refs
                .iter()
                .any(|path| path == DEFAULT_OUTBOX_MANIFEST_PATH)
        );
        assert!(
            surface
                .entries
                .iter()
                .any(|entry| entry.delivery_claim == OutboxDeliveryClaim::AgentMailDeliveryRecorded)
        );
    }

    #[test]
    fn outbox_surface_loader_rejects_traversal_input_paths() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");

        // Absolute path (would read an arbitrary host file).
        let abs =
            load_agent_mail_outbox_surface(&workspace_root, None, &[PathBuf::from("/etc/passwd")]);
        assert!(
            matches!(
                abs,
                Err(AgentMailOutboxSurfaceError::Validation(
                    AgentMailOutboxValidationError::UnsafePath { .. }
                ))
            ),
            "absolute --entry must be rejected, got {abs:?}"
        );

        // Parent-escape via `..` (would escape the workspace root).
        let escape = load_agent_mail_outbox_surface(
            &workspace_root,
            Some(Path::new("../../../../etc/hosts")),
            &[],
        );
        assert!(
            matches!(
                escape,
                Err(AgentMailOutboxSurfaceError::Validation(
                    AgentMailOutboxValidationError::UnsafePath { .. }
                ))
            ),
            "escaping --manifest must be rejected, got {escape:?}"
        );
    }

    #[test]
    fn outbox_surface_redacts_bcc_names_and_marks_delivery_claims() {
        let mut entry = valid_entry();
        entry.recipients.bcc = vec!["HiddenRiver".to_owned(), "QuietHill".to_owned()];
        let replayed = dry_run_replay_outbox_entry(
            entry.clone(),
            &AgentMailOutboxReplayDryRun {
                checked_at: "2026-05-29T14:10:00Z".to_owned(),
                available_recipients: vec![
                    "SapphireCardinal".to_owned(),
                    "HiddenRiver".to_owned(),
                    "QuietHill".to_owned(),
                ],
                ack_available: true,
                available_attachment_paths: Vec::new(),
                delivered_message_id: Some("agent-mail-msg-ft-dezx8-4-1".to_owned()),
            },
        )
        .expect("duplicate delivery suppresses replay");

        let surface = build_agent_mail_outbox_surface(
            &[entry, replayed],
            vec!["fixtures/agent-mail-outage-spool/valid/bcc-case.json".to_owned()],
        )
        .expect("surface builds");

        assert_eq!(surface.summary.total, 2);
        assert_eq!(surface.summary.replayed, 1);
        assert_eq!(surface.summary.delivery_unclaimed, 1);
        let queued = surface
            .entries
            .iter()
            .find(|row| row.delivery_claim == OutboxDeliveryClaim::NotDelivered)
            .expect("queued row present");
        assert_eq!(queued.recipients.bcc_count, 2);
        assert_eq!(queued.recipients.total, 3);
        assert!(
            !serde_json::to_value(queued)
                .expect("serialize queued row")
                .to_string()
                .contains("HiddenRiver")
        );
        let delivered = surface
            .entries
            .iter()
            .find(|row| row.delivery_claim == OutboxDeliveryClaim::AgentMailDeliveryRecorded)
            .expect("delivered row present");
        assert_eq!(
            delivered.delivered_message_id.as_deref(),
            Some("agent-mail-msg-ft-dezx8-4-1")
        );
    }

    #[test]
    fn deterministic_replay_id_uses_all_seed_parts() {
        let seed = ReplayIdSeed {
            project_key: "/repo",
            agent_name: "IvoryCreek",
            thread_id: Some("ft-dezx8.1"),
            recipients_digest: "to:SapphireCardinal",
            subject_digest: "subject",
            body_digest: "body",
            source_operation: SourceOperation::SendMessage,
            created_at_bucket: "2026-05-29T13:35Z",
        };
        let first = deterministic_replay_id(&seed);
        let second = deterministic_replay_id(&seed);
        let mut reply_seed = seed.clone();
        reply_seed.source_operation = SourceOperation::ReplyMessage;

        assert_eq!(first, second);
        assert_ne!(first, deterministic_replay_id(&reply_seed));
        assert!(first.starts_with("amq1-"));
        assert_eq!(first.len(), 29);
    }

    #[test]
    fn writer_adapter_queues_failed_send_after_allowed_retry() {
        let request = valid_write_request();
        let failure = AgentMailOutboxFailure::classified(
            "API error: Agent Mail send returned HTTP 503",
            AGENT_MAIL_RETRY_LIMIT,
            "2026-05-29T14:05:38Z",
        );

        let entry = build_queued_outbox_entry(request.clone(), failure.clone())
            .expect("failed send queues after retry");
        let repeat =
            build_queued_outbox_entry(request.clone(), failure).expect("same write repeats");

        assert_eq!(entry.replay_id, repeat.replay_id);
        assert_eq!(entry.state, OutboxState::Queued);
        assert_eq!(entry.source_operation, SourceOperation::SendMessage);
        assert_eq!(entry.failure_reason.class, FailureClass::ApiError);
        assert_eq!(
            entry.failure_reason.summary,
            "API error: Agent Mail send returned HTTP 503"
        );
        assert_eq!(entry.failure_reason.retry_count, AGENT_MAIL_RETRY_LIMIT);
        assert_eq!(entry.failure_reason.retry_limit, AGENT_MAIL_RETRY_LIMIT);
        assert_eq!(
            entry.body_policy.body_sha256,
            sha256_hex(request.body_markdown.as_bytes())
        );
        assert_eq!(
            entry.body_policy.body_storage,
            BodyStoragePolicy::DigestOnly
        );
        assert!(!entry.body_policy.raw_body_retained);
        assert_eq!(entry.retention.retain_until, "2026-06-28T14:05:33Z");
        assert!(
            entry
                .retention
                .redaction
                .contains(&RetentionRedaction::BodyDigestOnly)
        );
        assert!(
            entry
                .retention
                .redaction
                .contains(&RetentionRedaction::BodyPreviewRedacted)
        );
        entry.validate().expect("queued entry validates");
    }

    #[test]
    fn dry_run_verifier_marks_queued_entry_ready_for_replay() {
        let entry = dry_run_replay_outbox_entry(valid_entry(), &valid_replay_dry_run())
            .expect("dry-run ok");

        assert_eq!(entry.state, OutboxState::ReplayDryRunOk);
        assert_eq!(
            entry
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.dry_run_at.as_deref()),
            Some("2026-05-29T14:10:00Z")
        );
        assert_eq!(
            entry
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.delivered_message_id.as_deref()),
            None
        );
        entry.validate().expect("dry-run entry validates");
    }

    #[test]
    fn dry_run_verifier_suppresses_duplicate_when_message_already_delivered() {
        let mut dry_run = valid_replay_dry_run();
        dry_run.delivered_message_id = Some("agent-mail-msg-ft-dezx8-3-6372".to_owned());

        let entry =
            dry_run_replay_outbox_entry(valid_entry(), &dry_run).expect("duplicate is replayed");

        assert_eq!(entry.state, OutboxState::Replayed);
        assert_eq!(
            entry
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.dry_run_at.as_deref()),
            Some("2026-05-29T14:10:00Z")
        );
        assert_eq!(
            entry
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.replayed_at.as_deref()),
            Some("2026-05-29T14:10:00Z")
        );
        assert_eq!(
            entry
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.delivered_message_id.as_deref()),
            Some("agent-mail-msg-ft-dezx8-3-6372")
        );
        entry.validate().expect("replayed entry validates");
    }

    #[test]
    fn replay_delivery_transition_is_idempotent_for_same_message() {
        let ready = dry_run_replay_outbox_entry(valid_entry(), &valid_replay_dry_run())
            .expect("dry-run ok");
        let replayed = mark_outbox_entry_replayed(
            ready,
            "2026-05-29T14:11:00Z",
            "agent-mail-msg-ft-dezx8-3-6373",
        )
        .expect("delivery receipt records");
        let repeated = mark_outbox_entry_replayed(
            replayed.clone(),
            "2026-05-29T14:12:00Z",
            "agent-mail-msg-ft-dezx8-3-6373",
        )
        .expect("same delivery receipt is idempotent");

        assert_eq!(repeated, replayed);
    }

    #[test]
    fn ack_required_dry_run_failure_records_structured_reason() {
        let mut entry = valid_entry();
        entry.ack_required = true;
        let mut dry_run = valid_replay_dry_run();
        dry_run.ack_available = false;

        let failed = dry_run_replay_outbox_entry(entry, &dry_run).expect("ack blocker records");

        assert_eq!(failed.state, OutboxState::ReplayFailed);
        assert_eq!(
            failed
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.failure_summary.as_deref()),
            Some("ack_required replay blocked because ack delivery is unavailable")
        );
        failed.validate().expect("failed entry validates");
    }

    #[test]
    fn contact_unavailable_dry_run_failure_records_structured_reason() {
        let mut dry_run = valid_replay_dry_run();
        dry_run.available_recipients.clear();

        let failed =
            dry_run_replay_outbox_entry(valid_entry(), &dry_run).expect("contact blocker records");

        assert_eq!(failed.state, OutboxState::ReplayFailed);
        assert_eq!(
            failed
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.failure_summary.as_deref()),
            Some("recipient/contact unavailable for replay (1 missing)")
        );
    }

    #[test]
    fn dry_run_verifier_checks_secondary_recipient_roles() {
        let mut entry = valid_entry();
        entry.recipients.cc = vec!["YellowHorse".to_owned()];
        entry.recipients.bcc = vec!["GreenLake".to_owned()];

        let failed = dry_run_replay_outbox_entry(entry, &valid_replay_dry_run())
            .expect("secondary-recipient blocker records");

        assert_eq!(failed.state, OutboxState::ReplayFailed);
        assert_eq!(
            failed
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.failure_summary.as_deref()),
            Some("recipient/contact unavailable for replay (2 missing)")
        );
    }

    #[test]
    fn dry_run_verifier_records_missing_attachment_blocker() {
        let mut entry = valid_entry();
        entry.attachments = vec![AttachmentRef {
            path: "docs/outbox-proof.txt".to_owned(),
            sha256: Some(digest()),
            byte_count: 128,
            content_type: Some("text/plain".to_owned()),
            retention: AttachmentRetention::DigestOnly,
        }];

        let failed = dry_run_replay_outbox_entry(entry, &valid_replay_dry_run())
            .expect("attachment blocker records");

        assert_eq!(failed.state, OutboxState::ReplayFailed);
        assert_eq!(
            failed
                .replay_receipt
                .as_ref()
                .and_then(|receipt| receipt.failure_summary.as_deref()),
            Some("attachment unavailable for replay (1 missing)")
        );
    }

    #[test]
    fn replay_delivery_requires_prior_dry_run_state() {
        assert!(matches!(
            mark_outbox_entry_replayed(
                valid_entry(),
                "2026-05-29T14:11:00Z",
                "agent-mail-msg-ft-dezx8-3-6374"
            ),
            Err(AgentMailOutboxReplayError::IneligibleState {
                state: OutboxState::Queued,
                transition: "mark replayed"
            })
        ));
    }

    #[test]
    fn writer_adapter_refuses_to_queue_before_retry_is_exhausted() {
        let failure = AgentMailOutboxFailure::classified(
            "connection refused while sending Agent Mail message",
            0,
            "2026-05-29T14:05:38Z",
        );

        assert!(matches!(
            build_queued_outbox_entry(valid_write_request(), failure),
            Err(AgentMailOutboxWriterError::RetryBudgetRemaining {
                retry_count: 0,
                retry_limit: AGENT_MAIL_RETRY_LIMIT,
                remaining: 1
            })
        ));
    }

    #[test]
    fn writer_adapter_classifies_failures_without_rewriting_summary() {
        for (summary, class) in [
            (
                "connection refused while sending Agent Mail message",
                FailureClass::ApiUnreachable,
            ),
            ("Agent Mail request timed out", FailureClass::Timeout),
            (
                "Agent Mail file reservation reported a reservation conflict",
                FailureClass::ReservationConflict,
            ),
            (
                "Contact permission blocked by policy",
                FailureClass::ContactPermissionBlocked,
            ),
            (
                "ack unavailable for ack_required message",
                FailureClass::AckUnavailable,
            ),
            (
                "API error: Agent Mail send returned HTTP 503",
                FailureClass::ApiError,
            ),
        ] {
            let failure = AgentMailOutboxFailure::classified(
                summary,
                AGENT_MAIL_RETRY_LIMIT,
                "2026-05-29T14:05:38Z",
            );
            assert_eq!(failure.class, class);
            assert_eq!(failure.summary, summary);
        }
    }

    #[test]
    fn writer_adapter_requires_reservation_intent_for_reservation_operations() {
        let mut request = valid_write_request();
        request.source_operation = SourceOperation::FileReservation;
        let failure = AgentMailOutboxFailure::classified(
            "Agent Mail unavailable while reserving files",
            AGENT_MAIL_RETRY_LIMIT,
            "2026-05-29T14:05:38Z",
        );

        assert!(matches!(
            build_queued_outbox_entry(request, failure),
            Err(AgentMailOutboxWriterError::MissingReservationIntent {
                operation: SourceOperation::FileReservation
            })
        ));
    }

    #[test]
    fn writer_guidance_does_not_authorize_agent_mail_repair_or_restart() {
        let guidance = OUTBOX_WRITER_FALLBACK_GUIDANCE
            .join("\n")
            .to_ascii_lowercase();

        for command in FORBIDDEN_AGENT_MAIL_RECOVERY_COMMANDS {
            assert!(!guidance.contains(command));
        }
        assert!(guidance.contains("delivery is not claimed"));
    }

    #[test]
    fn rejects_raw_body_retention() {
        let mut entry = valid_entry();
        entry.body_policy.raw_body_retained = true;

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::RawBodyRetained)
        ));
    }

    #[test]
    fn rejects_secret_preview() {
        let mut entry = valid_entry();
        entry.body_policy.body_preview_redacted =
            Some("accidental token=sk-live-123456".to_owned());

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::SensitiveBodyPreview)
        ));
    }

    #[test]
    fn rejects_raw_pane_text_preview() {
        let mut entry = valid_entry();
        entry.body_policy.body_preview_redacted =
            Some("raw pane text from ft robot get-text".to_owned());

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::RawPaneText)
        ));
    }

    #[test]
    fn rejects_absolute_attachment_path() {
        let mut entry = valid_entry();
        entry.attachments.push(AttachmentRef {
            path: "/tmp/outbox.log".to_owned(),
            sha256: Some(digest()),
            byte_count: 10,
            content_type: Some("text/plain".to_owned()),
            retention: AttachmentRetention::DigestOnly,
        });

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::UnsafePath { .. })
        ));
    }

    #[test]
    fn rejects_ambiguous_timestamp() {
        let mut entry = valid_entry();
        entry.created_at = "2026-05-29 13:35:00".to_owned();

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::InvalidTimestamp { .. })
        ));
    }

    #[test]
    fn discarded_state_requires_operator_decision() {
        let mut entry = valid_entry();
        entry.state = OutboxState::DiscardedByOperator;

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::MissingOperatorDecision { .. })
        ));
    }

    #[test]
    fn replayed_state_requires_delivery_receipt() {
        let mut entry = valid_entry();
        entry.state = OutboxState::Replayed;

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::MissingReplayReceipt { .. })
        ));
    }

    #[test]
    fn reservation_intent_rejects_short_ttl() {
        let mut entry = valid_entry();
        entry.source_operation = SourceOperation::FileReservation;
        entry.reservation_intent = Some(ReservationIntent {
            paths: vec!["crates/frankenterm-core/src/agent_mail_outbox.rs".to_owned()],
            exclusive: true,
            ttl_seconds: 10,
            reason_sha256: digest(),
            reason_preview_redacted: Some("Reserve the outbox contract files.".to_owned()),
        });

        assert!(matches!(
            entry.validate(),
            Err(AgentMailOutboxValidationError::InvalidReservationTtl { .. })
        ));
    }

    #[test]
    fn redact_outbox_text_strips_secrets_ansi_and_raw_pane_markers() {
        let raw = "Mission \u{1b}[31mstart\u{1b}[0m sk-live-secret999 password=hunter2 ghp_abc123 Bearer tok987 raw pane ft robot get-text";
        let redacted = redact_outbox_text(raw, MAX_BODY_PREVIEW_BYTES);
        assert!(!contains_secret_like(&redacted));
        assert!(!contains_raw_pane_text_marker(&redacted));
        assert!(!redacted.contains("sk-live-secret999"));
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("ghp_abc123"));
        assert!(!redacted.contains("tok987"));
        validate_preview(&redacted).expect("redacted preview must validate");
    }

    #[test]
    fn outbox_store_persists_enforces_bounds_isolates_corrupt_and_loads_live_surface() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = AgentMailOutboxStore::new(
            tmp.path(),
            AgentMailOutboxStoreConfig {
                max_entries: 1,
                max_total_bytes: DEFAULT_OUTBOX_MAX_TOTAL_BYTES,
            },
        );
        let entry1 = valid_entry();
        let state1 = OutboxEntryReconciliationState {
            replay_id: entry1.replay_id.clone(),
            operation_id: "op-1".to_owned(),
            project_key: entry1.agent.project_key.clone(),
            actor: entry1.agent.name.clone(),
            mission_id: Some("mission-1".to_owned()),
            task_id: Some("ft-1".to_owned()),
            thread_id: entry1.thread_id.clone(),
            outcome_certainty: OutboxOutcomeCertainty::NotSubmitted,
            reservation_expires_at: None,
            reservation_superseded: false,
            replay_subject_redacted: entry1.subject.clone(),
            replay_body_redacted: "redacted body".to_owned(),
            envelope_json_redacted: None,
        };
        store.enqueue(entry1.clone(), state1).expect("enqueue 1");

        // Second distinct entry fails closed with QueueFull (no auto-discard).
        let mut entry2 = valid_entry();
        entry2.replay_id = "amq1-abcdef0123456789abcdef01".to_owned();
        let state2 = OutboxEntryReconciliationState {
            replay_id: entry2.replay_id.clone(),
            operation_id: "op-2".to_owned(),
            project_key: entry2.agent.project_key.clone(),
            actor: entry2.agent.name.clone(),
            mission_id: Some("mission-1".to_owned()),
            task_id: Some("ft-2".to_owned()),
            thread_id: entry2.thread_id.clone(),
            outcome_certainty: OutboxOutcomeCertainty::NotSubmitted,
            reservation_expires_at: None,
            reservation_superseded: false,
            replay_subject_redacted: entry2.subject.clone(),
            replay_body_redacted: "redacted body 2".to_owned(),
            envelope_json_redacted: None,
        };
        assert!(matches!(
            store.enqueue(entry2, state2),
            Err(AgentMailOutboxStoreError::QueueFull {
                current_entries: 1,
                max_entries: 1,
                ..
            })
        ));

        // Inject a corrupt entry file and confirm recovery isolates it while keeping entry1.
        std::fs::write(
            store
                .entries_dir()
                .join("amq1-deadbeefdeadbeefdeadbeef.json"),
            b"{not valid json",
        )
        .expect("write corrupt entry");
        let recovered = store.recover().expect("recover");
        assert_eq!(recovered.entries.len(), 1);
        assert_eq!(recovered.entries[0].replay_id, entry1.replay_id);
        assert_eq!(recovered.corrupt_entries.len(), 1);

        // Live surface reader automatically discovers `.ft/agent-mail-outbox/manifest.json`.
        let surface = load_agent_mail_outbox_surface(tmp.path(), None, &[])
            .expect("live surface auto-discovery");
        assert_eq!(surface.summary.total, 1);
        assert_eq!(surface.entries[0].replay_id, entry1.replay_id);
    }
}
