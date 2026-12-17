//! Injected bounded interfaces (ports) for the portable multiplexer core:
//! - [`ClockPort`] (injected monotonic time)
//! - [`PtyPort`] (injected bounded PTY spawn/write/resize/close/output)
//! - [`PersistencePort`] (injected bounded durable input intent/outcome & checkpoints)
//! - [`AuthorizationPort`] (injected explicit authorization policy)
//! - [`RendererPort`] (injected bounded client render queue & settlement feedback)
//!
//! Also provides deterministic in-memory reference implementations with explicit
//! fault-injection hooks for replay, differential fixtures, and downstream
//! consumer testing — with zero host runtime, ambient I/O, or VT parser coupling.

use crate::types::{
    ClientId, DeliveryStage, Dimensions, DurablePaneId, GuardianIncarnationId, InputSerial, PaneId,
    PaneRegistrationId, RedactedInputSummary, RenderGeneration, SessionIncarnationId,
    StreamSequence, TopologyRevision, WindowId,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

// ============================================================================
// 1. ClockPort
// ============================================================================

/// Injected monotonic clock source (milliseconds). The portable core never
/// reads `std::time::Instant::now()` or `std::time::SystemTime::now()`.
pub trait ClockPort {
    fn now_millis(&self) -> u64;
}

/// Deterministic manually stepped clock for replay and testing.
#[derive(Debug, Clone, Default)]
pub struct DeterministicClock {
    now_ms: u64,
}

impl DeterministicClock {
    #[must_use]
    pub const fn new(initial_ms: u64) -> Self {
        Self { now_ms: initial_ms }
    }

    pub fn advance(&mut self, delta_ms: u64) -> u64 {
        self.now_ms = self.now_ms.saturating_add(delta_ms);
        self.now_ms
    }

    pub fn set(&mut self, ts_ms: u64) {
        self.now_ms = ts_ms;
    }
}

impl ClockPort for DeterministicClock {
    fn now_millis(&self) -> u64 {
        self.now_ms
    }
}

// ============================================================================
// 2. PtyPort
// ============================================================================

/// Exact disposition of a single bounded PTY input write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PtyWriteOutcome {
    /// All requested bytes were written to the PTY.
    Full { written_bytes: usize },
    /// Only a strict non-empty prefix (`0 < written_bytes < requested`) was written.
    Partial { written_bytes: usize },
    /// Proven zero bytes crossed into the PTY before failure; safe to retry.
    KnownNotApplied,
    /// Bytes may have reached the PTY before an I/O or guardian crash cut; MUST
    /// be quarantined as `Unresolved` with `replay_permitted = false`.
    Indeterminate,
}

/// Bounded raw output chunk observed from a PTY (opaque bytes; NO VT parsing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyOutputChunk {
    pub start_offset: u64,
    pub bytes: Vec<u8>,
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PtyPortError {
    #[error("pty {0} not found")]
    NotFound(DurablePaneId),
    #[error("pty {0} already exists")]
    AlreadyExists(DurablePaneId),
    #[error("pty capacity exceeded (max {max_ptys})")]
    CapacityExceeded { max_ptys: usize },
    #[error("pty {0} is closed or dead")]
    Closed(DurablePaneId),
}

/// Bounded PTY interface injected by the host or FrankenOS terminal service.
pub trait PtyPort {
    fn spawn_pty(
        &mut self,
        pane: DurablePaneId,
        dimensions: Dimensions,
    ) -> Result<(), PtyPortError>;

    fn write_input(
        &mut self,
        pane: &DurablePaneId,
        data: &[u8],
    ) -> Result<PtyWriteOutcome, PtyPortError>;

    fn resize_pty(
        &mut self,
        pane: &DurablePaneId,
        dimensions: Dimensions,
    ) -> Result<(), PtyPortError>;

    fn close_pty(&mut self, pane: &DurablePaneId) -> Result<(), PtyPortError>;

    fn read_output(
        &mut self,
        pane: &DurablePaneId,
        max_bytes: usize,
    ) -> Result<PtyOutputChunk, PtyPortError>;
}

/// Programmable fault mode for the next `write_input` on a `DeterministicPtyPort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectedPtyWriteFault {
    /// Write only `prefix_bytes` into the observed PTY stream and report `Partial`.
    PartialWrite { prefix_bytes: usize },
    /// Fail before writing any bytes (`KnownNotApplied`).
    FailKnownNotApplied,
    /// Write bytes into the observed PTY stream (when `bytes_actually_entered_pty` is
    /// true) and then return `Indeterminate` (simulating a cut mid-delivery).
    Indeterminate { bytes_actually_entered_pty: bool },
}

#[derive(Debug, Clone)]
struct DeterministicPtyState {
    dimensions: Dimensions,
    closed: bool,
    observed_input_bytes: Vec<u8>,
    input_write_calls: usize,
    resize_history: Vec<Dimensions>,
    pending_output: VecDeque<u8>,
    output_offset: u64,
    next_write_fault: Option<InjectedPtyWriteFault>,
}

/// Deterministic in-memory bounded PTY port recording every exact byte written
/// and supporting programmable partial/indeterminate write faults.
#[derive(Debug, Clone)]
pub struct DeterministicPtyPort {
    max_ptys: usize,
    ptys: BTreeMap<DurablePaneId, DeterministicPtyState>,
}

impl Default for DeterministicPtyPort {
    fn default() -> Self {
        Self::new(256)
    }
}

impl DeterministicPtyPort {
    #[must_use]
    pub const fn new(max_ptys: usize) -> Self {
        Self {
            max_ptys,
            ptys: BTreeMap::new(),
        }
    }

    pub fn inject_next_write_fault(
        &mut self,
        pane: &DurablePaneId,
        fault: InjectedPtyWriteFault,
    ) -> Result<(), PtyPortError> {
        let state = self
            .ptys
            .get_mut(pane)
            .ok_or(PtyPortError::NotFound(*pane))?;
        state.next_write_fault = Some(fault);
        Ok(())
    }

    pub fn push_output(&mut self, pane: &DurablePaneId, bytes: &[u8]) -> Result<(), PtyPortError> {
        let state = self
            .ptys
            .get_mut(pane)
            .ok_or(PtyPortError::NotFound(*pane))?;
        if state.closed {
            return Err(PtyPortError::Closed(*pane));
        }
        state.pending_output.extend(bytes.iter().copied());
        Ok(())
    }

    #[must_use]
    pub fn observed_input_bytes(&self, pane: &DurablePaneId) -> Option<&[u8]> {
        self.ptys
            .get(pane)
            .map(|state| state.observed_input_bytes.as_slice())
    }

    #[must_use]
    pub fn input_write_calls(&self, pane: &DurablePaneId) -> usize {
        self.ptys
            .get(pane)
            .map_or(0, |state| state.input_write_calls)
    }

    #[must_use]
    pub fn dimensions(&self, pane: &DurablePaneId) -> Option<Dimensions> {
        self.ptys.get(pane).map(|state| state.dimensions)
    }

    #[must_use]
    pub fn is_closed(&self, pane: &DurablePaneId) -> bool {
        self.ptys.get(pane).is_none_or(|state| state.closed)
    }
}

impl PtyPort for DeterministicPtyPort {
    fn spawn_pty(
        &mut self,
        pane: DurablePaneId,
        dimensions: Dimensions,
    ) -> Result<(), PtyPortError> {
        if self.ptys.contains_key(&pane) {
            return Err(PtyPortError::AlreadyExists(pane));
        }
        let active_count = self.ptys.values().filter(|p| !p.closed).count();
        if active_count >= self.max_ptys {
            return Err(PtyPortError::CapacityExceeded {
                max_ptys: self.max_ptys,
            });
        }
        self.ptys.insert(
            pane,
            DeterministicPtyState {
                dimensions,
                closed: false,
                observed_input_bytes: Vec::new(),
                input_write_calls: 0,
                resize_history: vec![dimensions],
                pending_output: VecDeque::new(),
                output_offset: 0,
                next_write_fault: None,
            },
        );
        Ok(())
    }

    fn write_input(
        &mut self,
        pane: &DurablePaneId,
        data: &[u8],
    ) -> Result<PtyWriteOutcome, PtyPortError> {
        let state = self
            .ptys
            .get_mut(pane)
            .ok_or(PtyPortError::NotFound(*pane))?;
        if state.closed {
            return Err(PtyPortError::Closed(*pane));
        }
        state.input_write_calls = state.input_write_calls.saturating_add(1);
        if let Some(fault) = state.next_write_fault.take() {
            return Ok(match fault {
                InjectedPtyWriteFault::PartialWrite { prefix_bytes } => {
                    let count = prefix_bytes.min(data.len());
                    if count == 0 {
                        PtyWriteOutcome::KnownNotApplied
                    } else if count == data.len() {
                        state.observed_input_bytes.extend_from_slice(data);
                        PtyWriteOutcome::Full {
                            written_bytes: count,
                        }
                    } else {
                        state.observed_input_bytes.extend_from_slice(&data[..count]);
                        PtyWriteOutcome::Partial {
                            written_bytes: count,
                        }
                    }
                }
                InjectedPtyWriteFault::FailKnownNotApplied => PtyWriteOutcome::KnownNotApplied,
                InjectedPtyWriteFault::Indeterminate {
                    bytes_actually_entered_pty,
                } => {
                    if bytes_actually_entered_pty {
                        state.observed_input_bytes.extend_from_slice(data);
                    }
                    PtyWriteOutcome::Indeterminate
                }
            });
        }
        state.observed_input_bytes.extend_from_slice(data);
        Ok(PtyWriteOutcome::Full {
            written_bytes: data.len(),
        })
    }

    fn resize_pty(
        &mut self,
        pane: &DurablePaneId,
        dimensions: Dimensions,
    ) -> Result<(), PtyPortError> {
        let state = self
            .ptys
            .get_mut(pane)
            .ok_or(PtyPortError::NotFound(*pane))?;
        if state.closed {
            return Err(PtyPortError::Closed(*pane));
        }
        state.dimensions = dimensions;
        state.resize_history.push(dimensions);
        Ok(())
    }

    fn close_pty(&mut self, pane: &DurablePaneId) -> Result<(), PtyPortError> {
        let state = self
            .ptys
            .get_mut(pane)
            .ok_or(PtyPortError::NotFound(*pane))?;
        state.closed = true;
        Ok(())
    }

    fn read_output(
        &mut self,
        pane: &DurablePaneId,
        max_bytes: usize,
    ) -> Result<PtyOutputChunk, PtyPortError> {
        let state = self
            .ptys
            .get_mut(pane)
            .ok_or(PtyPortError::NotFound(*pane))?;
        let start_offset = state.output_offset;
        let to_read = state.pending_output.len().min(max_bytes);
        let mut bytes = Vec::with_capacity(to_read);
        for _ in 0..to_read {
            if let Some(byte) = state.pending_output.pop_front() {
                bytes.push(byte);
            }
        }
        state.output_offset = state
            .output_offset
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        Ok(PtyOutputChunk {
            start_offset,
            bytes,
            eof: state.closed && state.pending_output.is_empty(),
        })
    }
}

// ============================================================================
// 3. PersistencePort
// ============================================================================

/// Unique key for a client's reliable input write to a specific pane registration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DurableInputKey {
    pub client_id: ClientId,
    pub pane_id: PaneId,
    pub pane_registration: PaneRegistrationId,
    pub input_serial: InputSerial,
}

/// Durable journal record for one input attempt (redacted: stores SHA-256 + byte length only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableInputRecord {
    pub key: DurableInputKey,
    pub durable_pane_id: DurablePaneId,
    pub payload: RedactedInputSummary,
    pub stage: DeliveryStage,
    pub applied_bytes: Option<usize>,
    pub replay_permitted: bool,
    pub recorded_at_ms: u64,
}

/// Durable checkpoint capturing topology, focus, guardian state, and session identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedRecoveryCheckpoint {
    pub session_incarnation: SessionIncarnationId,
    pub topology_revision: TopologyRevision,
    pub saved_at_ms: u64,
    pub topology_json: String,
    pub topology_digest_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PersistenceError {
    #[error("persistence capacity exceeded (max {max_entries})")]
    CapacityExceeded { max_entries: usize },
    #[error("persistence sync interrupted before durable commit")]
    CrashInterrupted,
    #[error("persistence store unavailable")]
    Unavailable,
}

/// Bounded persistence interface for durable input intents/outcomes and recovery checkpoints.
pub trait PersistencePort {
    fn append_input_intent(&mut self, record: DurableInputRecord) -> Result<u64, PersistenceError>;

    fn commit_input_outcome(
        &mut self,
        key: &DurableInputKey,
        stage: DeliveryStage,
        applied_bytes: Option<usize>,
        replay_permitted: bool,
        committed_at_ms: u64,
    ) -> Result<u64, PersistenceError>;

    fn save_checkpoint(
        &mut self,
        checkpoint: PersistedRecoveryCheckpoint,
    ) -> Result<(), PersistenceError>;

    fn load_checkpoint(&self) -> Result<Option<PersistedRecoveryCheckpoint>, PersistenceError>;

    fn load_input_records(&self) -> Result<Vec<DurableInputRecord>, PersistenceError>;
}

/// Deterministic bounded in-memory persistence port with fault injection on commit.
#[derive(Debug, Clone)]
pub struct InMemoryPersistencePort {
    max_records: usize,
    journal_sequence: u64,
    records: BTreeMap<DurableInputKey, DurableInputRecord>,
    checkpoint: Option<PersistedRecoveryCheckpoint>,
    fail_next_commit: bool,
}

impl Default for InMemoryPersistencePort {
    fn default() -> Self {
        Self::new(4_096)
    }
}

impl InMemoryPersistencePort {
    #[must_use]
    pub const fn new(max_records: usize) -> Self {
        Self {
            max_records,
            journal_sequence: 0,
            records: BTreeMap::new(),
            checkpoint: None,
            fail_next_commit: false,
        }
    }

    /// Inject a simulated crash right before the next `commit_input_outcome` syncs
    /// to disk (leaving the pre-write intent durable as `Unresolved`).
    pub fn fail_next_input_commit(&mut self) {
        self.fail_next_commit = true;
    }

    #[must_use]
    pub const fn journal_sequence(&self) -> u64 {
        self.journal_sequence
    }

    #[must_use]
    pub fn record(&self, key: &DurableInputKey) -> Option<&DurableInputRecord> {
        self.records.get(key)
    }
}

impl PersistencePort for InMemoryPersistencePort {
    fn append_input_intent(&mut self, record: DurableInputRecord) -> Result<u64, PersistenceError> {
        if !self.records.contains_key(&record.key) && self.records.len() >= self.max_records {
            return Err(PersistenceError::CapacityExceeded {
                max_entries: self.max_records,
            });
        }
        self.journal_sequence = self.journal_sequence.saturating_add(1);
        self.records.insert(record.key.clone(), record);
        Ok(self.journal_sequence)
    }

    fn commit_input_outcome(
        &mut self,
        key: &DurableInputKey,
        stage: DeliveryStage,
        applied_bytes: Option<usize>,
        replay_permitted: bool,
        committed_at_ms: u64,
    ) -> Result<u64, PersistenceError> {
        if self.fail_next_commit {
            self.fail_next_commit = false;
            return Err(PersistenceError::CrashInterrupted);
        }
        let Some(entry) = self.records.get_mut(key) else {
            return Err(PersistenceError::Unavailable);
        };
        entry.stage = stage;
        entry.applied_bytes = applied_bytes;
        entry.replay_permitted = replay_permitted;
        entry.recorded_at_ms = committed_at_ms;
        self.journal_sequence = self.journal_sequence.saturating_add(1);
        Ok(self.journal_sequence)
    }

    fn save_checkpoint(
        &mut self,
        checkpoint: PersistedRecoveryCheckpoint,
    ) -> Result<(), PersistenceError> {
        self.checkpoint = Some(checkpoint);
        Ok(())
    }

    fn load_checkpoint(&self) -> Result<Option<PersistedRecoveryCheckpoint>, PersistenceError> {
        Ok(self.checkpoint.clone())
    }

    fn load_input_records(&self) -> Result<Vec<DurableInputRecord>, PersistenceError> {
        Ok(self.records.values().cloned().collect())
    }
}

// ============================================================================
// 4. AuthorizationPort
// ============================================================================

/// Action checked by [`AuthorizationPort`] before mutating topology or PTY state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MuxAction {
    View,
    Input,
    Resize,
    Split,
    Close,
    Focus,
    AdoptGuardian,
}

/// Target scope evaluated by [`AuthorizationPort`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthTarget {
    pub window_id: Option<WindowId>,
    pub pane_id: Option<PaneId>,
    pub durable_pane_id: Option<DurablePaneId>,
}

/// Explicit authorization outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum AuthDecision {
    Allow,
    Deny { code: String },
}

/// Explicit authorization interface injected into the portable core.
pub trait AuthorizationPort {
    fn authorize(
        &self,
        principal: &ClientId,
        action: MuxAction,
        target: &AuthTarget,
    ) -> AuthDecision;
}

/// Deterministic rule-based authorization policy supporting allow-all default
/// plus explicit per-(client, action, optional pane) denials.
#[derive(Debug, Clone, Default)]
pub struct PolicyAuthorizationPort {
    denied: BTreeSet<(ClientId, MuxAction, Option<PaneId>)>,
}

impl PolicyAuthorizationPort {
    #[must_use]
    pub fn allow_all() -> Self {
        Self::default()
    }

    pub fn deny(&mut self, client_id: ClientId, action: MuxAction, pane_id: Option<PaneId>) {
        self.denied.insert((client_id, action, pane_id));
    }

    pub fn allow(&mut self, client_id: &ClientId, action: MuxAction, pane_id: Option<PaneId>) {
        self.denied.remove(&(client_id.clone(), action, pane_id));
    }
}

impl AuthorizationPort for PolicyAuthorizationPort {
    fn authorize(
        &self,
        principal: &ClientId,
        action: MuxAction,
        target: &AuthTarget,
    ) -> AuthDecision {
        if self.denied.contains(&(principal.clone(), action, None))
            || target.pane_id.is_some_and(|pane_id| {
                self.denied
                    .contains(&(principal.clone(), action, Some(pane_id)))
            })
        {
            return AuthDecision::Deny {
                code: format!("denied_{action:?}").to_lowercase(),
            };
        }
        AuthDecision::Allow
    }
}

// ============================================================================
// 5. RendererPort
// ============================================================================

/// Kind of render obligation emitted to a client renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderUpdateKind {
    Snapshot,
    Delta,
}

/// Bounded render delivery obligation emitted from the portable core to a client renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderDeliveryUpdate {
    pub session_incarnation: SessionIncarnationId,
    pub connection_generation: u64,
    pub topology_revision: TopologyRevision,
    pub pane_id: PaneId,
    pub pane_registration: PaneRegistrationId,
    pub render_generation: RenderGeneration,
    pub sequence: StreamSequence,
    pub base_sequence: Option<StreamSequence>,
    pub attempt: u16,
    pub kind: RenderUpdateKind,
    pub dimensions: Dimensions,
    pub output_watermark_bytes: u64,
    pub stage: DeliveryStage,
}

/// Result of attempting to enqueue a render update into a bounded client renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RendererEnqueueOutcome {
    Queued { queue_depth: usize, capacity: usize },
    BackpressureQueueFull { queue_depth: usize, capacity: usize },
    Disconnected,
}

/// Reason a client renderer NACKed a render update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenderNackReason {
    DetectedGap,
    BaseMismatch,
    CommitInterrupted,
    ResourceLimit,
}

/// Explicit settlement feedback from a client renderer (ACK vs typed NACK).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderSettlement {
    pub connection_generation: u64,
    pub pane_id: PaneId,
    pub pane_registration: PaneRegistrationId,
    pub render_generation: RenderGeneration,
    pub sequence: StreamSequence,
    pub attempt: u16,
    pub outcome: RenderSettlementOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RenderSettlementOutcome {
    Applied {
        applied_sequence: StreamSequence,
    },
    Nack {
        reason: RenderNackReason,
        observed_sequence: Option<StreamSequence>,
    },
}

/// Bounded renderer interface injected into the portable multiplexer core.
pub trait RendererPort {
    fn enqueue_render(
        &mut self,
        client_id: &ClientId,
        update: &RenderDeliveryUpdate,
    ) -> RendererEnqueueOutcome;

    fn poll_settlement(&mut self, client_id: &ClientId) -> Option<RenderSettlement>;
}

#[derive(Debug, Clone)]
struct ClientRendererMailbox {
    capacity: usize,
    connected: bool,
    queued: VecDeque<RenderDeliveryUpdate>,
    settlements: VecDeque<RenderSettlement>,
    max_observed_depth: usize,
    applied_history: Vec<RenderDeliveryUpdate>,
}

/// Deterministic bounded renderer port supporting slow-renderer backpressure,
/// explicit ACK/NACK settlement, and disconnect/reconnect testing.
#[derive(Debug, Clone)]
pub struct DeterministicRendererPort {
    default_capacity: usize,
    clients: BTreeMap<ClientId, ClientRendererMailbox>,
}

impl Default for DeterministicRendererPort {
    fn default() -> Self {
        Self::new(4)
    }
}

impl DeterministicRendererPort {
    #[must_use]
    pub const fn new(default_capacity: usize) -> Self {
        Self {
            default_capacity,
            clients: BTreeMap::new(),
        }
    }

    pub fn register_client(&mut self, client_id: ClientId, capacity: usize) {
        self.clients.insert(
            client_id,
            ClientRendererMailbox {
                capacity: capacity.max(1),
                connected: true,
                queued: VecDeque::new(),
                settlements: VecDeque::new(),
                max_observed_depth: 0,
                applied_history: Vec::new(),
            },
        );
    }

    pub fn disconnect_client(&mut self, client_id: &ClientId) {
        if let Some(box_state) = self.clients.get_mut(client_id) {
            box_state.connected = false;
            box_state.queued.clear();
            box_state.settlements.clear();
        }
    }

    pub fn reconnect_client(&mut self, client_id: &ClientId, capacity: usize) {
        self.register_client(client_id.clone(), capacity);
    }

    /// Pop the oldest queued render update and push an `Applied` settlement.
    pub fn apply_next(&mut self, client_id: &ClientId) -> Option<RenderDeliveryUpdate> {
        let mailbox = self.clients.get_mut(client_id)?;
        let update = mailbox.queued.pop_front()?;
        mailbox.settlements.push_back(RenderSettlement {
            connection_generation: update.connection_generation,
            pane_id: update.pane_id,
            pane_registration: update.pane_registration,
            render_generation: update.render_generation,
            sequence: update.sequence,
            attempt: update.attempt,
            outcome: RenderSettlementOutcome::Applied {
                applied_sequence: update.sequence,
            },
        });
        mailbox.applied_history.push(update.clone());
        Some(update)
    }

    /// Pop the oldest queued render update and push a typed `Nack` settlement.
    pub fn nack_next(
        &mut self,
        client_id: &ClientId,
        reason: RenderNackReason,
        observed_sequence: Option<StreamSequence>,
    ) -> Option<RenderDeliveryUpdate> {
        let mailbox = self.clients.get_mut(client_id)?;
        let update = mailbox.queued.pop_front()?;
        mailbox.settlements.push_back(RenderSettlement {
            connection_generation: update.connection_generation,
            pane_id: update.pane_id,
            pane_registration: update.pane_registration,
            render_generation: update.render_generation,
            sequence: update.sequence,
            attempt: update.attempt,
            outcome: RenderSettlementOutcome::Nack {
                reason,
                observed_sequence,
            },
        });
        Some(update)
    }

    /// Pop the oldest queued render update without emitting a renderer-port
    /// settlement (models a client receiving a gapped frame and answering via
    /// the pinned wire protocol `ClientMessage::Resync(Gap)` instead).
    pub fn discard_next(&mut self, client_id: &ClientId) -> Option<RenderDeliveryUpdate> {
        let mailbox = self.clients.get_mut(client_id)?;
        mailbox.queued.pop_front()
    }

    #[must_use]
    pub fn queue_depth(&self, client_id: &ClientId) -> usize {
        self.clients
            .get(client_id)
            .map_or(0, |mailbox| mailbox.queued.len())
    }

    #[must_use]
    pub fn max_observed_depth(&self, client_id: &ClientId) -> usize {
        self.clients
            .get(client_id)
            .map_or(0, |mailbox| mailbox.max_observed_depth)
    }

    #[must_use]
    pub fn applied_history(&self, client_id: &ClientId) -> &[RenderDeliveryUpdate] {
        self.clients
            .get(client_id)
            .map_or(&[], |mailbox| mailbox.applied_history.as_slice())
    }
}

impl RendererPort for DeterministicRendererPort {
    fn enqueue_render(
        &mut self,
        client_id: &ClientId,
        update: &RenderDeliveryUpdate,
    ) -> RendererEnqueueOutcome {
        let mailbox =
            self.clients
                .entry(client_id.clone())
                .or_insert_with(|| ClientRendererMailbox {
                    capacity: self.default_capacity.max(1),
                    connected: true,
                    queued: VecDeque::new(),
                    settlements: VecDeque::new(),
                    max_observed_depth: 0,
                    applied_history: Vec::new(),
                });
        if !mailbox.connected {
            return RendererEnqueueOutcome::Disconnected;
        }
        if mailbox.queued.len() >= mailbox.capacity {
            return RendererEnqueueOutcome::BackpressureQueueFull {
                queue_depth: mailbox.queued.len(),
                capacity: mailbox.capacity,
            };
        }
        mailbox.queued.push_back(update.clone());
        mailbox.max_observed_depth = mailbox.max_observed_depth.max(mailbox.queued.len());
        RendererEnqueueOutcome::Queued {
            queue_depth: mailbox.queued.len(),
            capacity: mailbox.capacity,
        }
    }

    fn poll_settlement(&mut self, client_id: &ClientId) -> Option<RenderSettlement> {
        self.clients
            .get_mut(client_id)
            .and_then(|mailbox| mailbox.settlements.pop_front())
    }
}

/// Candidate record observed from a PTY guardian during crash recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardianAdoptionCandidate {
    pub pane_id: PaneId,
    pub durable_pane_id: DurablePaneId,
    pub observed_registration: PaneRegistrationId,
    pub guardian_incarnation: GuardianIncarnationId,
    pub guardian_generation: u64,
    pub output_watermark_bytes: u64,
    pub live: bool,
}
