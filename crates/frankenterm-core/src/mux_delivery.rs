//! Delivery stage authority, mixed guardian recovery reconciliation, and
//! portable differential trace fixtures for the FrankenTerm multiplexer.
//!
//! This module is deliberately free of host async runtimes, OS PTY handles, and
//! VT parsers so the exact same delivery-stage contracts and production-emitted
//! traces can be validated locally and consumed directly by portable
//! multiplexer replay suites.
//!
//! # Core Distinctions
//!
//! Legacy mux enqueue paths acknowledge a request as soon as a frame enters an
//! in-memory transport queue (`DeliveryAckStage::Queued`). That never proves
//! that a remote client rendered the frame (`DeliveryAckStage::Applied`), that
//! a PTY accepted bytes (`DeliveryAckStage::Written` / `Applied`), or that a
//! guardian journal / recovery root synced the effect (`DeliveryAckStage::Durable`).
//!
//! Whenever a boundary is interrupted after admission or a partial/indeterminate
//! write, the obligation transitions to [`DeliveryAckStage::Unresolved`] with
//! `replay_permitted = false`. Recovery preserves unresolved entries and fences
//! blind replay rather than risking duplicate keystrokes or commands.

use crate::mux_recovery_image::{CheckpointAuthority, MuxRecoveryImage, MuxRecoveryImageError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

/// Stable schema identifier for portable mux delivery differential traces.
pub const MUX_DELIVERY_TRACE_SCHEMA_VERSION: &str = "ft.mux-delivery-trace.v1";

/// Maximum events admitted in a single bounded differential trace fixture.
pub const MAX_DELIVERY_TRACE_EVENTS: usize = 16_384;

/// Maximum obligations admitted in a single reconciliation pass.
pub const MAX_RECONCILED_OBLIGATIONS: usize = 8_192;

/// Explicit errors produced while validating delivery authority, traces, or
/// mixed recovery reconciliation inputs.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MuxDeliveryError {
    #[error("invalid recovery image: {0}")]
    InvalidRecoveryImage(#[from] MuxRecoveryImageError),

    #[error("unsupported delivery trace schema version '{0}'")]
    UnsupportedTraceSchema(String),

    #[error("delivery trace exceeds maximum event count ({count} > {limit})")]
    TraceEventLimitExceeded { count: usize, limit: usize },

    #[error("reconciliation input '{resource}' exceeds limit ({count} > {limit})")]
    ReconciliationLimitExceeded {
        resource: &'static str,
        count: usize,
        limit: usize,
    },

    #[error("invalid hex authority field '{field}' (expected {expected_bytes} bytes)")]
    InvalidHexAuthority {
        field: &'static str,
        expected_bytes: usize,
    },

    #[error("restored topology requires a fresh mux incarnation (source and target both '{0}')")]
    SameIncarnationRestore(String),

    #[error("duplicate guardian adoption candidate for pane {0}")]
    DuplicateAdoptionCandidate(usize),

    #[error("duplicate client focus entry for client '{0}'")]
    DuplicateClientFocus(String),

    #[error("unresolved input obligation for client '{client_id}' serial {input_serial} illegally permits blind replay")]
    UnresolvedInputPermitsReplay {
        client_id: String,
        input_serial: u64,
    },

    #[error("partial input prefix {applied_bytes} is invalid for requested length {requested_bytes}")]
    InvalidPartialPrefix {
        applied_bytes: u32,
        requested_bytes: u32,
    },

    #[error("trace sequence {observed} is not strictly greater than previous {previous}")]
    NonMonotonicTraceSequence { previous: u64, observed: u64 },

    #[error("trace event {trace_seq} violated bounded queue invariant: depth {depth} > limit {limit}")]
    QueueBoundExceeded {
        trace_seq: u64,
        depth: usize,
        limit: usize,
    },

    #[error("trace event {trace_seq} collapsed acknowledgement stage: {detail}")]
    StageCollapseViolation { trace_seq: u64, detail: String },

    #[error("trace event {trace_seq} violated recovery honesty invariant: {detail}")]
    RecoveryHonestyViolation { trace_seq: u64, detail: String },

    #[error("trace event {trace_seq} violated input non-duplication invariant: {detail}")]
    DuplicateInputViolation { trace_seq: u64, detail: String },
}

/// Authoritative acknowledgement stage for a render or input delivery obligation.
///
/// Enqueueing (`Queued`) is explicitly separated from writing bytes (`Written`),
/// applying at the renderer or PTY (`Applied`), and fsynced journal/checkpoint
/// persistence (`Durable`). Interrupted boundaries with uncertain side effects
/// are recorded as `Unresolved` and never collapsed into `KnownNotApplied` or
/// `Durable`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryAckStage {
    /// Admitted to an in-memory server or transport queue (legacy enqueue ack).
    Queued,
    /// Crossed wire write or OS PTY write boundary, awaiting apply/sync proof.
    Written,
    /// Client renderer committed atomic application or PTY accepted exact bytes.
    Applied,
    /// Persisted and synced in durable guardian journal or authenticated root.
    Durable,
    /// Boundary interrupted after admission/write; preserve without blind replay.
    Unresolved,
    /// Proven zero-effect refusal or retryable zero-byte outcome.
    KnownNotApplied,
}

impl DeliveryAckStage {
    /// Whether this stage proves the client renderer or target PTY applied data.
    #[must_use]
    pub const fn proves_applied(self) -> bool {
        matches!(self, Self::Applied | Self::Durable)
    }

    /// Whether this stage proves durable persistence across process crash.
    #[must_use]
    pub const fn proves_durable(self) -> bool {
        matches!(self, Self::Durable)
    }

    /// Whether an obligation at this stage must be preserved without blind replay.
    #[must_use]
    pub const fn requires_preservation_without_replay(self) -> bool {
        matches!(self, Self::Unresolved)
    }

    /// Check whether advancing an obligation from `self` to `next` obeys
    /// stage honesty (e.g., `Durable` never regresses to `Queued`, and
    /// `KnownNotApplied` never becomes `Applied` without a fresh attempt).
    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Queued,
                Self::Queued
                    | Self::Written
                    | Self::Applied
                    | Self::Durable
                    | Self::Unresolved
                    | Self::KnownNotApplied
            ) | (
                Self::Written,
                Self::Written | Self::Applied | Self::Durable | Self::Unresolved
            ) | (
                Self::Applied,
                Self::Applied | Self::Durable | Self::Unresolved
            ) | (Self::Durable, Self::Durable)
                | (
                    Self::Unresolved,
                    Self::Unresolved | Self::Applied | Self::Durable
                )
                | (Self::KnownNotApplied, Self::KnownNotApplied)
        )
    }
}

impl fmt::Display for DeliveryAckStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Queued => "queued",
            Self::Written => "written",
            Self::Applied => "applied",
            Self::Durable => "durable",
            Self::Unresolved => "unresolved",
            Self::KnownNotApplied => "known_not_applied",
        };
        f.write_str(label)
    }
}

/// Ordered stream and sequence offsets carried across server, client, journal,
/// and recovery boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeliveryOrderedOffsets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_serial: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_bytes_requested: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_bytes_applied: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_byte_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_state_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
}

impl DeliveryOrderedOffsets {
    /// Validate partial-write prefix bounds when both requested and applied
    /// counts are present.
    pub fn validate(&self) -> Result<(), MuxDeliveryError> {
        if let (Some(requested), Some(applied)) =
            (self.input_bytes_requested, self.input_bytes_applied)
            && applied > requested
        {
            return Err(MuxDeliveryError::InvalidPartialPrefix {
                applied_bytes: applied,
                requested_bytes: requested,
            });
        }
        Ok(())
    }

    /// True when this offset record represents a strict partial PTY write
    /// (`0 < applied < requested`).
    #[must_use]
    pub const fn is_partial_input_write(&self) -> bool {
        match (self.input_bytes_requested, self.input_bytes_applied) {
            (Some(requested), Some(applied)) => applied > 0 && applied < requested,
            _ => false,
        }
    }
}

/// Restart-safe authority envelope bound to one delivery event or obligation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeliveryAuthorityEnvelope {
    /// Canonical lowercase hex of the 16-byte `MuxSessionIncarnation`.
    pub session_incarnation: String,
    /// Canonical lowercase hex of the 16-byte `TopologyStreamId`, when bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_stream_id: Option<String>,
    /// Monotonic `TopologyRevision` observed when this event was authorized.
    pub topology_revision: u64,
    pub pane_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_uuid: Option<String>,
    /// Canonical lowercase hex of the 16-byte pane registration wire identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_registration: Option<String>,
    pub ordered_offsets: DeliveryOrderedOffsets,
    pub stage: DeliveryAckStage,
}

impl DeliveryAuthorityEnvelope {
    /// Validate hex authority lengths and offset invariants.
    pub fn validate(&self) -> Result<(), MuxDeliveryError> {
        validate_hex_bytes("session_incarnation", &self.session_incarnation, 16)?;
        if let Some(stream_id) = &self.topology_stream_id {
            validate_hex_bytes("topology_stream_id", stream_id, 16)?;
        }
        if let Some(registration) = &self.pane_registration {
            validate_hex_bytes("pane_registration", registration, 16)?;
        }
        self.ordered_offsets.validate()?;
        Ok(())
    }
}

/// Reason an input obligation could not be proven either zero-effect or fully
/// durable and therefore must be preserved without blind replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedInputReason {
    /// Guardian input journal persisted `AcceptedNotDurable` before interruption.
    AcceptedNotDurableFence,
    /// Reply dropped after write or side effect began.
    ReplyLostAfterWrite,
    /// Journal fsync or terminal record publication failed after PTY write.
    JournalSyncInterrupted,
    /// Guardian daemon was unavailable while settling an input obligation.
    GuardianUnavailable,
    /// A partial PTY write applied a prefix, leaving the remainder unconfirmed.
    PartialWriteRemainderUnconfirmed,
    /// Writer callback panicked or task was cancelled after side-effect entry.
    CallbackPanickedOrCancelled,
    /// Guardian census reported an unsettled input effect during adoption.
    RecoveryUnsettledEffect,
}

/// Preserved input obligation that must survive guardian unavailability and
/// mixed recovery without ever being blindly replayed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UnresolvedInputObligation {
    pub client_id: String,
    pub pane_id: usize,
    pub pane_uuid: String,
    /// Canonical lowercase hex of the 16-byte pane registration wire identity.
    pub pane_registration: String,
    pub input_serial: u64,
    pub requested_bytes: u32,
    /// Present when an exact durable or applied prefix is known (`0 < k <= requested`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_prefix_bytes: Option<u32>,
    /// Optional SHA-256 hex digest of the original payload for exact retry matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_sha256_hex: Option<String>,
    pub stage: DeliveryAckStage,
    pub reason: UnresolvedInputReason,
    /// Always `false` for unresolved/indeterminate or already-applied-prefix entries.
    pub replay_permitted: bool,
}

impl UnresolvedInputObligation {
    /// Validate invariants: unresolved or partially-applied entries may never
    /// authorize blind replay.
    pub fn validate(&self) -> Result<(), MuxDeliveryError> {
        validate_hex_bytes("pane_registration", &self.pane_registration, 16)?;
        if let Some(digest) = &self.payload_sha256_hex {
            validate_hex_bytes("payload_sha256_hex", digest, 32)?;
        }
        if let Some(applied) = self.applied_prefix_bytes
            && (applied == 0 || applied > self.requested_bytes)
        {
            return Err(MuxDeliveryError::InvalidPartialPrefix {
                applied_bytes: applied,
                requested_bytes: self.requested_bytes,
            });
        }
        if self.replay_permitted
            && (self.stage != DeliveryAckStage::KnownNotApplied
                || self.applied_prefix_bytes.is_some())
        {
            return Err(MuxDeliveryError::UnresolvedInputPermitsReplay {
                client_id: self.client_id.clone(),
                input_serial: self.input_serial,
            });
        }
        Ok(())
    }
}

/// Outstanding render delivery obligation captured from a prior mux incarnation
/// or disconnected client generation.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutstandingRenderObligation {
    pub session_incarnation: String,
    pub topology_stream_id: String,
    pub topology_revision: u64,
    pub pane_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_uuid: Option<String>,
    pub render_generation: u64,
    pub attempt: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_state_sequence: Option<u64>,
    pub resulting_state_sequence: u64,
    pub stage: DeliveryAckStage,
    pub redirtied_in_flight: bool,
    pub pending_alerts: usize,
}

impl OutstandingRenderObligation {
    pub fn validate(&self) -> Result<(), MuxDeliveryError> {
        validate_hex_bytes("session_incarnation", &self.session_incarnation, 16)?;
        validate_hex_bytes("topology_stream_id", &self.topology_stream_id, 16)?;
        Ok(())
    }
}

/// Captured per-client focus and active-workspace metadata for recovery.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecoveryClientFocusEntry {
    pub client_id: String,
    pub active_workspace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_window_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_tab_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_pane_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_pane_uuid: Option<String>,
    /// Exact 16-byte registration wire identity observed when focus was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_pane_registration: Option<String>,
}

/// Live census status reported by a guardian for a pane during mixed recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardianCandidateStatus {
    /// Guardian verified custody and leased the live child to the successor mux.
    LiveClaimedBySuccessor,
    /// Guardian holds an unsettled input or checkpoint effect; takeover fenced.
    LiveHeldUnsettled,
    /// Child process exited cleanly or was closed before takeover.
    Ended,
    /// Guardian quarantined the pane due to prior indeterminate protocol state.
    Quarantined,
    /// Guardian has no live child matching this pane.
    NotFound,
    /// Guardian daemon was unreachable or unconfigured.
    GuardianUnavailable,
}

/// Guardian adoption evidence supplied for one pane during mixed recovery.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GuardianAdoptionCandidate {
    pub pane_id: usize,
    pub pane_uuid: String,
    /// Registration wire identity asserted by the adoption candidate, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_registration: Option<String>,
    /// Prior mux incarnation asserted by the guardian lease/census.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_mux_incarnation: Option<String>,
    /// Guardian incarnation UUID string observed during handshake/census.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_guardian_incarnation: Option<String>,
    /// Lease generation reported by the guardian.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_guardian_generation: Option<u64>,
    /// Output stream watermark observed by the guardian replay boundary.
    #[serde(default)]
    pub output_watermark_bytes: u64,
    pub status: GuardianCandidateStatus,
}

/// Specific reason a live adoption or client focus binding was rejected as stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleRegistrationReason {
    RegistrationWireIdentityMismatch,
    PaneUuidMismatch,
    MuxIncarnationMismatch,
    GuardianIncarnationMismatch,
    GuardianGenerationMismatch,
    ModelOnlyPaneCannotAdoptLive,
    PaneAbsentFromRestoredTopology,
    UnknownAdoptionCandidate,
}

/// Authoritative post-reconciliation state of a pane in mixed recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RestoredPaneDisposition {
    /// Authenticated guardian lease claimed and activated for live PTY I/O.
    LiveAdopted {
        guardian_generation: u64,
        output_watermark_bytes: u64,
    },
    /// Model-only checkpoint restored as explicitly non-live inert screen state.
    ModelOnlyInert,
    /// Guardian-backed checkpoint whose guardian is currently unavailable.
    UnadoptedGuardianUnavailable,
    /// Guardian pane has unsettled input/checkpoint obligations and stays fenced.
    HeldUnsettledObligations,
    /// Live adoption candidate failed identity/registration checks and was refused.
    RefusedStaleRegistration { reason: StaleRegistrationReason },
    /// Guardian reported the child ended or quarantined; never promoted to live.
    EndedOrQuarantined,
}

impl RestoredPaneDisposition {
    /// True only when an authenticated live guardian PTY was actually adopted.
    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(self, Self::LiveAdopted { .. })
    }
}

/// Per-pane reconciliation entry inside [`MixedRecoveryReconciliation`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledPaneEntry {
    pub pane_id: usize,
    pub pane_uuid: String,
    pub domain_name: String,
    pub window_id: usize,
    pub tab_id: usize,
    pub checkpoint_is_guardian: bool,
    pub disposition: RestoredPaneDisposition,
    pub has_unresolved_inputs: bool,
}

/// Per-client focus reconciliation result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum ReconciledClientFocus {
    Preserved {
        client_id: String,
        active_workspace: String,
        focused_window_id: Option<usize>,
        focused_tab_id: Option<usize>,
        focused_pane_id: Option<usize>,
        focused_pane_uuid: Option<String>,
        focused_pane_is_live: bool,
    },
    FencedStaleFocus {
        client_id: String,
        active_workspace: String,
        rejected_pane_id: Option<usize>,
        reason: StaleRegistrationReason,
    },
}

/// Reconciled input obligation carried across recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "resolution")]
pub enum ReconciledInputObligation {
    /// Unresolved input preserved verbatim with `replay_permitted == false`.
    PreservedUnresolved {
        obligation: UnresolvedInputObligation,
        pane_input_fenced: bool,
    },
    /// Durable applied prefix verified; retries return duplicate receipt without replay.
    SettledDurablePrefix {
        client_id: String,
        pane_id: usize,
        pane_uuid: String,
        pane_registration: String,
        input_serial: u64,
        requested_bytes: u32,
        applied_bytes: u32,
        replay_permitted: bool,
    },
}

/// Reconciled render obligation from a prior session incarnation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledRenderObligation {
    pub pane_id: usize,
    pub prior_session_incarnation: String,
    pub prior_topology_revision: u64,
    pub prior_stage: DeliveryAckStage,
    pub prior_state_sequence: u64,
    pub requires_authoritative_snapshot: bool,
    pub dropped_unacked_update: bool,
}

/// Preserved structural window layout summary verified during reconciliation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedWindowLayout {
    pub window_id: usize,
    pub stable_window_id: String,
    pub workspace: String,
    pub order_revision: u64,
    pub ordered_tab_ids: Vec<usize>,
    pub active_tab_index: usize,
    pub pane_ids_in_order: Vec<usize>,
}

/// Complete, auditable result of reconciling a validated [`MuxRecoveryImage`]
/// with partial live guardian adoption, stale registrations, per-client focus,
/// and outstanding render/input delivery obligations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MixedRecoveryReconciliation {
    pub source_incarnation_id: String,
    pub target_incarnation_id: String,
    pub recovery_generation: u64,
    pub guardian_available: bool,
    pub preserved_windows: Vec<PreservedWindowLayout>,
    pub panes: Vec<ReconciledPaneEntry>,
    pub refused_orphan_candidates: Vec<(usize, StaleRegistrationReason)>,
    pub client_focus: Vec<ReconciledClientFocus>,
    pub input_obligations: Vec<ReconciledInputObligation>,
    pub render_obligations: Vec<ReconciledRenderObligation>,
}

impl MixedRecoveryReconciliation {
    /// Count of panes genuinely adopted as live guardian PTYs.
    #[must_use]
    pub fn live_adopted_count(&self) -> usize {
        self.panes
            .iter()
            .filter(|entry| entry.disposition.is_live())
            .count()
    }

    /// Count of panes preserved as inert non-live state or refused from live claim.
    #[must_use]
    pub fn non_live_count(&self) -> usize {
        self.panes
            .iter()
            .filter(|entry| !entry.disposition.is_live())
            .count()
    }

    /// Count of preserved unresolved input entries (all have `replay_permitted == false`).
    #[must_use]
    pub fn preserved_unresolved_input_count(&self) -> usize {
        self.input_obligations
            .iter()
            .filter(|entry| matches!(entry, ReconciledInputObligation::PreservedUnresolved { .. }))
            .count()
    }
}

/// Reconcile a validated recovery image with mixed `ModelOnly` and `Guardian`
/// checkpoints, partial live adoption candidates, stale registrations,
/// per-client focus entries, and outstanding input/render delivery obligations.
///
/// Guarantees:
/// - Never promotes a `ModelOnly` pane, unavailable guardian pane, held pane,
///   ended pane, or stale-registration candidate to live state.
/// - Preserves exact window, tab, split, floating, and stack placement order.
/// - Preserves valid per-client focus while fencing stale focus registrations.
/// - Preserves all unresolved input obligations with `replay_permitted == false`.
/// - Retires unacknowledged prior-incarnation render updates to authoritative
///   snapshot resync on client reconnect.
pub fn reconcile_mixed_recovery(
    image: &MuxRecoveryImage,
    target_incarnation_id: &str,
    guardian_available: bool,
    candidates: &[GuardianAdoptionCandidate],
    client_focus: &[RecoveryClientFocusEntry],
    unresolved_inputs: &[UnresolvedInputObligation],
    outstanding_renders: &[OutstandingRenderObligation],
) -> Result<MixedRecoveryReconciliation, MuxDeliveryError> {
    image.validate()?;
    if target_incarnation_id.is_empty() || target_incarnation_id == image.header.mux_incarnation_id
    {
        return Err(MuxDeliveryError::SameIncarnationRestore(
            image.header.mux_incarnation_id.clone(),
        ));
    }
    for (resource, count) in [
        ("candidates", candidates.len()),
        ("client_focus", client_focus.len()),
        ("unresolved_inputs", unresolved_inputs.len()),
        ("outstanding_renders", outstanding_renders.len()),
    ] {
        if count > MAX_RECONCILED_OBLIGATIONS {
            return Err(MuxDeliveryError::ReconciliationLimitExceeded {
                resource,
                count,
                limit: MAX_RECONCILED_OBLIGATIONS,
            });
        }
    }

    let mut candidate_map: HashMap<usize, &GuardianAdoptionCandidate> =
        HashMap::with_capacity(candidates.len());
    for candidate in candidates {
        if candidate_map.insert(candidate.pane_id, candidate).is_some() {
            return Err(MuxDeliveryError::DuplicateAdoptionCandidate(
                candidate.pane_id,
            ));
        }
    }

    let mut validated_inputs = Vec::with_capacity(unresolved_inputs.len());
    let mut panes_with_unresolved_inputs = BTreeSet::new();
    for entry in unresolved_inputs {
        entry.validate()?;
        if entry.stage != DeliveryAckStage::Durable
            && entry.stage != DeliveryAckStage::KnownNotApplied
        {
            panes_with_unresolved_inputs.insert(entry.pane_id);
        }
        validated_inputs.push(entry);
    }

    for render in outstanding_renders {
        render.validate()?;
    }

    // Preserve exact window/tab/pane layout from the validated recovery image.
    let mut pane_location: HashMap<usize, (usize, usize)> = HashMap::with_capacity(image.panes.len());
    let mut preserved_windows = Vec::with_capacity(image.topology.windows.len());
    let mut valid_windows = BTreeSet::new();
    let mut valid_tabs: HashMap<usize, usize> = HashMap::new();
    for window in &image.topology.windows {
        valid_windows.insert(window.window_id);
        let mut ordered_tab_ids = Vec::with_capacity(window.tabs.len());
        let mut pane_ids_in_order = Vec::new();
        for tab in &window.tabs {
            ordered_tab_ids.push(tab.tab_id);
            valid_tabs.insert(tab.tab_id, window.window_id);
            for pane_id in tab.all_pane_ids() {
                pane_location.insert(pane_id, (window.window_id, tab.tab_id));
                pane_ids_in_order.push(pane_id);
            }
        }
        preserved_windows.push(PreservedWindowLayout {
            window_id: window.window_id,
            stable_window_id: window.stable_window_id.clone(),
            workspace: window.workspace.clone(),
            order_revision: window.order_revision,
            ordered_tab_ids,
            active_tab_index: window.active_tab_index,
            pane_ids_in_order,
        });
    }

    let mut image_pane_ids = BTreeSet::new();
    let mut pane_authority_map: HashMap<usize, (&str, String, bool)> =
        HashMap::with_capacity(image.panes.len());
    let mut reconciled_panes = Vec::with_capacity(image.panes.len());

    for pane in &image.panes {
        image_pane_ids.insert(pane.pane_id);
        let expected_reg_hex = hex::encode(pane.checkpoint.registration_wire_identity);
        let (window_id, tab_id) = pane_location
            .get(&pane.pane_id)
            .copied()
            .unwrap_or((0, 0));
        let candidate = candidate_map.get(&pane.pane_id).copied();
        let (checkpoint_is_guardian, disposition) = match &pane.checkpoint.authority {
            CheckpointAuthority::ModelOnly { .. } => {
                // Model-only checkpoints can NEVER become live guardian panes.
                let disposition = match candidate {
                    Some(candidate)
                        if candidate.status == GuardianCandidateStatus::LiveClaimedBySuccessor =>
                    {
                        RestoredPaneDisposition::RefusedStaleRegistration {
                            reason: StaleRegistrationReason::ModelOnlyPaneCannotAdoptLive,
                        }
                    }
                    _ => RestoredPaneDisposition::ModelOnlyInert,
                };
                (false, disposition)
            }
            CheckpointAuthority::Guardian {
                guardian_generation,
                publication,
                ..
            } => {
                let disposition = if !guardian_available {
                    RestoredPaneDisposition::UnadoptedGuardianUnavailable
                } else if let Some(candidate) = candidate {
                    evaluate_guardian_candidate(
                        pane.pane_uuid.as_str(),
                        &expected_reg_hex,
                        &image.header.mux_incarnation_id,
                        *guardian_generation,
                        &publication.guardian_incarnation.to_string(),
                        candidate,
                    )
                } else {
                    RestoredPaneDisposition::UnadoptedGuardianUnavailable
                };
                (true, disposition)
            }
        };

        pane_authority_map.insert(
            pane.pane_id,
            (
                pane.pane_uuid.as_str(),
                expected_reg_hex,
                disposition.is_live(),
            ),
        );
        reconciled_panes.push(ReconciledPaneEntry {
            pane_id: pane.pane_id,
            pane_uuid: pane.pane_uuid.clone(),
            domain_name: pane.domain_name.clone(),
            window_id,
            tab_id,
            checkpoint_is_guardian,
            disposition,
            has_unresolved_inputs: panes_with_unresolved_inputs.contains(&pane.pane_id),
        });
    }

    // Any adoption candidate not present in the validated recovery topology is
    // refused as an unknown/stale registration rather than silently grafted in.
    let mut refused_orphan_candidates = Vec::new();
    let mut sorted_candidates: Vec<&GuardianAdoptionCandidate> = candidates.iter().collect();
    sorted_candidates.sort_by_key(|c| c.pane_id);
    for candidate in sorted_candidates {
        if !image_pane_ids.contains(&candidate.pane_id) {
            refused_orphan_candidates.push((
                candidate.pane_id,
                StaleRegistrationReason::UnknownAdoptionCandidate,
            ));
        }
    }

    // Reconcile per-client focus entries while fencing stale registrations.
    let mut seen_clients = BTreeSet::new();
    let mut reconciled_focus = Vec::with_capacity(client_focus.len());
    for entry in client_focus {
        if !seen_clients.insert(entry.client_id.as_str()) {
            return Err(MuxDeliveryError::DuplicateClientFocus(
                entry.client_id.clone(),
            ));
        }
        match entry.focused_pane_id {
            None => {
                let valid_window = entry
                    .focused_window_id
                    .filter(|window_id| valid_windows.contains(window_id));
                let valid_tab = entry.focused_tab_id.filter(|tab_id| {
                    valid_tabs
                        .get(tab_id)
                        .is_some_and(|w| valid_window.is_none_or(|expected| expected == *w))
                });
                reconciled_focus.push(ReconciledClientFocus::Preserved {
                    client_id: entry.client_id.clone(),
                    active_workspace: entry.active_workspace.clone(),
                    focused_window_id: valid_window,
                    focused_tab_id: valid_tab,
                    focused_pane_id: None,
                    focused_pane_uuid: None,
                    focused_pane_is_live: false,
                });
            }
            Some(pane_id) => {
                let Some((expected_uuid, expected_reg, is_live)) = pane_authority_map.get(&pane_id)
                else {
                    reconciled_focus.push(ReconciledClientFocus::FencedStaleFocus {
                        client_id: entry.client_id.clone(),
                        active_workspace: entry.active_workspace.clone(),
                        rejected_pane_id: Some(pane_id),
                        reason: StaleRegistrationReason::PaneAbsentFromRestoredTopology,
                    });
                    continue;
                };
                if let Some(uuid) = &entry.focused_pane_uuid
                    && uuid != expected_uuid
                {
                    reconciled_focus.push(ReconciledClientFocus::FencedStaleFocus {
                        client_id: entry.client_id.clone(),
                        active_workspace: entry.active_workspace.clone(),
                        rejected_pane_id: Some(pane_id),
                        reason: StaleRegistrationReason::PaneUuidMismatch,
                    });
                    continue;
                }
                if let Some(reg) = &entry.focused_pane_registration
                    && !reg.eq_ignore_ascii_case(expected_reg)
                {
                    reconciled_focus.push(ReconciledClientFocus::FencedStaleFocus {
                        client_id: entry.client_id.clone(),
                        active_workspace: entry.active_workspace.clone(),
                        rejected_pane_id: Some(pane_id),
                        reason: StaleRegistrationReason::RegistrationWireIdentityMismatch,
                    });
                    continue;
                }
                let (restored_window_id, restored_tab_id) =
                    pane_location.get(&pane_id).copied().unwrap_or((0, 0));
                reconciled_focus.push(ReconciledClientFocus::Preserved {
                    client_id: entry.client_id.clone(),
                    active_workspace: entry.active_workspace.clone(),
                    focused_window_id: Some(restored_window_id),
                    focused_tab_id: Some(restored_tab_id),
                    focused_pane_id: Some(pane_id),
                    focused_pane_uuid: Some((*expected_uuid).to_owned()),
                    focused_pane_is_live: *is_live,
                });
            }
        }
    }

    // Reconcile unresolved input entries without ever permitting blind replay.
    let mut reconciled_inputs = Vec::with_capacity(validated_inputs.len());
    for entry in validated_inputs {
        if entry.stage == DeliveryAckStage::Durable
            && let Some(applied_bytes) = entry.applied_prefix_bytes
        {
            reconciled_inputs.push(ReconciledInputObligation::SettledDurablePrefix {
                client_id: entry.client_id.clone(),
                pane_id: entry.pane_id,
                pane_uuid: entry.pane_uuid.clone(),
                pane_registration: entry.pane_registration.clone(),
                input_serial: entry.input_serial,
                requested_bytes: entry.requested_bytes,
                applied_bytes,
                replay_permitted: false,
            });
        } else {
            let mut preserved = entry.clone();
            preserved.replay_permitted = false;
            if preserved.stage != DeliveryAckStage::KnownNotApplied {
                preserved.stage = DeliveryAckStage::Unresolved;
            }
            let pane_input_fenced = preserved.stage == DeliveryAckStage::Unresolved;
            reconciled_inputs.push(ReconciledInputObligation::PreservedUnresolved {
                obligation: preserved,
                pane_input_fenced,
            });
        }
    }

    // Retire unacknowledged render obligations from the superseded incarnation
    // so reconnecting clients receive an authoritative snapshot resync.
    let mut reconciled_renders = Vec::with_capacity(outstanding_renders.len());
    for render in outstanding_renders {
        let dropped_unacked_update = !render.stage.proves_applied();
        reconciled_renders.push(ReconciledRenderObligation {
            pane_id: render.pane_id,
            prior_session_incarnation: render.session_incarnation.clone(),
            prior_topology_revision: render.topology_revision,
            prior_stage: render.stage,
            prior_state_sequence: render.resulting_state_sequence,
            requires_authoritative_snapshot: dropped_unacked_update || render.redirtied_in_flight,
            dropped_unacked_update,
        });
    }

    Ok(MixedRecoveryReconciliation {
        source_incarnation_id: image.header.mux_incarnation_id.clone(),
        target_incarnation_id: target_incarnation_id.to_owned(),
        recovery_generation: image.header.generation,
        guardian_available,
        preserved_windows,
        panes: reconciled_panes,
        refused_orphan_candidates,
        client_focus: reconciled_focus,
        input_obligations: reconciled_inputs,
        render_obligations: reconciled_renders,
    })
}

fn evaluate_guardian_candidate(
    expected_pane_uuid: &str,
    expected_registration_hex: &str,
    expected_source_incarnation: &str,
    expected_guardian_generation: u64,
    expected_guardian_incarnation: &str,
    candidate: &GuardianAdoptionCandidate,
) -> RestoredPaneDisposition {
    if candidate.pane_uuid != expected_pane_uuid {
        return RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::PaneUuidMismatch,
        };
    }
    if let Some(reg) = &candidate.observed_registration
        && !reg.eq_ignore_ascii_case(expected_registration_hex)
    {
        return RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::RegistrationWireIdentityMismatch,
        };
    }
    if let Some(incarnation) = &candidate.observed_mux_incarnation
        && incarnation != expected_source_incarnation
    {
        return RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::MuxIncarnationMismatch,
        };
    }
    if let Some(guardian_incarnation) = &candidate.observed_guardian_incarnation
        && guardian_incarnation != expected_guardian_incarnation
    {
        return RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::GuardianIncarnationMismatch,
        };
    }
    if let Some(observed_gen) = candidate.observed_guardian_generation
        && observed_gen != expected_guardian_generation
    {
        return RestoredPaneDisposition::RefusedStaleRegistration {
            reason: StaleRegistrationReason::GuardianGenerationMismatch,
        };
    }

    match candidate.status {
        GuardianCandidateStatus::LiveClaimedBySuccessor => RestoredPaneDisposition::LiveAdopted {
            guardian_generation: expected_guardian_generation,
            output_watermark_bytes: candidate.output_watermark_bytes,
        },
        GuardianCandidateStatus::LiveHeldUnsettled => {
            RestoredPaneDisposition::HeldUnsettledObligations
        }
        GuardianCandidateStatus::Ended | GuardianCandidateStatus::Quarantined => {
            RestoredPaneDisposition::EndedOrQuarantined
        }
        GuardianCandidateStatus::NotFound | GuardianCandidateStatus::GuardianUnavailable => {
            RestoredPaneDisposition::UnadoptedGuardianUnavailable
        }
    }
}

// =============================================================================
// Portable Differential Trace Fixtures (for #163 / UCR-41 consumption)
// =============================================================================

/// Typed event category inside a portable [`MuxDeliveryTraceFixture`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuxDeliveryTraceEventKind {
    InputEnqueued,
    InputBoundaryInterrupted { boundary: String },
    InputPtyWriteObserved,
    InputJournalSynced,
    InputReplySent,
    InputRetryReconciled,
    RenderMarkedDirty,
    RenderWakeDropped,
    RenderUpdateQueued,
    RenderRedirtiedInFlight,
    RenderApplicationApplied,
    RenderApplicationNacked { reason: String },
    SlowClientDisconnected,
    ClientReconnectedSnapshot,
    RecoveryReconciled,
    StaleRegistrationRefused { reason: StaleRegistrationReason },
}

/// One ordered event emitted by the real server/client/guardian recovery stack
/// for portable differential replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxDeliveryTraceEvent {
    pub trace_seq: u64,
    pub authority: DeliveryAuthorityEnvelope,
    pub kind: MuxDeliveryTraceEventKind,
    /// Machine-readable disposition reported by server/client/recovery.
    pub reported_disposition: String,
    /// Independent OS PTY observation in hex when an input write boundary is tested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_pty_bytes_hex: Option<String>,
    /// Independent durable journal/root state label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_history_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_limit: Option<usize>,
    #[serde(default)]
    pub wake_dropped: bool,
    #[serde(default)]
    pub replay_permitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub false_live_refused: Option<bool>,
}

/// Summary invariants asserted on a portable delivery trace fixture.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxDeliveryTraceInvariants {
    pub no_duplicate_input_bytes: bool,
    pub no_blind_replay_of_unresolved: bool,
    pub bounded_queue_respected: bool,
    pub eventual_render_converged: bool,
    pub no_false_live_state: bool,
    pub peak_queue_depth: usize,
    pub max_queue_limit: usize,
    pub preserved_unresolved_count: usize,
    pub live_adopted_panes: usize,
    pub inert_or_refused_panes: usize,
}

/// Self-contained, deterministic, runtime-free differential trace fixture
/// generated from real server/client/PTY/recovery executions and consumable by
/// portable multiplexer replay harnesses (`#163`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxDeliveryTraceFixture {
    pub schema_version: String,
    pub fixture_id: String,
    pub description: String,
    pub initial_session_incarnation: String,
    pub initial_topology_revision: u64,
    pub events: Vec<MuxDeliveryTraceEvent>,
    pub invariants: MuxDeliveryTraceInvariants,
}

impl MuxDeliveryTraceFixture {
    /// Validate every structural, monotonicity, boundedness, stage-honesty,
    /// non-duplication, and recovery-honesty invariant in this trace.
    pub fn validate(&self) -> Result<(), MuxDeliveryError> {
        if self.schema_version != MUX_DELIVERY_TRACE_SCHEMA_VERSION {
            return Err(MuxDeliveryError::UnsupportedTraceSchema(
                self.schema_version.clone(),
            ));
        }
        validate_hex_bytes(
            "initial_session_incarnation",
            &self.initial_session_incarnation,
            16,
        )?;
        if self.events.len() > MAX_DELIVERY_TRACE_EVENTS {
            return Err(MuxDeliveryError::TraceEventLimitExceeded {
                count: self.events.len(),
                limit: MAX_DELIVERY_TRACE_EVENTS,
            });
        }

        let mut prev_seq: Option<u64> = None;
        let mut applied_input_by_key: BTreeMap<(usize, u64), u32> = BTreeMap::new();
        for event in &self.events {
            if let Some(previous) = prev_seq
                && event.trace_seq <= previous
            {
                return Err(MuxDeliveryError::NonMonotonicTraceSequence {
                    previous,
                    observed: event.trace_seq,
                });
            }
            prev_seq = Some(event.trace_seq);
            event.authority.validate()?;

            if let (Some(depth), Some(limit)) = (event.queue_depth, event.queue_limit)
                && depth > limit
            {
                return Err(MuxDeliveryError::QueueBoundExceeded {
                    trace_seq: event.trace_seq,
                    depth,
                    limit,
                });
            }

            // Enqueue events MUST NEVER claim Applied or Durable.
            if matches!(
                event.kind,
                MuxDeliveryTraceEventKind::RenderUpdateQueued
                    | MuxDeliveryTraceEventKind::InputEnqueued
            ) && event.authority.stage.proves_applied()
            {
                return Err(MuxDeliveryError::StageCollapseViolation {
                    trace_seq: event.trace_seq,
                    detail: format!(
                        "enqueue event {:?} falsely reported stage '{}'",
                        event.kind, event.authority.stage
                    ),
                });
            }

            // Unresolved entries MUST NEVER permit blind replay.
            if event.authority.stage == DeliveryAckStage::Unresolved && event.replay_permitted {
                return Err(MuxDeliveryError::RecoveryHonestyViolation {
                    trace_seq: event.trace_seq,
                    detail: "unresolved event set replay_permitted=true".into(),
                });
            }

            // Stale registration refusals MUST NOT claim live/applied success.
            if matches!(
                event.kind,
                MuxDeliveryTraceEventKind::StaleRegistrationRefused { .. }
            ) && event.authority.stage.proves_applied()
            {
                return Err(MuxDeliveryError::RecoveryHonestyViolation {
                    trace_seq: event.trace_seq,
                    detail: "stale registration refusal claimed applied/durable stage".into(),
                });
            }

            // For identical (pane_id, input_serial), applied prefix byte count
            // must never exceed the original requested byte count or duplicate
            // across retries.
            if let Some(serial) = event.authority.ordered_offsets.input_serial
                && let Some(applied) = event.authority.ordered_offsets.input_bytes_applied
            {
                let key = (event.authority.pane_id, serial);
                if let Some(prior) = applied_input_by_key.insert(key, applied)
                    && applied > prior
                    && matches!(event.kind, MuxDeliveryTraceEventKind::InputRetryReconciled)
                {
                    return Err(MuxDeliveryError::DuplicateInputViolation {
                        trace_seq: event.trace_seq,
                        detail: format!(
                            "retry for pane {} serial {} increased applied bytes from {} to {}",
                            event.authority.pane_id, serial, prior, applied
                        ),
                    });
                }
            }
        }
        Ok(())
    }

    /// Serialize this trace fixture to canonical pretty JSON for `#163`.
    pub fn to_canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserialize and validate a portable trace fixture from JSON.
    pub fn from_json_validated(json: &str) -> Result<Self, anyhow::Error> {
        let fixture: Self = serde_json::from_str(json)?;
        fixture.validate()?;
        Ok(fixture)
    }
}

/// Bounded in-memory recorder that captures real server/client/recovery
/// transitions and finalizes a validated [`MuxDeliveryTraceFixture`].
#[derive(Clone, Debug)]
pub struct MuxDeliveryTraceRecorder {
    fixture_id: String,
    description: String,
    initial_session_incarnation: String,
    initial_topology_revision: u64,
    next_seq: u64,
    peak_queue_depth: usize,
    max_queue_limit: usize,
    events: Vec<MuxDeliveryTraceEvent>,
}

impl MuxDeliveryTraceRecorder {
    #[must_use]
    pub fn new(
        fixture_id: impl Into<String>,
        description: impl Into<String>,
        initial_session_incarnation: [u8; 16],
        initial_topology_revision: u64,
    ) -> Self {
        Self {
            fixture_id: fixture_id.into(),
            description: description.into(),
            initial_session_incarnation: hex::encode(initial_session_incarnation),
            initial_topology_revision,
            next_seq: 1,
            peak_queue_depth: 0,
            max_queue_limit: 0,
            events: Vec::new(),
        }
    }

    /// Record one bounded trace event; fails closed if the trace limit is reached.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &mut self,
        authority: DeliveryAuthorityEnvelope,
        kind: MuxDeliveryTraceEventKind,
        reported_disposition: impl Into<String>,
        independent_pty_bytes: Option<&[u8]>,
        durable_history_state: Option<String>,
        queue_depth: Option<usize>,
        queue_limit: Option<usize>,
        wake_dropped: bool,
        replay_permitted: bool,
        false_live_refused: Option<bool>,
    ) -> Result<u64, MuxDeliveryError> {
        if self.events.len() >= MAX_DELIVERY_TRACE_EVENTS {
            return Err(MuxDeliveryError::TraceEventLimitExceeded {
                count: self.events.len() + 1,
                limit: MAX_DELIVERY_TRACE_EVENTS,
            });
        }
        let trace_seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if let Some(depth) = queue_depth {
            self.peak_queue_depth = self.peak_queue_depth.max(depth);
        }
        if let Some(limit) = queue_limit {
            self.max_queue_limit = self.max_queue_limit.max(limit);
        }
        self.events.push(MuxDeliveryTraceEvent {
            trace_seq,
            authority,
            kind,
            reported_disposition: reported_disposition.into(),
            independent_pty_bytes_hex: independent_pty_bytes.map(hex::encode),
            durable_history_state,
            queue_depth,
            queue_limit,
            wake_dropped,
            replay_permitted,
            false_live_refused,
        });
        Ok(trace_seq)
    }

    #[must_use]
    pub fn events(&self) -> &[MuxDeliveryTraceEvent] {
        &self.events
    }

    /// Finalize and validate the recorded trace fixture.
    pub fn finish(
        self,
        mut invariants: MuxDeliveryTraceInvariants,
    ) -> Result<MuxDeliveryTraceFixture, MuxDeliveryError> {
        invariants.peak_queue_depth = invariants.peak_queue_depth.max(self.peak_queue_depth);
        invariants.max_queue_limit = invariants.max_queue_limit.max(self.max_queue_limit);
        let fixture = MuxDeliveryTraceFixture {
            schema_version: MUX_DELIVERY_TRACE_SCHEMA_VERSION.to_owned(),
            fixture_id: self.fixture_id,
            description: self.description,
            initial_session_incarnation: self.initial_session_incarnation,
            initial_topology_revision: self.initial_topology_revision,
            events: self.events,
            invariants,
        };
        fixture.validate()?;
        Ok(fixture)
    }
}

fn validate_hex_bytes(
    field: &'static str,
    value: &str,
    expected_bytes: usize,
) -> Result<(), MuxDeliveryError> {
    if value.len() != expected_bytes * 2 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MuxDeliveryError::InvalidHexAuthority {
            field,
            expected_bytes,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux_recovery_image::{
        MUX_RECOVERY_IMAGE_MAGIC, MUX_RECOVERY_IMAGE_SCHEMA_VERSION, PaneCheckpointBinding,
        ParserCaptureIdentity, RecoveryDomain, RecoveryDomainPolicy, RecoveryDomainState,
        RecoveryGuardianPublication, RecoveryImageHeader, RecoveryLocalDomainPolicy,
        RecoveryObjectRef, RecoveryPane, RecoverySpawnCustody, RecoverySplitNode, RecoveryTab,
        RecoveryTabRuntime, RecoveryTopology, RecoveryWindow, RecoveryWorkspace,
        RecoveryWorkspaceState, SplitDirection, SplitDirectionAndSize, TerminalSize,
    };

    fn sample_mixed_image() -> MuxRecoveryImage {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 384,
            dpi: 96,
        };
        let split_size = TerminalSize {
            rows: 24,
            cols: 39,
            pixel_width: 312,
            pixel_height: 384,
            dpi: 96,
        };
        let guardian_id = uuid::Uuid::from_bytes([0xaa; 16]);
        let source_mux_uuid = uuid::Uuid::from_bytes([0x11; 16]);
        let source_incarnation = source_mux_uuid.to_string();
        let pane1_uuid = uuid::Uuid::from_bytes([0x01; 16]).to_string();
        let pane2_uuid = uuid::Uuid::from_bytes([0x02; 16]).to_string();
        let pane3_uuid = uuid::Uuid::from_bytes([0x03; 16]).to_string();

        let local_policy = RecoveryLocalDomainPolicy {
            default_prog: None,
            default_cwd: None,
            environment: BTreeMap::new(),
            term: "xterm-256color".into(),
        };
        let mut image = MuxRecoveryImage {
            header: RecoveryImageHeader {
                magic: MUX_RECOVERY_IMAGE_MAGIC,
                schema_version: MUX_RECOVERY_IMAGE_SCHEMA_VERSION,
                generation: 4,
                predecessor_digest: None,
                created_at_epoch_ms: 1_770_000_000_000,
                mux_incarnation_id: source_incarnation.clone(),
                ft_version: "0.2.0-test".into(),
                session_id: "mixed-recovery-session".into(),
            },
            topology: RecoveryTopology {
                domains: vec![
                    RecoveryDomain {
                        incarnation_domain_id: 1,
                        domain_name: "local".into(),
                        is_attached: true,
                        recovery_policy: Some(RecoveryDomainPolicy::Local(local_policy.clone())),
                    },
                    RecoveryDomain {
                        incarnation_domain_id: 2,
                        domain_name: "guardian".into(),
                        is_attached: true,
                        recovery_policy: Some(RecoveryDomainPolicy::GuardianLocal {
                            commands: local_policy,
                            socket_path: "/tmp/guardian.sock".into(),
                            token_path: "/tmp/guardian.token".into(),
                        }),
                    },
                ],
                windows: vec![RecoveryWindow {
                    window_id: 10,
                    stable_window_id: uuid::Uuid::from_bytes([0x21; 16]).to_string(),
                    workspace: "default".into(),
                    title: "main-win".into(),
                    order_revision: 7,
                    gui_position: None,
                    tabs: vec![
                        RecoveryTab {
                            tab_id: 100,
                            stable_tab_id: uuid::Uuid::from_bytes([0x31; 16]).to_string(),
                            title: "tab-mixed".into(),
                            working_dir: None,
                            size,
                            size_before_zoom: size,
                            zoomed_pane_id: None,
                            root_split: Some(RecoverySplitNode::Split {
                                split: SplitDirectionAndSize {
                                    direction: SplitDirection::Horizontal,
                                    first: split_size,
                                    second: split_size,
                                },
                                left: Box::new(RecoverySplitNode::Leaf {
                                    pane_id: 1,
                                    pane_uuid: pane1_uuid.clone(),
                                }),
                                right: Box::new(RecoverySplitNode::Leaf {
                                    pane_id: 2,
                                    pane_uuid: pane2_uuid.clone(),
                                }),
                            }),
                            floating_panes: Vec::new(),
                            floating_focus: None,
                            active_pane_id: 1,
                            pane_stacks: Vec::new(),
                            underlying_tiled_active_pane_id: Some(1),
                            runtime_state: Some(RecoveryTabRuntime::default()),
                        },
                        RecoveryTab {
                            tab_id: 101,
                            stable_tab_id: uuid::Uuid::from_bytes([0x32; 16]).to_string(),
                            title: "tab-stale".into(),
                            working_dir: None,
                            size,
                            size_before_zoom: size,
                            zoomed_pane_id: None,
                            root_split: Some(RecoverySplitNode::Leaf {
                                pane_id: 3,
                                pane_uuid: pane3_uuid.clone(),
                            }),
                            floating_panes: Vec::new(),
                            floating_focus: None,
                            active_pane_id: 3,
                            pane_stacks: Vec::new(),
                            underlying_tiled_active_pane_id: Some(3),
                            runtime_state: Some(RecoveryTabRuntime::default()),
                        },
                    ],
                    active_tab_index: 0,
                    last_active_tab_id: Some(101),
                    tab_stacks: Vec::new(),
                }],
                focused_window_id: Some(10),
                client_workspace: None,
                workspace_state: Some(RecoveryWorkspaceState {
                    default_workspace: "default".into(),
                    workspaces: vec![RecoveryWorkspace {
                        name: "default".into(),
                        window_ids: vec![10],
                        active_window_id: Some(10),
                    }],
                }),
                domain_state: Some(RecoveryDomainState {
                    default_domain_id: Some(2),
                }),
            },
            panes: vec![
                RecoveryPane {
                    pane_id: 1,
                    pane_uuid: pane1_uuid.clone(),
                    spawn_custody: RecoverySpawnCustody::Absent,
                    domain_name: "local".into(),
                    title: "model-only-pane".into(),
                    cwd: None,
                    size: split_size,
                    cursor_position: (0, 0),
                    alt_screen_active: false,
                    checkpoint: PaneCheckpointBinding {
                        topology_incarnation_id: source_incarnation.clone(),
                        pane_uuid: pane1_uuid,
                        registration_wire_identity: [0x11; 16],
                        parser_capture: ParserCaptureIdentity {
                            watermark_bytes: 128,
                            segment_id: None,
                            parser_seqno: Some(11),
                        },
                        checkpoint_ref: RecoveryObjectRef {
                            object_id: "obj-pane-1".into(),
                            byte_length: 256,
                            payload_digest: [0x41; 32],
                            schema_version: 3,
                        },
                        authority: CheckpointAuthority::ModelOnly {
                            captured_at_epoch_ms: 1_770_000_000_000,
                            parser_seqno: Some(11),
                        },
                    },
                },
                RecoveryPane {
                    pane_id: 2,
                    pane_uuid: pane2_uuid.clone(),
                    spawn_custody: RecoverySpawnCustody::Absent,
                    domain_name: "guardian".into(),
                    title: "live-guardian-pane".into(),
                    cwd: None,
                    size: split_size,
                    cursor_position: (4, 1),
                    alt_screen_active: false,
                    checkpoint: PaneCheckpointBinding {
                        topology_incarnation_id: source_incarnation.clone(),
                        pane_uuid: pane2_uuid,
                        registration_wire_identity: [0x22; 16],
                        parser_capture: ParserCaptureIdentity {
                            watermark_bytes: 512,
                            segment_id: Some(1),
                            parser_seqno: Some(22),
                        },
                        checkpoint_ref: RecoveryObjectRef {
                            object_id: "obj-pane-2".into(),
                            byte_length: 512,
                            payload_digest: [0x42; 32],
                            schema_version: 3,
                        },
                        authority: CheckpointAuthority::Guardian {
                            guardian_generation: 3,
                            publication: RecoveryGuardianPublication {
                                guardian_incarnation: guardian_id,
                                mux_incarnation: source_mux_uuid,
                                effect_id: uuid::Uuid::from_bytes([0xe2; 16]),
                                checkpoint_identity: [0xc2; 32],
                                output_boundary_identity: [0xb2; 32],
                            },
                            catalog_generation: 9,
                        },
                    },
                },
                RecoveryPane {
                    pane_id: 3,
                    pane_uuid: pane3_uuid.clone(),
                    spawn_custody: RecoverySpawnCustody::Absent,
                    domain_name: "guardian".into(),
                    title: "stale-guardian-pane".into(),
                    cwd: None,
                    size,
                    cursor_position: (0, 2),
                    alt_screen_active: false,
                    checkpoint: PaneCheckpointBinding {
                        topology_incarnation_id: source_incarnation,
                        pane_uuid: pane3_uuid,
                        registration_wire_identity: [0x33; 16],
                        parser_capture: ParserCaptureIdentity {
                            watermark_bytes: 256,
                            segment_id: Some(1),
                            parser_seqno: Some(33),
                        },
                        checkpoint_ref: RecoveryObjectRef {
                            object_id: "obj-pane-3".into(),
                            byte_length: 300,
                            payload_digest: [0x43; 32],
                            schema_version: 3,
                        },
                        authority: CheckpointAuthority::Guardian {
                            guardian_generation: 5,
                            publication: RecoveryGuardianPublication {
                                guardian_incarnation: guardian_id,
                                mux_incarnation: source_mux_uuid,
                                effect_id: uuid::Uuid::from_bytes([0xe3; 16]),
                                checkpoint_identity: [0xc3; 32],
                                output_boundary_identity: [0xb3; 32],
                            },
                            catalog_generation: 10,
                        },
                    },
                },
            ],
            image_digest: [0; 32],
        };
        image.image_digest = image.compute_digest().unwrap();
        image.validate().unwrap();
        image
    }

    #[test]
    fn mixed_recovery_reconciles_model_only_partial_adoption_stale_focus_and_unresolved_inputs() {
        let image = sample_mixed_image();
        let target_incarnation = uuid::Uuid::from_bytes([0x99; 16]).to_string();
        let guardian_id = uuid::Uuid::from_bytes([0xaa; 16]).to_string();

        let candidates = vec![
            // Forged attempt to promote ModelOnly pane 1 to live must be refused!
            GuardianAdoptionCandidate {
                pane_id: 1,
                pane_uuid: image.panes[0].pane_uuid.clone(),
                observed_registration: Some(hex::encode([0x11; 16])),
                observed_mux_incarnation: Some(image.header.mux_incarnation_id.clone()),
                observed_guardian_incarnation: Some(guardian_id.clone()),
                observed_guardian_generation: Some(1),
                output_watermark_bytes: 128,
                status: GuardianCandidateStatus::LiveClaimedBySuccessor,
            },
            // Legitimate live guardian adoption of pane 2.
            GuardianAdoptionCandidate {
                pane_id: 2,
                pane_uuid: image.panes[1].pane_uuid.clone(),
                observed_registration: Some(hex::encode([0x22; 16])),
                observed_mux_incarnation: Some(image.header.mux_incarnation_id.clone()),
                observed_guardian_incarnation: Some(guardian_id.clone()),
                observed_guardian_generation: Some(3),
                output_watermark_bytes: 640,
                status: GuardianCandidateStatus::LiveClaimedBySuccessor,
            },
            // Stale registration for pane 3 must be refused.
            GuardianAdoptionCandidate {
                pane_id: 3,
                pane_uuid: image.panes[2].pane_uuid.clone(),
                observed_registration: Some(hex::encode([0xde; 16])),
                observed_mux_incarnation: Some(image.header.mux_incarnation_id.clone()),
                observed_guardian_incarnation: Some(guardian_id),
                observed_guardian_generation: Some(5),
                output_watermark_bytes: 256,
                status: GuardianCandidateStatus::LiveClaimedBySuccessor,
            },
            // Orphan unknown candidate not in topology.
            GuardianAdoptionCandidate {
                pane_id: 999,
                pane_uuid: uuid::Uuid::from_bytes([0x9f; 16]).to_string(),
                observed_registration: Some(hex::encode([0x9f; 16])),
                observed_mux_incarnation: None,
                observed_guardian_incarnation: None,
                observed_guardian_generation: Some(1),
                output_watermark_bytes: 0,
                status: GuardianCandidateStatus::LiveClaimedBySuccessor,
            },
        ];

        let client_focus = vec![
            RecoveryClientFocusEntry {
                client_id: "client-a".into(),
                active_workspace: "default".into(),
                focused_window_id: Some(10),
                focused_tab_id: Some(100),
                focused_pane_id: Some(2),
                focused_pane_uuid: Some(image.panes[1].pane_uuid.clone()),
                focused_pane_registration: Some(hex::encode([0x22; 16])),
            },
            RecoveryClientFocusEntry {
                client_id: "client-b-model-only".into(),
                active_workspace: "default".into(),
                focused_window_id: Some(10),
                focused_tab_id: Some(100),
                focused_pane_id: Some(1),
                focused_pane_uuid: Some(image.panes[0].pane_uuid.clone()),
                focused_pane_registration: Some(hex::encode([0x11; 16])),
            },
            RecoveryClientFocusEntry {
                client_id: "client-c-stale".into(),
                active_workspace: "default".into(),
                focused_window_id: Some(10),
                focused_tab_id: Some(101),
                focused_pane_id: Some(3),
                focused_pane_uuid: Some(image.panes[2].pane_uuid.clone()),
                focused_pane_registration: Some(hex::encode([0xff; 16])),
            },
        ];

        let unresolved_inputs = vec![
            UnresolvedInputObligation {
                client_id: "client-a".into(),
                pane_id: 2,
                pane_uuid: image.panes[1].pane_uuid.clone(),
                pane_registration: hex::encode([0x22; 16]),
                input_serial: 42,
                requested_bytes: 10,
                applied_prefix_bytes: Some(4),
                payload_sha256_hex: Some(hex::encode([0xab; 32])),
                stage: DeliveryAckStage::Unresolved,
                reason: UnresolvedInputReason::PartialWriteRemainderUnconfirmed,
                replay_permitted: false,
            },
            UnresolvedInputObligation {
                client_id: "client-a".into(),
                pane_id: 2,
                pane_uuid: image.panes[1].pane_uuid.clone(),
                pane_registration: hex::encode([0x22; 16]),
                input_serial: 41,
                requested_bytes: 8,
                applied_prefix_bytes: Some(5),
                payload_sha256_hex: Some(hex::encode([0xcd; 32])),
                stage: DeliveryAckStage::Durable,
                reason: UnresolvedInputReason::ReplyLostAfterWrite,
                replay_permitted: false,
            },
        ];

        let outstanding_renders = vec![OutstandingRenderObligation {
            session_incarnation: hex::encode([0x11; 16]),
            topology_stream_id: hex::encode([0x77; 16]),
            topology_revision: 12,
            pane_id: 2,
            pane_uuid: Some(image.panes[1].pane_uuid.clone()),
            render_generation: 1,
            attempt: 1,
            base_state_sequence: Some(20),
            resulting_state_sequence: 22,
            stage: DeliveryAckStage::Queued,
            redirtied_in_flight: true,
            pending_alerts: 1,
        }];

        let report = reconcile_mixed_recovery(
            &image,
            &target_incarnation,
            true,
            &candidates,
            &client_focus,
            &unresolved_inputs,
            &outstanding_renders,
        )
        .expect("mixed recovery reconciliation should succeed");

        assert_eq!(report.live_adopted_count(), 1);
        assert_eq!(report.non_live_count(), 2);
        assert_eq!(
            report.panes[0].disposition,
            RestoredPaneDisposition::RefusedStaleRegistration {
                reason: StaleRegistrationReason::ModelOnlyPaneCannotAdoptLive
            }
        );
        assert_eq!(
            report.panes[1].disposition,
            RestoredPaneDisposition::LiveAdopted {
                guardian_generation: 3,
                output_watermark_bytes: 640
            }
        );
        assert_eq!(
            report.panes[2].disposition,
            RestoredPaneDisposition::RefusedStaleRegistration {
                reason: StaleRegistrationReason::RegistrationWireIdentityMismatch
            }
        );
        assert_eq!(
            report.refused_orphan_candidates,
            vec![(999, StaleRegistrationReason::UnknownAdoptionCandidate)]
        );
        // Window layout preserved exactly.
        assert_eq!(report.preserved_windows.len(), 1);
        assert_eq!(report.preserved_windows[0].ordered_tab_ids, vec![100, 101]);
        assert_eq!(report.preserved_windows[0].pane_ids_in_order, vec![1, 2, 3]);
        // Per-client focus preserved for valid clients, fenced for stale registration.
        assert!(matches!(
            &report.client_focus[0],
            ReconciledClientFocus::Preserved {
                client_id,
                focused_pane_id: Some(2),
                focused_pane_is_live: true,
                ..
            } if client_id == "client-a"
        ));
        assert!(matches!(
            &report.client_focus[1],
            ReconciledClientFocus::Preserved {
                client_id,
                focused_pane_id: Some(1),
                focused_pane_is_live: false,
                ..
            } if client_id == "client-b-model-only"
        ));
        assert!(matches!(
            &report.client_focus[2],
            ReconciledClientFocus::FencedStaleFocus {
                client_id,
                rejected_pane_id: Some(3),
                reason: StaleRegistrationReason::RegistrationWireIdentityMismatch,
                ..
            } if client_id == "client-c-stale"
        ));
        // Unresolved input preserved with replay_permitted=false; durable prefix settled.
        assert_eq!(report.preserved_unresolved_input_count(), 1);
        assert!(matches!(
            &report.input_obligations[0],
            ReconciledInputObligation::PreservedUnresolved {
                obligation,
                pane_input_fenced: true,
            } if !obligation.replay_permitted && obligation.input_serial == 42
        ));
        assert!(matches!(
            &report.input_obligations[1],
            ReconciledInputObligation::SettledDurablePrefix {
                input_serial: 41,
                applied_bytes: 5,
                replay_permitted: false,
                ..
            }
        ));
        // Prior-incarnation unacked render update retired to snapshot resync.
        assert_eq!(report.render_obligations.len(), 1);
        assert!(report.render_obligations[0].requires_authoritative_snapshot);
        assert!(report.render_obligations[0].dropped_unacked_update);
    }

    #[test]
    fn trace_fixture_rejects_stage_collapse_and_validates_honest_trace() {
        let mut recorder = MuxDeliveryTraceRecorder::new(
            "honest-trace",
            "Queued vs Applied vs Durable progression",
            [0x12; 16],
            1,
        );
        let base_env = |stage, applied| DeliveryAuthorityEnvelope {
            session_incarnation: hex::encode([0x12; 16]),
            topology_stream_id: Some(hex::encode([0x34; 16])),
            topology_revision: 2,
            pane_id: 7,
            pane_uuid: None,
            pane_registration: Some(hex::encode([0x56; 16])),
            ordered_offsets: DeliveryOrderedOffsets {
                input_serial: Some(1),
                input_bytes_requested: Some(6),
                input_bytes_applied: applied,
                ..Default::default()
            },
            stage,
        };
        recorder
            .record(
                base_env(DeliveryAckStage::Queued, None),
                MuxDeliveryTraceEventKind::InputEnqueued,
                "enqueued",
                Some(b""),
                Some("intent".into()),
                Some(1),
                Some(8),
                false,
                false,
                None,
            )
            .unwrap();
        recorder
            .record(
                base_env(DeliveryAckStage::Durable, Some(3)),
                MuxDeliveryTraceEventKind::InputJournalSynced,
                "durable_prefix(3)",
                Some(b"abc"),
                Some("durable_prefix(3)".into()),
                Some(0),
                Some(8),
                false,
                false,
                None,
            )
            .unwrap();
        let fixture = recorder
            .finish(MuxDeliveryTraceInvariants {
                no_duplicate_input_bytes: true,
                no_blind_replay_of_unresolved: true,
                bounded_queue_respected: true,
                eventual_render_converged: true,
                no_false_live_state: true,
                ..Default::default()
            })
            .unwrap();
        let json = fixture.to_canonical_json().unwrap();
        let parsed = MuxDeliveryTraceFixture::from_json_validated(&json).unwrap();
        assert_eq!(parsed, fixture);

        // Collapse stage: enqueue event claiming Applied must fail validation!
        let mut bad = fixture;
        bad.events[0].authority.stage = DeliveryAckStage::Applied;
        assert!(matches!(
            bad.validate(),
            Err(MuxDeliveryError::StageCollapseViolation { trace_seq: 1, .. })
        ));
    }
}
