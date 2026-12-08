//! Wire protocol message types for distributed wa communication.
//!
//! Defines versioned message envelopes exchanged between `wa-agent` instances
//! and an aggregator. All messages are JSON-serializable, timestamped in epoch
//! milliseconds, and include a protocol version for forward/backward compat.

use serde::de::Error as _;
use serde::{Deserialize, Serialize};

use crate::patterns::{AgentType, Severity};

/// Current protocol version. Bump on breaking changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum allowed message payload size in bytes (1 MiB).
/// Overridable via `[tuning.wire_protocol] max_message_size` in ft.toml.
/// Both sender and receiver must agree on this value in distributed mode.
pub const MAX_MESSAGE_SIZE: usize =
    crate::tuning_config::WireProtocolTuning::DEFAULT_MAX_MESSAGE_SIZE;
/// Maximum sender identity length in bytes.
/// Overridable via `[tuning.wire_protocol] max_sender_id_len` in ft.toml.
pub const MAX_SENDER_ID_LEN: usize =
    crate::tuning_config::WireProtocolTuning::DEFAULT_MAX_SENDER_ID_LEN;
/// Default idle window before a sender is considered stale.
pub const DEFAULT_AGENT_STALE_AFTER_MS: i64 = 5 * 60 * 1000;

/// Largest sequence value that can be persisted losslessly in SQLite INTEGER.
const MAX_DURABLE_SEQUENCE: u64 = i64::MAX as u64;

/// Resolved wire-protocol limits derived from tuning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireProtocolLimits {
    pub max_message_size: usize,
    pub max_sender_id_len: usize,
}

impl Default for WireProtocolLimits {
    fn default() -> Self {
        resolve_limits(None)
    }
}

/// Resolve wire-protocol limits from tuning, falling back to compile-time defaults.
#[must_use]
pub fn resolve_limits(
    tuning: Option<&crate::tuning_config::WireProtocolTuning>,
) -> WireProtocolLimits {
    match tuning {
        Some(tuning) => WireProtocolLimits {
            max_message_size: tuning.max_message_size,
            max_sender_id_len: tuning.max_sender_id_len,
        },
        None => WireProtocolLimits {
            max_message_size: MAX_MESSAGE_SIZE,
            max_sender_id_len: MAX_SENDER_ID_LEN,
        },
    }
}

// ---------------------------------------------------------------------------
// Core wire messages
// ---------------------------------------------------------------------------

/// Pane metadata broadcast when a pane is first discovered or updated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneMeta {
    pub pane_id: u64,
    pub pane_uuid: Option<String>,
    pub domain: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub rows: Option<u16>,
    pub cols: Option<u16>,
    pub observed: bool,
    pub timestamp_ms: i64,
}

/// A captured output delta from a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneDelta {
    /// Immutable capture binding of this exact source segment, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_uuid: Option<String>,
    pub pane_id: u64,
    pub seq: u64,
    pub content: String,
    pub content_len: usize,
    pub captured_at_ms: i64,
}

/// A gap in the capture stream (e.g., daemon restart, timeout).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapNotice {
    pub pane_id: u64,
    pub seq_before: u64,
    pub seq_after: u64,
    pub reason: String,
    pub detected_at_ms: i64,
}

/// A detection event from the pattern engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectionNotice {
    pub rule_id: String,
    pub agent_type: AgentType,
    pub event_type: String,
    pub severity: Severity,
    #[serde(deserialize_with = "crate::deserialize_finite_f64")]
    pub confidence: f64,
    pub extracted: serde_json::Value,
    pub matched_text: String,
    pub pane_id: u64,
    pub pane_uuid: Option<String>,
    pub detected_at_ms: i64,
}

/// Snapshot of all currently known panes (periodic heartbeat).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanesMeta {
    pub panes: Vec<PaneMeta>,
    pub timestamp_ms: i64,
}

// ---------------------------------------------------------------------------
// Envelope
// ---------------------------------------------------------------------------

/// All possible wire message payloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WirePayload {
    PaneMeta(PaneMeta),
    PaneDelta(PaneDelta),
    Gap(GapNotice),
    Detection(DetectionNotice),
    PanesMeta(PanesMeta),
}

/// Versioned envelope wrapping every wire message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireEnvelope {
    /// Protocol version for compat checking.
    pub version: u32,
    /// Monotonically increasing per sender for ordering and dedup.
    pub seq: u64,
    /// Sender identity (hostname or agent id).
    pub sender: String,
    /// Epoch-ms timestamp when the message was created.
    pub sent_at_ms: i64,
    /// The actual payload.
    pub payload: WirePayload,
}

impl WireEnvelope {
    /// Create a new envelope with the current protocol version.
    pub fn new(seq: u64, sender: impl Into<String>, payload: WirePayload) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            seq,
            sender: sender.into(),
            sent_at_ms: epoch_ms_now(),
            payload,
        }
    }

    /// Serialize to JSON bytes.
    pub fn to_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec(self)
    }

    /// Deserialize from JSON bytes with size validation.
    pub fn from_json(bytes: &[u8]) -> Result<Self, WireProtocolError> {
        Self::from_json_with_limits(bytes, WireProtocolLimits::default())
    }

    /// Deserialize from JSON bytes with caller-provided wire-protocol limits.
    pub fn from_json_with_limits(
        bytes: &[u8],
        limits: WireProtocolLimits,
    ) -> Result<Self, WireProtocolError> {
        if bytes.len() > limits.max_message_size {
            return Err(WireProtocolError::MessageTooLarge {
                size: bytes.len(),
                max: limits.max_message_size,
            });
        }
        let envelope: Self =
            serde_json::from_slice(bytes).map_err(WireProtocolError::InvalidJson)?;
        validate_envelope_protocol_with_limits(&envelope, limits)?;
        Ok(envelope)
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors from wire protocol encode/decode.
#[derive(Debug, thiserror::Error)]
pub enum WireProtocolError {
    #[error("invalid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("message too large: {size} bytes (max {max})")]
    MessageTooLarge { size: usize, max: usize },
    #[error("protocol version mismatch: expected {expected}, got {got}")]
    VersionMismatch { expected: u32, got: u32 },
    #[error("invalid sender identity '{sender}': {reason}")]
    InvalidSender {
        sender: String,
        reason: &'static str,
    },
    #[error("aggregator capacity exceeded: max tracked agents {max}, rejected sender '{sender}'")]
    TooManyAgents { max: usize, sender: String },
    #[error("invalid sequence number: u64::MAX is reserved (sender '{sender}')")]
    InvalidSequence { sender: String },
}

// ---------------------------------------------------------------------------
// Agent streamer: converts EventBus events to WireEnvelopes
// ---------------------------------------------------------------------------

use crate::events::Event;

/// Connection state for the agent streamer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
}

/// Configuration for exponential backoff on reconnect.
#[derive(Debug, Clone)]
pub struct BackoffConfig {
    pub initial_ms: u64,
    pub max_ms: u64,
    pub multiplier: f64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial_ms: 500,
            max_ms: 30_000,
            multiplier: 2.0,
        }
    }
}

impl BackoffConfig {
    /// Calculate delay for a given attempt number (0-based).
    #[must_use]
    pub fn delay_ms(&self, attempt: u32) -> u64 {
        if self.max_ms == 0 {
            return 0;
        }
        if self.initial_ms == 0 || !self.multiplier.is_finite() || self.multiplier <= 0.0 {
            return self.max_ms;
        }

        let initial = self.initial_ms.min(self.max_ms);
        if attempt == 0 || self.multiplier <= 1.0 || initial == self.max_ms {
            return initial;
        }

        let attempts_to_cap = (self.max_ms as f64 / self.initial_ms as f64)
            .log(self.multiplier)
            .ceil();
        if (attempt as f64) >= attempts_to_cap {
            return self.max_ms;
        }

        let exponent = i32::try_from(attempt).unwrap_or(i32::MAX);
        let delay = self.initial_ms as f64 * self.multiplier.powi(exponent);
        if !delay.is_finite() || delay >= self.max_ms as f64 {
            return self.max_ms;
        }
        delay as u64
    }
}

/// Converts `Event` bus events into `WireEnvelope` messages for streaming.
///
/// The streamer is transport-agnostic: it produces serialized messages
/// that a transport layer (WebSocket, TCP, etc.) sends to the aggregator.
pub struct AgentStreamer {
    sender_id: String,
    seq: u64,
    state: ConnectionState,
    backoff: BackoffConfig,
    messages_sent: u64,
    messages_filtered: u64,
    messages_seq_exhausted: u64,
}

impl AgentStreamer {
    /// Create a new agent streamer with the given sender identity.
    pub fn new(sender_id: impl Into<String>) -> Self {
        Self {
            sender_id: sender_id.into(),
            seq: 0,
            state: ConnectionState::Disconnected,
            backoff: BackoffConfig::default(),
            messages_sent: 0,
            messages_filtered: 0,
            messages_seq_exhausted: 0,
        }
    }

    /// Create with custom backoff config.
    pub fn with_backoff(sender_id: impl Into<String>, backoff: BackoffConfig) -> Self {
        Self {
            sender_id: sender_id.into(),
            seq: 0,
            state: ConnectionState::Disconnected,
            backoff,
            messages_sent: 0,
            messages_filtered: 0,
            messages_seq_exhausted: 0,
        }
    }

    /// Current connection state.
    #[must_use]
    pub fn state(&self) -> ConnectionState {
        self.state
    }

    /// Total messages successfully produced.
    #[must_use]
    pub fn messages_sent(&self) -> u64 {
        self.messages_sent
    }

    /// Events that did not produce a wire envelope and were intentionally
    /// filtered out of the stream — workflow internals, user-var
    /// receipts, and pane-disappearance events that are local-only by
    /// design (see `event_to_envelope`'s closing match arm). This is
    /// not a count of *dropped* envelopes; the streamer never drops a
    /// successfully-constructed envelope. A jump in this counter
    /// signals "more local-only events than usual flowed through the
    /// streamer", not "the wire is losing data".
    #[must_use]
    pub fn messages_filtered(&self) -> u64 {
        self.messages_filtered
    }

    /// Streamable events that could not be turned into a wire envelope
    /// because the streamer's `seq` reached the reserved `u64::MAX`
    /// sentinel and refused to mint another envelope. This is a hard
    /// wire-level fault distinct from `messages_filtered`: the local-
    /// only filter arm is by-design, sequence exhaustion is not. In
    /// practice this counter stays at zero unless the streamer has
    /// produced ~18 quintillion envelopes — but the counter exists so
    /// operators can detect the condition rather than seeing both
    /// `messages_sent` and `messages_filtered` go quiet for an event
    /// class that is still flowing through.
    #[must_use]
    pub fn messages_seq_exhausted(&self) -> u64 {
        self.messages_seq_exhausted
    }

    /// Current sequence number.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Transition to connected state.
    pub fn mark_connected(&mut self) {
        self.state = ConnectionState::Connected;
    }

    /// Transition to reconnecting state, returning the backoff delay in ms.
    pub fn mark_reconnecting(&mut self) -> u64 {
        let attempt = match self.state {
            ConnectionState::Reconnecting { attempt } => attempt.saturating_add(1),
            _ => 0,
        };
        self.state = ConnectionState::Reconnecting { attempt };
        self.backoff.delay_ms(attempt)
    }

    /// Transition to disconnected state.
    pub fn mark_disconnected(&mut self) {
        self.state = ConnectionState::Disconnected;
    }

    /// Convert an EventBus event to a WireEnvelope, if the event maps to a
    /// wire message. Returns `None` for events that don't need streaming
    /// (workflow internal state, user-var internals) or when the sender has
    /// exhausted the representable non-reserved sequence space.
    pub fn event_to_envelope(&mut self, event: &Event) -> Option<WireEnvelope> {
        let payload = match event {
            Event::SegmentCaptured {
                pane_id,
                seq,
                content_len: _,
            } => Some(WirePayload::PaneDelta(PaneDelta {
                capture_uuid: None,
                pane_id: *pane_id,
                seq: *seq,
                // Content is not carried on the bus event; callers that want to
                // emit a real wire delta must fill both fields from storage.
                content: String::new(),
                content_len: 0,
                captured_at_ms: epoch_ms_now(),
            })),

            Event::GapDetected {
                pane_id,
                seq_before,
                seq_after,
                reason,
                detected_at_ms,
            } => Some(WirePayload::Gap(GapNotice {
                pane_id: *pane_id,
                seq_before: *seq_before,
                seq_after: *seq_after,
                reason: reason.clone(),
                detected_at_ms: *detected_at_ms,
            })),

            Event::PatternDetected {
                pane_id,
                pane_uuid,
                detection,
                ..
            } => Some(WirePayload::Detection(DetectionNotice {
                rule_id: detection.rule_id.clone(),
                agent_type: detection.agent_type,
                event_type: detection.event_type.clone(),
                severity: detection.severity,
                confidence: detection.confidence,
                extracted: detection.extracted.clone(),
                matched_text: detection.matched_text.clone(),
                pane_id: *pane_id,
                pane_uuid: pane_uuid.clone(),
                detected_at_ms: epoch_ms_now(),
            })),

            Event::PaneDiscovered {
                pane_id,
                domain,
                title,
            } => Some(WirePayload::PaneMeta(PaneMeta {
                pane_id: *pane_id,
                pane_uuid: None,
                domain: domain.clone(),
                title: Some(title.clone()),
                cwd: None,
                rows: None,
                cols: None,
                observed: true,
                timestamp_ms: epoch_ms_now(),
            })),

            // Workflow events and user-var events are local-only; not streamed.
            Event::PaneDisappeared { .. }
            | Event::WorkflowStarted { .. }
            | Event::WorkflowStep { .. }
            | Event::WorkflowCompleted { .. }
            | Event::UserVarReceived { .. } => None,
            // Mission audit events are local-only; not streamed.
            #[cfg(feature = "subprocess-bridge")]
            Event::MissionAudit { .. } => None,
        };

        match payload {
            Some(p) => {
                if self.seq >= u64::MAX - 1 {
                    // `u64::MAX` is a reserved invalid wire sequence. Stop
                    // before constructing an envelope receivers must reject.
                    // Count + log the saturation so it doesn't disappear into
                    // a silent "messages_sent stopped going up" mystery; see
                    // `messages_seq_exhausted()` for semantics.
                    self.messages_seq_exhausted = self.messages_seq_exhausted.saturating_add(1);
                    if self.messages_seq_exhausted == 1 {
                        // Once-per-streamer warning. The condition is
                        // permanent (seq never decreases), so subsequent
                        // increments would just spam the log.
                        tracing::warn!(
                            sender = %self.sender_id,
                            seq = self.seq,
                            "AgentStreamer sequence space exhausted; \
                             refusing to mint further envelopes (reserved \
                             u64::MAX sentinel)"
                        );
                    }
                    return None;
                }
                self.seq += 1;
                self.messages_sent = self.messages_sent.saturating_add(1);
                Some(WireEnvelope::new(self.seq, &self.sender_id, p))
            }
            None => {
                // Local-only event filtered out of the wire stream.
                // Counted so operators can verify the filter is doing
                // its job rather than an event class going missing
                // entirely. See `messages_filtered()` for semantics.
                self.messages_filtered = self.messages_filtered.saturating_add(1);
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Aggregator: accepts and processes incoming agent streams
// ---------------------------------------------------------------------------

use std::collections::HashMap;

/// Per-agent tracking state within the aggregator.
#[derive(Debug, Clone)]
struct AgentSession {
    /// Last sequence number received from this agent (for ordering/dedup).
    last_seq: u64,
    /// Total messages received from this agent.
    messages_received: u64,
    /// Total duplicates skipped.
    duplicates_skipped: u64,
    /// Local receipt timestamp of the last accepted or duplicate envelope.
    last_seen_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSessionSnapshot {
    last_seq: u64,
    messages_received: u64,
    duplicates_skipped: u64,
    last_seen_ms: i64,
}

/// Result of processing an incoming wire message.
#[derive(Debug, Clone, PartialEq)]
pub enum IngestResult {
    /// Message accepted and payload extracted.
    Accepted(WirePayload),
    /// Duplicate message (already seen this seq from this sender).
    Duplicate { sender: String, seq: u64 },
}

/// Aggregator that processes incoming wire messages from agents.
///
/// Provides per-agent dedup, ordering validation, and metrics.
/// Transport-agnostic: the caller feeds raw JSON bytes, the aggregator
/// returns processed payloads ready for the event bus / storage.
pub struct Aggregator {
    agents: HashMap<String, AgentSession>,
    total_accepted: u64,
    total_rejected: u64,
    max_agents: usize,
    stale_after_ms: i64,
    limits: WireProtocolLimits,
}

impl Aggregator {
    /// Create a new aggregator with a maximum number of tracked agents.
    pub fn new(max_agents: usize) -> Self {
        Self::with_stale_after(max_agents, DEFAULT_AGENT_STALE_AFTER_MS)
    }

    /// Create a new aggregator with caller-provided wire-protocol limits.
    pub fn with_limits(max_agents: usize, limits: WireProtocolLimits) -> Self {
        Self::with_limits_and_stale_after(max_agents, limits, DEFAULT_AGENT_STALE_AFTER_MS)
    }

    /// Create a new aggregator with a custom stale-agent threshold.
    pub fn with_stale_after(max_agents: usize, stale_after_ms: i64) -> Self {
        Self::with_limits_and_stale_after(max_agents, WireProtocolLimits::default(), stale_after_ms)
    }

    /// Create a new aggregator with custom limits and stale-agent threshold.
    pub fn with_limits_and_stale_after(
        max_agents: usize,
        limits: WireProtocolLimits,
        stale_after_ms: i64,
    ) -> Self {
        Self {
            agents: HashMap::new(),
            total_accepted: 0,
            total_rejected: 0,
            max_agents,
            stale_after_ms,
            limits,
        }
    }

    /// Process a raw JSON wire message. Returns the payload if accepted.
    pub fn ingest(&mut self, bytes: &[u8]) -> Result<IngestResult, WireProtocolError> {
        let envelope = match WireEnvelope::from_json_with_limits(bytes, self.limits) {
            Ok(envelope) => envelope,
            Err(err) => {
                self.total_rejected = self.total_rejected.saturating_add(1);
                return Err(err);
            }
        };
        self.ingest_envelope_at(envelope, epoch_ms_now())
    }

    /// Process a decoded envelope. Returns the payload if accepted.
    pub fn ingest_envelope(
        &mut self,
        envelope: WireEnvelope,
    ) -> Result<IngestResult, WireProtocolError> {
        self.ingest_envelope_at(envelope, epoch_ms_now())
    }

    /// Process a decoded envelope using the aggregator host's receipt clock.
    ///
    /// The caller must pass a local receive timestamp, not the sender-reported
    /// `sent_at_ms`. Capacity eviction and stale-session pruning are local
    /// liveness decisions and must not trust remote clocks.
    pub fn ingest_envelope_at(
        &mut self,
        envelope: WireEnvelope,
        received_at_ms: i64,
    ) -> Result<IngestResult, WireProtocolError> {
        if let Err(err) = validate_envelope_protocol_with_limits(&envelope, self.limits) {
            self.total_rejected = self.total_rejected.saturating_add(1);
            return Err(err);
        }

        // If a sender reconnects after its local liveness window expires, do
        // not let stale dedup state trap the reset sequence counter forever.
        if self.stale_after_ms > 0
            && self.agents.get(&envelope.sender).is_some_and(|session| {
                received_at_ms.saturating_sub(session.last_seen_ms) >= self.stale_after_ms
            })
        {
            self.agents.remove(&envelope.sender);
        }

        let is_new = !self.agents.contains_key(&envelope.sender);
        if is_new && self.agents.len() >= self.max_agents {
            self.prune_stale_agents(received_at_ms);
        }
        if is_new && self.agents.len() >= self.max_agents {
            self.total_rejected = self.total_rejected.saturating_add(1);
            return Err(WireProtocolError::TooManyAgents {
                max: self.max_agents,
                sender: envelope.sender,
            });
        }

        let session = self
            .agents
            .entry(envelope.sender.clone())
            .or_insert(AgentSession {
                last_seq: 0,
                messages_received: 0,
                duplicates_skipped: 0,
                last_seen_ms: 0,
            });

        // Dedup: skip if we've already seen this or a later seq from this sender.
        // Use messages_received > 0 to allow seq=0 on first message.
        if session.messages_received > 0 && envelope.seq <= session.last_seq {
            session.duplicates_skipped = session.duplicates_skipped.saturating_add(1);
            session.last_seen_ms = session.last_seen_ms.max(received_at_ms);
            return Ok(IngestResult::Duplicate {
                sender: envelope.sender,
                seq: envelope.seq,
            });
        }

        session.last_seq = envelope.seq;
        session.messages_received = session.messages_received.saturating_add(1);
        session.last_seen_ms = session.last_seen_ms.max(received_at_ms);
        self.total_accepted = self.total_accepted.saturating_add(1);

        Ok(IngestResult::Accepted(envelope.payload))
    }

    /// Number of unique agents currently tracked.
    #[must_use]
    pub fn agent_count(&self) -> usize {
        self.agents.len()
    }

    /// Remove a tracked sender session explicitly.
    ///
    /// Returns `true` when a session was present and removed.
    pub fn remove_agent(&mut self, sender: &str) -> bool {
        self.agents.remove(sender).is_some()
    }

    #[must_use]
    pub fn agent_session_snapshot(&self, sender: &str) -> Option<AgentSessionSnapshot> {
        self.agents.get(sender).map(|session| AgentSessionSnapshot {
            last_seq: session.last_seq,
            messages_received: session.messages_received,
            duplicates_skipped: session.duplicates_skipped,
            last_seen_ms: session.last_seen_ms,
        })
    }

    pub fn rollback_accepted(&mut self, sender: &str, previous: Option<AgentSessionSnapshot>) {
        let current_messages = self
            .agents
            .get(sender)
            .map_or(0, |session| session.messages_received);
        let previous_messages = previous
            .as_ref()
            .map_or(0, |snapshot| snapshot.messages_received);

        match previous {
            Some(previous) => {
                self.agents.insert(
                    sender.to_string(),
                    AgentSession {
                        last_seq: previous.last_seq,
                        messages_received: previous.messages_received,
                        duplicates_skipped: previous.duplicates_skipped,
                        last_seen_ms: previous.last_seen_ms,
                    },
                );
            }
            None => {
                self.agents.remove(sender);
            }
        }
        // Once a committed-accept metric saturates we keep it sticky at MAX:
        // rollback cannot know which accepted message crossed the saturation
        // boundary, so decrementing would under-report after saturation.
        if self.total_accepted != u64::MAX {
            self.total_accepted = match current_messages.cmp(&previous_messages) {
                std::cmp::Ordering::Greater => self
                    .total_accepted
                    .saturating_sub(current_messages - previous_messages),
                std::cmp::Ordering::Less => self
                    .total_accepted
                    .saturating_add(previous_messages - current_messages),
                std::cmp::Ordering::Equal => self.total_accepted,
            };
        }
    }

    /// Total accepted messages across all agents.
    #[must_use]
    pub fn total_accepted(&self) -> u64 {
        self.total_accepted
    }

    /// Total rejected messages (parse errors, etc.).
    #[must_use]
    pub fn total_rejected(&self) -> u64 {
        self.total_rejected
    }

    /// Remove tracked senders that have not been seen within `stale_after_ms`.
    ///
    /// Returns the number of removed sender sessions.
    pub fn prune_stale_agents(&mut self, now_ms: i64) -> usize {
        if self.stale_after_ms <= 0 {
            return 0;
        }

        let before = self.agents.len();
        self.agents
            .retain(|_, session| now_ms.saturating_sub(session.last_seen_ms) < self.stale_after_ms);
        before.saturating_sub(self.agents.len())
    }

    /// Get the last sequence number received from a given agent.
    #[must_use]
    pub fn agent_last_seq(&self, sender: &str) -> Option<u64> {
        self.agents.get(sender).map(|s| s.last_seq)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// br-ft-crpvd: cumulative count of `SystemTime::now() < UNIX_EPOCH`
/// events observed by the wire-protocol [`epoch_ms_now`]. Same
/// observability shape as `web::sse::EPOCH_CLOCK_ANOMALY_COUNT`
/// (ft-bn6qi) and `recording::RECORDING_CLOCK_ANOMALY_COUNT`
/// (ft-crpvd). Wire-protocol envelopes get replayed and audit-traced,
/// so a silent timestamp=0 during a clock anomaly window corrupts
/// distributed ordering across agents.
static WIRE_PROTOCOL_CLOCK_ANOMALY_COUNT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// br-ft-crpvd: cumulative count of wire-protocol clock-before-1970
/// anomalies. See [`WIRE_PROTOCOL_CLOCK_ANOMALY_COUNT`].
#[must_use]
pub fn wire_protocol_clock_anomaly_count() -> u64 {
    WIRE_PROTOCOL_CLOCK_ANOMALY_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

/// br-ft-crpvd: test-only reset for the clock-anomaly counter.
#[cfg(test)]
pub(crate) fn reset_wire_protocol_clock_anomaly_count_for_test() {
    WIRE_PROTOCOL_CLOCK_ANOMALY_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
}

fn epoch_ms_now() -> i64 {
    epoch_ms_now_from(std::time::SystemTime::now())
}

/// br-ft-crpvd: testable inner helper. Takes a `SystemTime` so a
/// regression test can inject a pre-epoch instant without depending
/// on the host clock. Pre-fix this used `unwrap_or_default()` which
/// silently produced timestamp=0 for every envelope during a clock
/// anomaly window — distributed wa communication would lose temporal
/// ordering across agents with no diagnostic.
fn epoch_ms_now_from(now: std::time::SystemTime) -> i64 {
    match now.duration_since(std::time::UNIX_EPOCH) {
        Ok(ts) => i64::try_from(ts.as_millis()).unwrap_or(i64::MAX),
        Err(err) => {
            WIRE_PROTOCOL_CLOCK_ANOMALY_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                target: "ft.wire_protocol.clock",
                event = "wire_protocol_clock_anomaly",
                pre_epoch_secs = err.duration().as_secs(),
                "system clock is before UNIX_EPOCH; wire-protocol envelope timestamp falling back to 0 (br-ft-crpvd)"
            );
            0
        }
    }
}

/// Validate a sender identity against the default wire-protocol limits.
///
/// Sender IDs are carried on every distributed envelope and are used as the
/// aggregator session key, so callers should validate them before opening a
/// long-lived stream.
pub fn validate_sender_identity(sender: &str) -> Result<(), WireProtocolError> {
    validate_sender_identity_with_limits(sender, WireProtocolLimits::default())
}

/// Validate a sender identity against resolved wire-protocol limits.
pub fn validate_sender_identity_with_limits(
    sender: &str,
    limits: WireProtocolLimits,
) -> Result<(), WireProtocolError> {
    if sender.trim().is_empty() {
        return Err(WireProtocolError::InvalidSender {
            sender: sender.to_string(),
            reason: "sender must not be empty",
        });
    }
    if sender.len() > limits.max_sender_id_len {
        return Err(WireProtocolError::InvalidSender {
            sender: sender.to_string(),
            reason: "sender exceeds max length",
        });
    }
    if sender
        .bytes()
        .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    {
        return Err(WireProtocolError::InvalidSender {
            sender: sender.to_string(),
            reason: "sender contains invalid characters",
        });
    }
    Ok(())
}

fn validate_optional_pane_uuid(
    pane_uuid: Option<&str>,
    label: &str,
) -> Result<(), WireProtocolError> {
    if pane_uuid.is_some_and(|pane_uuid| pane_uuid.trim().is_empty()) {
        return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
            format!("{label} pane_uuid must not be empty when present"),
        )));
    }
    Ok(())
}

fn validate_detection_identifier(value: &str, field: &str) -> Result<(), WireProtocolError> {
    if value.trim().is_empty() {
        return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
            format!("DetectionNotice {field} must not be empty"),
        )));
    }
    if value.split('.').any(|segment| segment.trim().is_empty()) {
        return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
            format!("DetectionNotice {field} must not contain empty dot-separated segments"),
        )));
    }
    if value.chars().any(char::is_whitespace) {
        return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
            format!("DetectionNotice {field} must not contain whitespace"),
        )));
    }
    Ok(())
}

fn validate_pane_meta(pane: &PaneMeta, label: &str) -> Result<(), WireProtocolError> {
    if pane.domain.trim().is_empty() {
        return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
            format!("{label} domain must not be empty"),
        )));
    }
    validate_optional_pane_uuid(pane.pane_uuid.as_deref(), label)?;
    Ok(())
}

fn validate_envelope_protocol_with_limits(
    envelope: &WireEnvelope,
    limits: WireProtocolLimits,
) -> Result<(), WireProtocolError> {
    if envelope.version != PROTOCOL_VERSION {
        return Err(WireProtocolError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: envelope.version,
        });
    }
    // Reserve `seq == u64::MAX` as a sentinel. Without this, an envelope
    // arriving with `seq == u64::MAX` as the FIRST message of a session
    // pins `last_seq` to MAX. Every subsequent envelope from the same
    // sender then satisfies `seq <= last_seq` (always true) and is
    // silently classified `IngestResult::Duplicate` — the legitimate
    // stream is permanently silenced for the lifetime of the session.
    // Same vector applies to a streamer whose `saturating_add` has
    // already pinned its outbound `seq` to MAX. Treat MAX as a wire-
    // protocol violation at the boundary.
    if envelope.seq == u64::MAX {
        return Err(WireProtocolError::InvalidSequence {
            sender: envelope.sender.clone(),
        });
    }
    validate_sender_identity_with_limits(&envelope.sender, limits)?;
    if let WirePayload::PaneMeta(pane) = &envelope.payload {
        validate_pane_meta(pane, "PaneMeta")?;
    }
    if let WirePayload::PaneDelta(delta) = &envelope.payload {
        if let Some(uuid) = &delta.capture_uuid {
            crate::storage::validate_capture_uuid(uuid).map_err(|_| {
                WireProtocolError::InvalidJson(serde_json::Error::custom(
                    "invalid PaneDelta capture UUID",
                ))
            })?;
        }
        if delta.content_len != delta.content.len() {
            return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
                format!(
                    "PaneDelta content_len ({}) does not match content length ({})",
                    delta.content_len,
                    delta.content.len()
                ),
            )));
        }
    }
    if let WirePayload::Gap(gap) = &envelope.payload {
        if gap.seq_before > MAX_DURABLE_SEQUENCE || gap.seq_after > MAX_DURABLE_SEQUENCE {
            return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
                format!(
                    "GapNotice sequence bounds ({}, {}) must not exceed the durable signed 64-bit sequence maximum ({MAX_DURABLE_SEQUENCE})",
                    gap.seq_before, gap.seq_after
                ),
            )));
        }
        // ft-5yi36: a leading gap is carried on the wire as
        // `seq_after == seq_before` (content missing before `seq_after`, nothing
        // before it). Only a strictly decreasing pair is a protocol violation.
        if gap.seq_after < gap.seq_before {
            return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
                format!(
                    "GapNotice seq_after ({}) must be greater than or equal to seq_before ({})",
                    gap.seq_after, gap.seq_before
                ),
            )));
        }
    }
    if let WirePayload::Detection(detection) = &envelope.payload {
        validate_optional_pane_uuid(detection.pane_uuid.as_deref(), "DetectionNotice")?;
        validate_detection_identifier(&detection.rule_id, "rule_id")?;
        validate_detection_identifier(&detection.event_type, "event_type")?;
        if !detection.confidence.is_finite() || !(0.0..=1.0).contains(&detection.confidence) {
            return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
                format!(
                    "DetectionNotice confidence ({}) must be finite and in [0, 1]",
                    detection.confidence
                ),
            )));
        }
    }
    if let WirePayload::PanesMeta(panes_meta) = &envelope.payload {
        let mut route_keys = std::collections::HashSet::with_capacity(panes_meta.panes.len());
        let mut pane_uuids = std::collections::HashSet::with_capacity(panes_meta.panes.len());
        for pane in &panes_meta.panes {
            validate_pane_meta(pane, "PanesMeta pane")?;
            let normalized_domain = pane.domain.trim();
            let route_key = (normalized_domain, pane.pane_id);
            if !route_keys.insert(route_key) {
                return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
                    format!(
                        "PanesMeta contains duplicate pane route key domain={} pane_id={}",
                        normalized_domain, pane.pane_id
                    ),
                )));
            }
            if let Some(pane_uuid) = &pane.pane_uuid {
                let normalized_pane_uuid = pane_uuid.trim();
                if !pane_uuids.insert(normalized_pane_uuid) {
                    return Err(WireProtocolError::InvalidJson(serde_json::Error::custom(
                        format!("PanesMeta contains duplicate pane_uuid {normalized_pane_uuid}"),
                    )));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pane_meta() -> PaneMeta {
        PaneMeta {
            pane_id: 42,
            pane_uuid: Some("abc-def-123".into()),
            domain: "local".into(),
            title: Some("codex".into()),
            cwd: Some("/home/user/project".into()),
            rows: Some(24),
            cols: Some(80),
            observed: true,
            timestamp_ms: 1_700_000_000_000,
        }
    }

    fn sample_pane_delta() -> PaneDelta {
        PaneDelta {
            capture_uuid: None,
            pane_id: 42,
            seq: 7,
            content: "Token usage: total=1000".into(),
            content_len: 23,
            captured_at_ms: 1_700_000_001_000,
        }
    }

    #[test]
    fn optional_segment_capture_roundtrips_without_changing_legacy_wire() {
        let mut delta = sample_pane_delta();
        for uuid in [
            None,
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Some("unknown"),
        ] {
            delta.capture_uuid = uuid.map(str::to_owned);
            let envelope = WireEnvelope::new(1, "source", WirePayload::PaneDelta(delta.clone()));
            let bytes = envelope.to_json().unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                value["payload"].get("capture_uuid").is_some(),
                uuid.is_some()
            );
            if uuid == Some("unknown") {
                assert!(WireEnvelope::from_json(&bytes).is_err());
            } else {
                assert_eq!(WireEnvelope::from_json(&bytes).unwrap(), envelope);
            }
        }
    }

    fn sample_gap() -> GapNotice {
        GapNotice {
            pane_id: 42,
            seq_before: 5,
            seq_after: 10,
            reason: "daemon_restart".into(),
            detected_at_ms: 1_700_000_002_000,
        }
    }

    fn sample_detection() -> DetectionNotice {
        DetectionNotice {
            rule_id: "codex.usage.reached".into(),
            agent_type: AgentType::Codex,
            event_type: "usage.reached".into(),
            severity: Severity::Critical,
            confidence: 1.0,
            extracted: serde_json::json!({"reset_time": "2:30 PM"}),
            matched_text: "You've hit your usage limit".into(),
            pane_id: 42,
            pane_uuid: Some("abc-def-123".into()),
            detected_at_ms: 1_700_000_003_000,
        }
    }

    fn sample_panes_meta() -> PanesMeta {
        PanesMeta {
            panes: vec![sample_pane_meta()],
            timestamp_ms: 1_700_000_004_000,
        }
    }

    // --- Round-trip tests ---

    #[test]
    fn roundtrip_pane_meta() {
        let envelope = WireEnvelope::new(1, "agent-1", WirePayload::PaneMeta(sample_pane_meta()));
        let bytes = envelope.to_json().unwrap();
        let decoded = WireEnvelope::from_json(&bytes).unwrap();
        assert_eq!(envelope.version, decoded.version);
        assert_eq!(envelope.seq, decoded.seq);
        assert_eq!(envelope.sender, decoded.sender);
        assert_eq!(envelope.payload, decoded.payload);
    }

    #[test]
    fn roundtrip_pane_delta() {
        let envelope = WireEnvelope::new(2, "agent-1", WirePayload::PaneDelta(sample_pane_delta()));
        let bytes = envelope.to_json().unwrap();
        let decoded = WireEnvelope::from_json(&bytes).unwrap();
        assert_eq!(envelope.payload, decoded.payload);
    }

    #[test]
    fn roundtrip_gap() {
        let envelope = WireEnvelope::new(3, "agent-1", WirePayload::Gap(sample_gap()));
        let bytes = envelope.to_json().unwrap();
        let decoded = WireEnvelope::from_json(&bytes).unwrap();
        assert_eq!(envelope.payload, decoded.payload);
    }

    #[test]
    fn roundtrip_detection() {
        for confidence in [0.0, 0.125, 1.0] {
            let mut detection = sample_detection();
            detection.confidence = confidence;
            let envelope = WireEnvelope::new(4, "agent-1", WirePayload::Detection(detection));
            let bytes = envelope.to_json().unwrap();
            let decoded = WireEnvelope::from_json(&bytes).unwrap();
            assert_eq!(envelope, decoded);
        }
    }

    #[test]
    fn roundtrip_panes_meta() {
        let envelope = WireEnvelope::new(5, "agent-1", WirePayload::PanesMeta(sample_panes_meta()));
        let bytes = envelope.to_json().unwrap();
        let decoded = WireEnvelope::from_json(&bytes).unwrap();
        assert_eq!(envelope.payload, decoded.payload);
    }

    // --- Envelope fields ---

    #[test]
    fn envelope_has_correct_version() {
        let envelope = WireEnvelope::new(1, "test", WirePayload::PaneMeta(sample_pane_meta()));
        assert_eq!(envelope.version, PROTOCOL_VERSION);
    }

    #[test]
    fn envelope_sender_preserved() {
        let envelope =
            WireEnvelope::new(1, "my-hostname", WirePayload::PaneMeta(sample_pane_meta()));
        let bytes = envelope.to_json().unwrap();
        let decoded = WireEnvelope::from_json(&bytes).unwrap();
        assert_eq!(decoded.sender, "my-hostname");
    }

    #[test]
    fn envelope_seq_preserved() {
        let envelope = WireEnvelope::new(999, "agent", WirePayload::PaneDelta(sample_pane_delta()));
        let bytes = envelope.to_json().unwrap();
        let decoded = WireEnvelope::from_json(&bytes).unwrap();
        assert_eq!(decoded.seq, 999);
    }

    // --- Tagged JSON format ---

    #[test]
    fn json_has_type_tag() {
        let envelope = WireEnvelope::new(1, "a", WirePayload::PaneMeta(sample_pane_meta()));
        let json_str = serde_json::to_string(&envelope).unwrap();
        assert!(json_str.contains("\"type\":\"pane_meta\""));

        let envelope = WireEnvelope::new(1, "a", WirePayload::PaneDelta(sample_pane_delta()));
        let json_str = serde_json::to_string(&envelope).unwrap();
        assert!(json_str.contains("\"type\":\"pane_delta\""));

        let envelope = WireEnvelope::new(1, "a", WirePayload::Gap(sample_gap()));
        let json_str = serde_json::to_string(&envelope).unwrap();
        assert!(json_str.contains("\"type\":\"gap\""));

        let envelope = WireEnvelope::new(1, "a", WirePayload::Detection(sample_detection()));
        let json_str = serde_json::to_string(&envelope).unwrap();
        assert!(json_str.contains("\"type\":\"detection\""));

        let envelope = WireEnvelope::new(1, "a", WirePayload::PanesMeta(sample_panes_meta()));
        let json_str = serde_json::to_string(&envelope).unwrap();
        assert!(json_str.contains("\"type\":\"panes_meta\""));
    }

    // --- Error handling ---

    #[test]
    fn rejects_oversized_message() {
        let huge = vec![b'{'; MAX_MESSAGE_SIZE + 1];
        let err = WireEnvelope::from_json(&huge).unwrap_err();
        assert!(
            matches!(err, WireProtocolError::MessageTooLarge { .. }),
            "expected MessageTooLarge, got: {err}"
        );
    }

    #[test]
    fn from_json_honors_custom_message_limit() {
        let envelope = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        let bytes = envelope.to_json().unwrap();
        let too_small = WireProtocolLimits {
            max_message_size: bytes.len().saturating_sub(1),
            max_sender_id_len: MAX_SENDER_ID_LEN,
        };

        let err = WireEnvelope::from_json_with_limits(&bytes, too_small).unwrap_err();
        assert!(matches!(
            err,
            WireProtocolError::MessageTooLarge { size, max }
                if size == bytes.len() && max == too_small.max_message_size
        ));

        let accepted = WireEnvelope::from_json_with_limits(
            &bytes,
            WireProtocolLimits {
                max_message_size: bytes.len(),
                max_sender_id_len: MAX_SENDER_ID_LEN,
            },
        )
        .unwrap();
        assert_eq!(accepted.sender, "agent-1");
    }

    #[test]
    fn from_json_honors_custom_sender_limit() {
        let envelope = WireEnvelope::new(1, "agent-long", WirePayload::Gap(sample_gap()));
        let bytes = envelope.to_json().unwrap();

        let err = WireEnvelope::from_json_with_limits(
            &bytes,
            WireProtocolLimits {
                max_message_size: MAX_MESSAGE_SIZE,
                max_sender_id_len: 5,
            },
        )
        .unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidSender { .. }));

        let accepted = WireEnvelope::from_json_with_limits(
            &bytes,
            WireProtocolLimits {
                max_message_size: MAX_MESSAGE_SIZE,
                max_sender_id_len: "agent-long".len(),
            },
        )
        .unwrap();
        assert_eq!(accepted.sender, "agent-long");
    }

    #[test]
    fn validate_sender_identity_uses_wire_protocol_rules() {
        assert!(validate_sender_identity("agent-1_ok.host").is_ok());

        let empty = validate_sender_identity("   ").unwrap_err();
        assert!(matches!(empty, WireProtocolError::InvalidSender { .. }));

        let separator = validate_sender_identity("agent:beta").unwrap_err();
        assert!(matches!(separator, WireProtocolError::InvalidSender { .. }));

        let over_limit = validate_sender_identity_with_limits(
            "agent-long",
            WireProtocolLimits {
                max_message_size: MAX_MESSAGE_SIZE,
                max_sender_id_len: 5,
            },
        )
        .unwrap_err();
        assert!(matches!(
            over_limit,
            WireProtocolError::InvalidSender { .. }
        ));
    }

    #[test]
    fn rejects_malformed_json() {
        let err = WireEnvelope::from_json(b"not json at all").unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
    }

    #[test]
    fn rejects_version_mismatch() {
        let mut envelope = WireEnvelope::new(1, "a", WirePayload::Gap(sample_gap()));
        envelope.version = 999;
        let bytes = envelope.to_json().unwrap();
        let err = WireEnvelope::from_json(&bytes).unwrap_err();
        assert!(
            matches!(
                err,
                WireProtocolError::VersionMismatch {
                    expected: 1,
                    got: 999
                }
            ),
            "expected VersionMismatch, got: {err}"
        );
    }

    #[test]
    fn empty_bytes_rejected() {
        let err = WireEnvelope::from_json(b"").unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
    }

    #[test]
    fn rejects_empty_sender_identity() {
        let mut envelope = WireEnvelope::new(1, "agent", WirePayload::Gap(sample_gap()));
        envelope.sender = "   ".to_string();
        let bytes = envelope.to_json().unwrap();
        let err = WireEnvelope::from_json(&bytes).unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidSender { .. }));
    }

    #[test]
    fn rejects_sender_identity_with_separator_characters() {
        let mut envelope = WireEnvelope::new(1, "agent", WirePayload::Gap(sample_gap()));
        envelope.sender = "agent:beta".to_string();
        let bytes = envelope.to_json().unwrap();
        let err = WireEnvelope::from_json(&bytes).unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidSender { .. }));
    }

    #[test]
    fn rejects_pane_delta_content_len_mismatch_with_nonempty_content() {
        let envelope = WireEnvelope::new(
            1,
            "agent",
            WirePayload::PaneDelta(PaneDelta {
                capture_uuid: None,
                pane_id: 1,
                seq: 1,
                content: "abc".to_string(),
                content_len: 99,
                captured_at_ms: 123,
            }),
        );
        let bytes = envelope.to_json().unwrap();
        let err = WireEnvelope::from_json(&bytes).unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
    }

    #[test]
    fn rejects_pane_delta_content_len_mismatch_with_empty_content() {
        let envelope = WireEnvelope::new(
            1,
            "agent",
            WirePayload::PaneDelta(PaneDelta {
                capture_uuid: None,
                pane_id: 1,
                seq: 1,
                content: String::new(),
                content_len: 1,
                captured_at_ms: 123,
            }),
        );
        let bytes = envelope.to_json().unwrap();
        let err = WireEnvelope::from_json(&bytes).unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
    }

    // --- Golden fixture: a known-good serialized message ---

    #[test]
    fn golden_detection_fixture() {
        let json = r#"{
            "version": 1,
            "seq": 42,
            "sender": "agent-alpha",
            "sent_at_ms": 1700000003000,
            "payload": {
                "type": "detection",
                "rule_id": "codex.usage.reached",
                "agent_type": "codex",
                "event_type": "usage.reached",
                "severity": "critical",
                "confidence": 1.0,
                "extracted": {"reset_time": "2:30 PM"},
                "matched_text": "You've hit your usage limit",
                "pane_id": 42,
                "pane_uuid": "abc-def-123",
                "detected_at_ms": 1700000003000
            }
        }"#;
        let envelope = WireEnvelope::from_json(json.as_bytes()).unwrap();
        assert_eq!(envelope.seq, 42);
        assert_eq!(envelope.sender, "agent-alpha");
        match &envelope.payload {
            WirePayload::Detection(d) => {
                assert_eq!(d.rule_id, "codex.usage.reached");
                assert_eq!(d.agent_type, AgentType::Codex);
                assert_eq!(d.severity, Severity::Critical);
                assert_eq!(d.confidence, 1.0);
                assert_eq!(d.extracted["reset_time"], "2:30 PM");
            }
            other => panic!("expected Detection, got: {other:?}"),
        }
    }

    #[test]
    fn golden_pane_delta_fixture() {
        let json = r#"{
            "version": 1,
            "seq": 100,
            "sender": "agent-beta",
            "sent_at_ms": 1700000001000,
            "payload": {
                "type": "pane_delta",
                "pane_id": 7,
                "seq": 55,
                "content": "Hello, world!",
                "content_len": 13,
                "captured_at_ms": 1700000001000
            }
        }"#;
        let envelope = WireEnvelope::from_json(json.as_bytes()).unwrap();
        match &envelope.payload {
            WirePayload::PaneDelta(d) => {
                assert_eq!(d.pane_id, 7);
                assert_eq!(d.seq, 55);
                assert_eq!(d.content, "Hello, world!");
            }
            other => panic!("expected PaneDelta, got: {other:?}"),
        }
    }

    #[test]
    fn golden_gap_fixture() {
        let json = r#"{
            "version": 1,
            "seq": 3,
            "sender": "agent-gamma",
            "sent_at_ms": 1700000002000,
            "payload": {
                "type": "gap",
                "pane_id": 42,
                "seq_before": 5,
                "seq_after": 10,
                "reason": "daemon_restart",
                "detected_at_ms": 1700000002000
            }
        }"#;
        let envelope = WireEnvelope::from_json(json.as_bytes()).unwrap();
        match &envelope.payload {
            WirePayload::Gap(g) => {
                assert_eq!(g.pane_id, 42);
                assert_eq!(g.seq_before, 5);
                assert_eq!(g.seq_after, 10);
                assert_eq!(g.reason, "daemon_restart");
            }
            other => panic!("expected Gap, got: {other:?}"),
        }
    }

    #[test]
    fn golden_panes_meta_fixture() {
        let json = r#"{
            "version": 1,
            "seq": 1,
            "sender": "aggregator",
            "sent_at_ms": 1700000004000,
            "payload": {
                "type": "panes_meta",
                "panes": [
                    {
                        "pane_id": 0,
                        "pane_uuid": null,
                        "domain": "local",
                        "title": "bash",
                        "cwd": "/home/user",
                        "rows": 24,
                        "cols": 80,
                        "observed": true,
                        "timestamp_ms": 1700000000000
                    }
                ],
                "timestamp_ms": 1700000004000
            }
        }"#;
        let envelope = WireEnvelope::from_json(json.as_bytes()).unwrap();
        match &envelope.payload {
            WirePayload::PanesMeta(pm) => {
                assert_eq!(pm.panes.len(), 1);
                assert_eq!(pm.panes[0].domain, "local");
            }
            other => panic!("expected PanesMeta, got: {other:?}"),
        }
    }

    // --- Forward compatibility: extra fields are ignored ---

    #[test]
    fn extra_fields_in_payload_ignored() {
        let json = r#"{
            "version": 1,
            "seq": 1,
            "sender": "test",
            "sent_at_ms": 0,
            "future_field": "should be ignored",
            "payload": {
                "type": "gap",
                "pane_id": 1,
                "seq_before": 0,
                "seq_after": 2,
                "reason": "test",
                "detected_at_ms": 0,
                "new_field": "also ignored"
            }
        }"#;
        let envelope = WireEnvelope::from_json(json.as_bytes()).unwrap();
        assert!(matches!(envelope.payload, WirePayload::Gap(_)));
    }

    // --- Agent streamer tests ---

    #[test]
    fn streamer_converts_segment_captured() {
        let mut streamer = AgentStreamer::new("test-agent");
        let event = Event::SegmentCaptured {
            pane_id: 1,
            seq: 42,
            content_len: 100,
        };
        let envelope = streamer.event_to_envelope(&event).unwrap();
        assert_eq!(envelope.seq, 1);
        assert_eq!(envelope.sender, "test-agent");
        match &envelope.payload {
            WirePayload::PaneDelta(d) => {
                assert_eq!(d.pane_id, 1);
                assert_eq!(d.seq, 42);
                assert_eq!(d.content, "");
                assert_eq!(d.content_len, 0);
            }
            other => panic!("expected PaneDelta, got: {other:?}"),
        }
    }

    #[test]
    fn streamer_emits_last_valid_sequence_but_never_reserved_max() {
        let mut streamer = AgentStreamer::new("test-agent");
        streamer.seq = u64::MAX - 2;
        streamer.messages_sent = 7;
        let event = Event::GapDetected {
            pane_id: 5,
            seq_before: 8,
            seq_after: 12,
            reason: "timeout".into(),
            detected_at_ms: 9876,
        };

        let envelope = streamer.event_to_envelope(&event).unwrap();
        assert_eq!(envelope.seq, u64::MAX - 1);
        assert_eq!(streamer.seq(), u64::MAX - 1);
        assert_eq!(streamer.messages_sent(), 8);
        assert!(WireEnvelope::from_json(&envelope.to_json().unwrap()).is_ok());

        let skipped = streamer.event_to_envelope(&event);
        assert!(skipped.is_none());
        assert_eq!(streamer.seq(), u64::MAX - 1);
        assert_eq!(streamer.messages_sent(), 8);
    }

    #[test]
    fn streamer_does_not_emit_when_sequence_already_exhausted() {
        let mut streamer = AgentStreamer::new("test-agent");
        streamer.seq = u64::MAX;
        streamer.messages_sent = u64::MAX;
        let event = Event::GapDetected {
            pane_id: 5,
            seq_before: 8,
            seq_after: 12,
            reason: "timeout".into(),
            detected_at_ms: 9876,
        };

        let envelope = streamer.event_to_envelope(&event);
        assert!(envelope.is_none());
        assert_eq!(streamer.seq(), u64::MAX);
        assert_eq!(streamer.messages_sent(), u64::MAX);
        assert_eq!(streamer.messages_filtered(), 0);
    }

    #[test]
    fn streamer_converts_gap_detected() {
        let mut streamer = AgentStreamer::new("test");
        let event = Event::GapDetected {
            pane_id: 5,
            seq_before: 8,
            seq_after: 12,
            reason: "timeout".into(),
            detected_at_ms: 9876,
        };
        let envelope = streamer.event_to_envelope(&event).unwrap();
        match &envelope.payload {
            WirePayload::Gap(g) => {
                assert_eq!(g.pane_id, 5);
                assert_eq!(g.seq_before, 8);
                assert_eq!(g.seq_after, 12);
                assert_eq!(g.reason, "timeout");
                assert_eq!(g.detected_at_ms, 9876);
            }
            other => panic!("expected Gap, got: {other:?}"),
        }
    }

    #[test]
    fn streamer_preserves_distinct_bounds_for_same_reason_gap_events() {
        let mut streamer = AgentStreamer::new("test");
        let first = Event::GapDetected {
            pane_id: 5,
            seq_before: 8,
            seq_after: 12,
            reason: "timeout".into(),
            detected_at_ms: 1111,
        };
        let second = Event::GapDetected {
            pane_id: 5,
            seq_before: 12,
            seq_after: 20,
            reason: "timeout".into(),
            detected_at_ms: 2222,
        };

        let first_env = streamer.event_to_envelope(&first).unwrap();
        let second_env = streamer.event_to_envelope(&second).unwrap();

        match (&first_env.payload, &second_env.payload) {
            (WirePayload::Gap(first_gap), WirePayload::Gap(second_gap)) => {
                assert_eq!((first_gap.seq_before, first_gap.seq_after), (8, 12));
                assert_eq!((second_gap.seq_before, second_gap.seq_after), (12, 20));
                assert_eq!(first_gap.reason, second_gap.reason);
                assert_ne!(first_gap.detected_at_ms, second_gap.detected_at_ms);
            }
            other => panic!("expected gap payloads, got {other:?}"),
        }
    }

    #[test]
    fn streamer_converts_pattern_detected() {
        use crate::patterns::Detection;

        let mut streamer = AgentStreamer::new("test");
        let event = Event::PatternDetected {
            pane_id: 3,
            pane_uuid: Some("uuid-123".into()),
            detection: Detection {
                rule_id: "codex.usage.reached".into(),
                agent_type: AgentType::Codex,
                event_type: "usage.reached".into(),
                severity: Severity::Critical,
                confidence: 1.0,
                extracted: serde_json::json!({"reset_time": "3 PM"}),
                matched_text: "limit reached".into(),
                span: (0, 13),
            },
            event_id: Some(99),
        };
        let envelope = streamer.event_to_envelope(&event).unwrap();
        match &envelope.payload {
            WirePayload::Detection(d) => {
                assert_eq!(d.rule_id, "codex.usage.reached");
                assert_eq!(d.pane_uuid, Some("uuid-123".into()));
            }
            other => panic!("expected Detection, got: {other:?}"),
        }
    }

    #[test]
    fn streamer_converts_pane_discovered() {
        let mut streamer = AgentStreamer::new("test");
        let event = Event::PaneDiscovered {
            pane_id: 10,
            domain: "SSH:prod".into(),
            title: "claude-code".into(),
        };
        let envelope = streamer.event_to_envelope(&event).unwrap();
        match &envelope.payload {
            WirePayload::PaneMeta(pm) => {
                assert_eq!(pm.pane_id, 10);
                assert_eq!(pm.domain, "SSH:prod");
                assert_eq!(pm.title, Some("claude-code".into()));
            }
            other => panic!("expected PaneMeta, got: {other:?}"),
        }
    }

    #[test]
    fn streamer_skips_workflow_events() {
        let mut streamer = AgentStreamer::new("test");
        let events = vec![
            Event::WorkflowStarted {
                workflow_id: "w1".into(),
                workflow_name: "test".into(),
                pane_id: 1,
            },
            Event::WorkflowStep {
                workflow_id: "w1".into(),
                step_name: "step1".into(),
                result: "ok".into(),
            },
            Event::WorkflowCompleted {
                workflow_id: "w1".into(),
                success: true,
                reason: None,
            },
            Event::PaneDisappeared { pane_id: 1 },
        ];
        for event in &events {
            assert!(
                streamer.event_to_envelope(event).is_none(),
                "workflow/pane-disappeared events should not produce wire messages"
            );
        }
        assert_eq!(streamer.messages_sent(), 0);
    }

    #[test]
    fn streamer_seq_increments() {
        let mut streamer = AgentStreamer::new("test");
        let events = [
            Event::SegmentCaptured {
                pane_id: 1,
                seq: 1,
                content_len: 10,
            },
            Event::GapDetected {
                pane_id: 1,
                seq_before: 4,
                seq_after: 5,
                reason: "test".into(),
                detected_at_ms: 1234,
            },
            Event::PaneDiscovered {
                pane_id: 2,
                domain: "local".into(),
                title: "bash".into(),
            },
        ];
        for (i, event) in events.iter().enumerate() {
            let env = streamer.event_to_envelope(event).unwrap();
            assert_eq!(env.seq, (i + 1) as u64);
        }
        assert_eq!(streamer.seq(), 3);
        assert_eq!(streamer.messages_sent(), 3);
    }

    // --- Connection state machine ---

    #[test]
    fn streamer_initial_state_disconnected() {
        let streamer = AgentStreamer::new("test");
        assert_eq!(streamer.state(), ConnectionState::Disconnected);
    }

    #[test]
    fn streamer_state_transitions() {
        let mut streamer = AgentStreamer::new("test");

        streamer.mark_connected();
        assert_eq!(streamer.state(), ConnectionState::Connected);

        let delay = streamer.mark_reconnecting();
        assert_eq!(
            streamer.state(),
            ConnectionState::Reconnecting { attempt: 0 }
        );
        assert_eq!(delay, 500); // initial_ms

        let delay = streamer.mark_reconnecting();
        assert_eq!(
            streamer.state(),
            ConnectionState::Reconnecting { attempt: 1 }
        );
        assert_eq!(delay, 1000); // 500 * 2.0

        streamer.mark_disconnected();
        assert_eq!(streamer.state(), ConnectionState::Disconnected);
    }

    #[test]
    fn streamer_reconnecting_attempt_saturates_at_u32_max() {
        let mut streamer = AgentStreamer::new("test");
        streamer.state = ConnectionState::Reconnecting { attempt: u32::MAX };

        let delay = streamer.mark_reconnecting();

        assert_eq!(
            streamer.state(),
            ConnectionState::Reconnecting { attempt: u32::MAX }
        );
        assert_eq!(delay, BackoffConfig::default().max_ms);
    }

    // --- Backoff tests ---

    #[test]
    fn backoff_exponential() {
        let cfg = BackoffConfig::default();
        assert_eq!(cfg.delay_ms(0), 500);
        assert_eq!(cfg.delay_ms(1), 1000);
        assert_eq!(cfg.delay_ms(2), 2000);
        assert_eq!(cfg.delay_ms(3), 4000);
        assert_eq!(cfg.delay_ms(4), 8000);
        assert_eq!(cfg.delay_ms(5), 16000);
    }

    #[test]
    fn backoff_capped_at_max() {
        let cfg = BackoffConfig {
            initial_ms: 1000,
            max_ms: 5000,
            multiplier: 3.0,
        };
        assert_eq!(cfg.delay_ms(0), 1000);
        assert_eq!(cfg.delay_ms(1), 3000);
        assert_eq!(cfg.delay_ms(2), 5000); // capped
        assert_eq!(cfg.delay_ms(10), 5000); // still capped
    }

    #[test]
    fn backoff_reconnect_resets_on_connect() {
        let mut streamer = AgentStreamer::new("test");

        // Reconnect several times
        streamer.mark_reconnecting(); // attempt 0
        streamer.mark_reconnecting(); // attempt 1
        streamer.mark_reconnecting(); // attempt 2

        // Then connect
        streamer.mark_connected();
        assert_eq!(streamer.state(), ConnectionState::Connected);

        // Next reconnect starts from attempt 0
        let delay = streamer.mark_reconnecting();
        assert_eq!(delay, 500); // back to initial
    }

    // --- Aggregator tests ---

    #[test]
    fn aggregator_accepts_valid_message() {
        let mut agg = Aggregator::new(10);
        let envelope = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        let bytes = envelope.to_json().unwrap();
        let result = agg.ingest(&bytes).unwrap();
        assert!(matches!(
            result,
            IngestResult::Accepted(WirePayload::Gap(_))
        ));
        assert_eq!(agg.total_accepted(), 1);
        assert_eq!(agg.agent_count(), 1);
    }

    #[test]
    fn aggregator_total_accepted_saturates() {
        let mut agg = Aggregator::new(10);
        agg.total_accepted = u64::MAX;

        let envelope = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        let result = agg.ingest_envelope(envelope).unwrap();

        assert!(matches!(
            result,
            IngestResult::Accepted(WirePayload::Gap(_))
        ));
        assert_eq!(agg.total_accepted(), u64::MAX);
    }

    #[test]
    fn aggregator_session_messages_received_saturates() {
        let mut agg = Aggregator::new(10);
        let initial = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(initial).unwrap(),
            IngestResult::Accepted(_)
        ));

        let session = agg.agents.get_mut("agent-1").expect("session exists");
        session.messages_received = u64::MAX;
        session.last_seq = 1;

        let next = WireEnvelope::new(2, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(next).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert_eq!(
            agg.agent_session_snapshot("agent-1")
                .expect("session exists")
                .messages_received,
            u64::MAX
        );
    }

    #[test]
    fn aggregator_duplicate_counter_saturates() {
        let mut agg = Aggregator::new(10);
        let initial = WireEnvelope::new(2, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(initial).unwrap(),
            IngestResult::Accepted(_)
        ));

        let session = agg.agents.get_mut("agent-1").expect("session exists");
        session.duplicates_skipped = u64::MAX;

        let duplicate = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(duplicate).unwrap(),
            IngestResult::Duplicate { .. }
        ));
        assert_eq!(
            agg.agent_session_snapshot("agent-1")
                .expect("session exists")
                .duplicates_skipped,
            u64::MAX
        );
    }

    #[test]
    fn aggregator_rollback_keeps_saturated_accepted_counter_sticky() {
        let mut agg = Aggregator::new(10);
        agg.total_accepted = u64::MAX;

        let envelope = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(envelope).unwrap(),
            IngestResult::Accepted(_)
        ));

        agg.rollback_accepted("agent-1", None);
        assert_eq!(agg.total_accepted(), u64::MAX);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_rejects_envelope_with_seq_u64_max() {
        // Validation must reject `seq == u64::MAX` at the wire boundary so it
        // never reaches the dedup path. Without this guard, a single envelope
        // with seq=u64::MAX as the first message would pin `last_seq` to MAX
        // and silently mark every subsequent envelope from that sender as a
        // duplicate.
        let mut agg = Aggregator::new(10);
        let envelope = WireEnvelope::new(u64::MAX, "agent-1", WirePayload::Gap(sample_gap()));
        let err = agg.ingest_envelope(envelope).unwrap_err();
        assert!(
            matches!(err, WireProtocolError::InvalidSequence { ref sender } if sender == "agent-1"),
            "expected InvalidSequence, got {err:?}"
        );
        // No agent session was created, no counter advanced.
        assert_eq!(agg.agent_count(), 0);
        assert_eq!(agg.total_accepted(), 0);
    }

    #[test]
    fn aggregator_rejects_seq_u64_max_after_legitimate_session() {
        // A valid first message followed by an attacker-spoofed seq=u64::MAX
        // must also be rejected — the dedup ceiling must not be reachable
        // through any path.
        let mut agg = Aggregator::new(10);
        let good = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(good).unwrap(),
            IngestResult::Accepted(_)
        ));
        let evil = WireEnvelope::new(u64::MAX, "agent-1", WirePayload::Gap(sample_gap()));
        let err = agg.ingest_envelope(evil).unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidSequence { .. }));

        // The legitimate session is intact and can accept the next envelope.
        let next = WireEnvelope::new(2, "agent-1", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(next).unwrap(),
            IngestResult::Accepted(_)
        ));
    }

    #[test]
    fn aggregator_dedup_by_seq() {
        let mut agg = Aggregator::new(10);
        let e1 = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        let e2 = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap())); // same seq
        let e3 = WireEnvelope::new(2, "agent-1", WirePayload::Gap(sample_gap())); // new seq

        assert!(matches!(
            agg.ingest_envelope(e1).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert!(matches!(
            agg.ingest_envelope(e2).unwrap(),
            IngestResult::Duplicate { .. }
        ));
        assert!(matches!(
            agg.ingest_envelope(e3).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert_eq!(agg.total_accepted(), 2);
    }

    #[test]
    fn aggregator_tracks_multiple_agents() {
        let mut agg = Aggregator::new(10);
        let e1 = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let e2 = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        let e3 = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));

        agg.ingest_envelope(e1).unwrap();
        agg.ingest_envelope(e2).unwrap();
        agg.ingest_envelope(e3).unwrap();

        assert_eq!(agg.agent_count(), 2);
        assert_eq!(agg.agent_last_seq("agent-a"), Some(2));
        assert_eq!(agg.agent_last_seq("agent-b"), Some(1));
        assert_eq!(agg.agent_last_seq("unknown"), None);
    }

    #[test]
    fn aggregator_remove_agent_frees_capacity_for_new_sender() {
        let mut agg = Aggregator::new(1);
        let first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));

        assert!(matches!(
            agg.ingest_envelope(first).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert!(agg.remove_agent("agent-a"));
        assert!(!agg.remove_agent("missing"));
        assert_eq!(agg.agent_count(), 0);
        assert_eq!(agg.agent_last_seq("agent-a"), None);
        assert!(matches!(
            agg.ingest_envelope(second).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert_eq!(agg.agent_last_seq("agent-b"), Some(1));
    }

    #[test]
    fn aggregator_rejects_malformed_input() {
        let mut agg = Aggregator::new(10);
        let result = agg.ingest(b"not json");
        assert!(result.is_err());
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_rejects_oversized_input() {
        let mut agg = Aggregator::new(10);
        let huge = vec![b'{'; MAX_MESSAGE_SIZE + 1];
        let result = agg.ingest(&huge);
        assert!(matches!(
            result,
            Err(WireProtocolError::MessageTooLarge { .. })
        ));
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_ingest_honors_custom_message_limit() {
        let envelope = WireEnvelope::new(1, "agent-1", WirePayload::Gap(sample_gap()));
        let bytes = envelope.to_json().unwrap();
        let mut agg = Aggregator::with_limits(
            10,
            WireProtocolLimits {
                max_message_size: bytes.len().saturating_sub(1),
                max_sender_id_len: MAX_SENDER_ID_LEN,
            },
        );

        let err = agg.ingest(&bytes).unwrap_err();
        assert!(matches!(err, WireProtocolError::MessageTooLarge { .. }));
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_ingest_envelope_honors_custom_sender_limit() {
        let envelope = WireEnvelope::new(1, "agent-long", WirePayload::Gap(sample_gap()));
        let mut agg = Aggregator::with_limits(
            10,
            WireProtocolLimits {
                max_message_size: MAX_MESSAGE_SIZE,
                max_sender_id_len: 5,
            },
        );

        let err = agg.ingest_envelope(envelope).unwrap_err();
        assert!(matches!(err, WireProtocolError::InvalidSender { .. }));
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_rejected_counter_tracks_multiple_failures() {
        let mut agg = Aggregator::new(10);

        assert!(agg.ingest(b"not json").is_err());
        let huge = vec![b'{'; MAX_MESSAGE_SIZE + 1];
        assert!(matches!(
            agg.ingest(&huge),
            Err(WireProtocolError::MessageTooLarge { .. })
        ));

        assert_eq!(
            agg.total_rejected(),
            2,
            "total_rejected should accumulate malformed/oversize failures"
        );
        assert_eq!(
            agg.total_accepted(),
            0,
            "rejected inputs must not inflate accepted counters"
        );
    }

    #[test]
    fn aggregator_rejects_invalid_sender_identity_and_tracks_rejections() {
        let mut agg = Aggregator::new(10);
        let envelope = WireEnvelope::new(1, "agent:invalid", WirePayload::Gap(sample_gap()));
        let err = agg
            .ingest_envelope(envelope)
            .expect_err("invalid sender identity should be rejected");
        assert!(matches!(err, WireProtocolError::InvalidSender { .. }));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_pane_delta_content_len_mismatch() {
        let mut agg = Aggregator::new(10);
        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::PaneDelta(PaneDelta {
                capture_uuid: None,
                pane_id: 7,
                seq: 3,
                content: String::new(),
                content_len: 5,
                captured_at_ms: 123,
            }),
        );
        let err = agg
            .ingest_envelope(envelope)
            .expect_err("decoded envelope path must enforce PaneDelta invariants");
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_gap_notice_with_decreasing_bounds() {
        let mut agg = Aggregator::new(10);
        // ft-5yi36: equal bounds are now a valid leading gap, so only a strictly
        // decreasing pair (seq_after < seq_before) is still a protocol violation.
        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::Gap(GapNotice {
                pane_id: 7,
                seq_before: 9,
                seq_after: 8,
                reason: "invalid-gap".to_string(),
                detected_at_ms: 123,
            }),
        );
        let err = agg
            .ingest_envelope(envelope)
            .expect_err("decoded envelope path must enforce GapNotice invariants");
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
    }

    #[test]
    fn aggregator_accepts_gap_notice_with_equal_bounds_as_leading_gap() {
        let mut agg = Aggregator::new(10);
        // ft-5yi36: a leading gap (content missing before seq 0, nothing before
        // it) is carried as `seq_before == seq_after` and must be accepted.
        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::Gap(GapNotice {
                pane_id: 7,
                seq_before: 0,
                seq_after: 0,
                reason: "overlap_not_found".to_string(),
                detected_at_ms: 123,
            }),
        );
        assert!(matches!(
            agg.ingest_envelope(envelope)
                .expect("a leading gap with equal bounds is a valid wire gap"),
            IngestResult::Accepted(WirePayload::Gap(_))
        ));
        assert_eq!(agg.total_accepted(), 1);
        assert_eq!(agg.total_rejected(), 0);
    }

    #[test]
    fn aggregator_accepts_gap_notice_at_durable_sequence_maximum() {
        let mut agg = Aggregator::new(10);
        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::Gap(GapNotice {
                pane_id: 7,
                seq_before: MAX_DURABLE_SEQUENCE - 1,
                seq_after: MAX_DURABLE_SEQUENCE,
                reason: "durable-boundary".to_string(),
                detected_at_ms: 123,
            }),
        );

        assert!(matches!(
            agg.ingest_envelope(envelope)
                .expect("i64::MAX must remain a valid durable gap boundary"),
            IngestResult::Accepted(WirePayload::Gap(_))
        ));
        assert_eq!(agg.total_accepted(), 1);
        assert_eq!(agg.total_rejected(), 0);
    }

    #[test]
    fn aggregator_rejects_gap_notice_outside_durable_sequence_range() {
        let mut agg = Aggregator::new(10);
        let above_durable_max = MAX_DURABLE_SEQUENCE + 1;
        for (seq_before, seq_after) in [
            (MAX_DURABLE_SEQUENCE, above_durable_max),
            (MAX_DURABLE_SEQUENCE, u64::MAX),
            (above_durable_max, above_durable_max + 1),
            (u64::MAX, u64::MAX),
        ] {
            let envelope = WireEnvelope::new(
                1,
                "agent-valid",
                WirePayload::Gap(GapNotice {
                    pane_id: 7,
                    seq_before,
                    seq_after,
                    reason: "out-of-durable-range".to_string(),
                    detected_at_ms: 123,
                }),
            );
            let err = agg
                .ingest_envelope(envelope)
                .expect_err("out-of-range durable gap bounds must be rejected");
            assert!(matches!(err, WireProtocolError::InvalidJson(_)));
            assert!(
                err.to_string().contains("durable signed 64-bit"),
                "range rejection must precede ordering validation: {err}"
            );
        }

        assert_eq!(agg.total_rejected(), 4);
        assert_eq!(agg.total_accepted(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_detection_notice_with_invalid_confidence() {
        let mut agg = Aggregator::new(10);
        for (idx, confidence) in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -f64::EPSILON,
            1.0 + f64::EPSILON,
        ]
        .into_iter()
        .enumerate()
        {
            let mut detection = sample_detection();
            detection.confidence = confidence;
            let envelope = WireEnvelope::new(
                idx as u64 + 1,
                "agent-valid",
                WirePayload::Detection(detection),
            );

            let err = agg
                .ingest_envelope(envelope)
                .expect_err("decoded envelope path must reject invalid detection confidence");
            assert!(
                matches!(err, WireProtocolError::InvalidJson(_)),
                "expected InvalidJson for confidence {confidence:?}, got {err:?}"
            );
        }

        assert_eq!(agg.total_rejected(), 5);
        assert_eq!(agg.total_accepted(), 0);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_detection_notice_malformed_ids() {
        for (idx, mutate) in [
            (|detection: &mut DetectionNotice| detection.rule_id.clear())
                as fn(&mut DetectionNotice),
            |detection| detection.rule_id = "codex..usage".to_string(),
            |detection| detection.rule_id = "codex usage".to_string(),
            |detection| detection.event_type = " \t ".to_string(),
            |detection| detection.event_type = "usage..reached".to_string(),
            |detection| detection.event_type = "usage reached".to_string(),
        ]
        .into_iter()
        .enumerate()
        {
            let mut agg = Aggregator::new(10);
            let mut detection = sample_detection();
            mutate(&mut detection);
            let envelope = WireEnvelope::new(
                idx as u64 + 1,
                "agent-valid",
                WirePayload::Detection(detection),
            );

            let err = agg
                .ingest_envelope(envelope)
                .expect_err("decoded detection metadata must reject malformed ids");
            assert!(matches!(err, WireProtocolError::InvalidJson(_)));
            assert_eq!(agg.total_rejected(), 1);
            assert_eq!(agg.total_accepted(), 0);
            assert_eq!(agg.agent_count(), 0);
        }
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_blank_pane_meta_domains() {
        let standalone = {
            let mut pane = sample_pane_meta();
            pane.domain.clear();
            WirePayload::PaneMeta(pane)
        };
        let snapshot = {
            let mut pane = sample_pane_meta();
            pane.domain = " \t ".to_string();
            WirePayload::PanesMeta(PanesMeta {
                panes: vec![pane],
                timestamp_ms: 1_700_000_004_003,
            })
        };

        for (label, payload) in [("standalone", standalone), ("snapshot", snapshot)] {
            let mut agg = Aggregator::new(10);
            let envelope = WireEnvelope::new(1, "agent-valid", payload);

            let Err(err) = agg.ingest_envelope(envelope) else {
                panic!("decoded {label} pane metadata must reject blank domains");
            };
            assert!(matches!(err, WireProtocolError::InvalidJson(_)));
            assert_eq!(agg.total_rejected(), 1);
            assert_eq!(agg.total_accepted(), 0);
            assert_eq!(agg.agent_count(), 0);
        }
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_blank_pane_meta_uuids() {
        let standalone = {
            let mut pane = sample_pane_meta();
            pane.pane_uuid = Some(String::new());
            WirePayload::PaneMeta(pane)
        };
        let snapshot = {
            let mut pane = sample_pane_meta();
            pane.pane_uuid = Some(" \t ".to_string());
            WirePayload::PanesMeta(PanesMeta {
                panes: vec![pane],
                timestamp_ms: 1_700_000_004_004,
            })
        };

        for (label, payload) in [("standalone", standalone), ("snapshot", snapshot)] {
            let mut agg = Aggregator::new(10);
            let envelope = WireEnvelope::new(1, "agent-valid", payload);

            let Err(err) = agg.ingest_envelope(envelope) else {
                panic!("decoded {label} pane metadata must reject blank pane UUIDs");
            };
            assert!(matches!(err, WireProtocolError::InvalidJson(_)));
            assert_eq!(agg.total_rejected(), 1);
            assert_eq!(agg.total_accepted(), 0);
            assert_eq!(agg.agent_count(), 0);
        }
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_blank_detection_notice_uuids() {
        for (idx, pane_uuid) in [String::new(), " \t ".to_string()].into_iter().enumerate() {
            let mut agg = Aggregator::new(10);
            let mut detection = sample_detection();
            detection.pane_uuid = Some(pane_uuid);
            let envelope = WireEnvelope::new(
                idx as u64 + 1,
                "agent-valid",
                WirePayload::Detection(detection),
            );

            let err = agg
                .ingest_envelope(envelope)
                .expect_err("decoded detection metadata must reject blank pane UUIDs");
            assert!(matches!(err, WireProtocolError::InvalidJson(_)));
            assert_eq!(agg.total_rejected(), 1);
            assert_eq!(agg.total_accepted(), 0);
            assert_eq!(agg.agent_count(), 0);
        }
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_panes_meta_duplicate_route_keys() {
        let mut agg = Aggregator::new(10);
        let mut duplicate = sample_pane_meta();
        duplicate.pane_uuid = Some("duplicate-pane-uuid".to_string());
        duplicate.title = Some("duplicate route".to_string());

        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::PanesMeta(PanesMeta {
                panes: vec![sample_pane_meta(), duplicate],
                timestamp_ms: 1_700_000_004_001,
            }),
        );

        let err = agg
            .ingest_envelope(envelope)
            .expect_err("decoded panes snapshot must reject duplicate route keys");
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_panes_meta_duplicate_trimmed_route_keys() {
        let mut agg = Aggregator::new(10);
        let mut original = sample_pane_meta();
        original.pane_uuid = Some("route-original-uuid".to_string());

        let mut duplicate = sample_pane_meta();
        duplicate.domain = " local\t".to_string();
        duplicate.pane_uuid = Some("route-duplicate-uuid".to_string());
        duplicate.title = Some("duplicate trimmed route".to_string());

        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::PanesMeta(PanesMeta {
                panes: vec![original, duplicate],
                timestamp_ms: 1_700_000_004_006,
            }),
        );

        let err = agg
            .ingest_envelope(envelope)
            .expect_err("decoded panes snapshot must reject duplicate trimmed route keys");
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_panes_meta_duplicate_pane_uuids() {
        let mut agg = Aggregator::new(10);
        let mut duplicate = sample_pane_meta();
        duplicate.pane_id = 43;
        duplicate.domain = "ssh:prod".to_string();
        duplicate.title = Some("duplicate uuid".to_string());

        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::PanesMeta(PanesMeta {
                panes: vec![sample_pane_meta(), duplicate],
                timestamp_ms: 1_700_000_004_002,
            }),
        );

        let err = agg
            .ingest_envelope(envelope)
            .expect_err("decoded panes snapshot must reject duplicate pane UUIDs");
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_ingest_envelope_rejects_panes_meta_duplicate_trimmed_pane_uuids() {
        let mut agg = Aggregator::new(10);
        let mut original = sample_pane_meta();
        original.pane_uuid = Some("shared-pane-uuid".to_string());

        let mut duplicate = sample_pane_meta();
        duplicate.pane_id = 43;
        duplicate.domain = "ssh:prod".to_string();
        duplicate.pane_uuid = Some("  shared-pane-uuid\t".to_string());

        let envelope = WireEnvelope::new(
            1,
            "agent-valid",
            WirePayload::PanesMeta(PanesMeta {
                panes: vec![original, duplicate],
                timestamp_ms: 1_700_000_004_005,
            }),
        );

        let err = agg
            .ingest_envelope(envelope)
            .expect_err("decoded panes snapshot must reject normalized duplicate pane UUIDs");
        assert!(matches!(err, WireProtocolError::InvalidJson(_)));
        assert_eq!(agg.total_rejected(), 1);
        assert_eq!(agg.total_accepted(), 0);
        assert_eq!(agg.agent_count(), 0);
    }

    #[test]
    fn aggregator_end_to_end_with_streamer() {
        let mut streamer = AgentStreamer::new("remote-agent");
        let mut agg = Aggregator::new(10);

        // Simulate: streamer produces events, aggregator consumes them
        let events = vec![
            Event::PaneDiscovered {
                pane_id: 1,
                domain: "SSH:prod".into(),
                title: "codex".into(),
            },
            Event::SegmentCaptured {
                pane_id: 1,
                seq: 1,
                content_len: 50,
            },
            Event::GapDetected {
                pane_id: 1,
                seq_before: 6,
                seq_after: 7,
                reason: "restart".into(),
                detected_at_ms: 4321,
            },
        ];

        for event in &events {
            if let Some(mut envelope) = streamer.event_to_envelope(event) {
                if let WirePayload::PaneDelta(delta) = &mut envelope.payload {
                    delta.content = "streamed segment".to_string();
                    delta.content_len = delta.content.len();
                }
                let bytes = envelope.to_json().unwrap();
                let result = agg.ingest(&bytes).unwrap();
                assert!(matches!(result, IngestResult::Accepted(_)));
            }
        }

        assert_eq!(agg.total_accepted(), 3);
        assert_eq!(agg.agent_last_seq("remote-agent"), Some(3));
    }

    #[test]
    fn aggregator_old_seq_skipped() {
        let mut agg = Aggregator::new(10);
        // Receive seq 5 first
        let e1 = WireEnvelope::new(5, "agent", WirePayload::Gap(sample_gap()));
        agg.ingest_envelope(e1).unwrap();

        // Then receive seq 3 (out-of-order/old) - should be skipped
        let e2 = WireEnvelope::new(3, "agent", WirePayload::Gap(sample_gap()));
        let result = agg.ingest_envelope(e2).unwrap();
        assert!(matches!(result, IngestResult::Duplicate { .. }));

        // seq 6 accepted
        let e3 = WireEnvelope::new(6, "agent", WirePayload::Gap(sample_gap()));
        let result = agg.ingest_envelope(e3).unwrap();
        assert!(matches!(result, IngestResult::Accepted(_)));
    }

    #[test]
    fn aggregator_rejects_new_sender_over_capacity() {
        let mut agg = Aggregator::new(1);

        let first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(first).unwrap(),
            IngestResult::Accepted(_)
        ));

        let second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        let err = agg
            .ingest_envelope(second)
            .expect_err("new sender over capacity");
        assert!(matches!(
            err,
            WireProtocolError::TooManyAgents { max: 1, sender: _ }
        ));
        assert_eq!(agg.agent_count(), 1);
        assert_eq!(agg.total_accepted(), 1);
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_accepts_existing_sender_at_capacity() {
        let mut agg = Aggregator::new(1);

        let e1 = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let e2 = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope(e1).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert!(matches!(
            agg.ingest_envelope(e2).unwrap(),
            IngestResult::Accepted(_)
        ));

        assert_eq!(agg.agent_count(), 1);
        assert_eq!(agg.total_accepted(), 2);
        assert_eq!(agg.total_rejected(), 0);
    }

    #[test]
    fn aggregator_ingest_raw_rejects_new_sender_over_capacity() {
        let mut agg = Aggregator::new(1);

        let first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let first_bytes = first.to_json().expect("serialize");
        assert!(matches!(
            agg.ingest(&first_bytes).unwrap(),
            IngestResult::Accepted(_)
        ));

        let second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        let second_bytes = second.to_json().expect("serialize");
        let err = agg
            .ingest(&second_bytes)
            .expect_err("second sender should be rejected at capacity");
        assert!(matches!(
            err,
            WireProtocolError::TooManyAgents { max: 1, sender: _ }
        ));
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_prunes_stale_agents_before_capacity_reject() {
        let mut agg = Aggregator::with_stale_after(1, 50);

        let mut first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        first.sent_at_ms = 50_000;
        assert!(matches!(
            agg.ingest_envelope_at(first, 100).unwrap(),
            IngestResult::Accepted(_)
        ));

        let mut second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        second.sent_at_ms = 50_001;
        assert!(matches!(
            agg.ingest_envelope_at(second, 200).unwrap(),
            IngestResult::Accepted(_)
        ));

        assert_eq!(agg.agent_count(), 1);
        assert_eq!(agg.agent_last_seq("agent-a"), None);
        assert_eq!(agg.agent_last_seq("agent-b"), Some(1));
        assert_eq!(agg.total_rejected(), 0);
    }

    #[test]
    fn aggregator_retains_recent_agents_under_stale_threshold() {
        let mut agg = Aggregator::with_stale_after(1, 200);

        let mut first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        first.sent_at_ms = 50_000;
        assert!(matches!(
            agg.ingest_envelope_at(first, 100).unwrap(),
            IngestResult::Accepted(_)
        ));

        let mut second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        second.sent_at_ms = 1;
        let err = agg
            .ingest_envelope_at(second, 250)
            .expect_err("recent sender should still count against capacity");
        assert!(matches!(
            err,
            WireProtocolError::TooManyAgents { max: 1, sender: _ }
        ));
        assert_eq!(agg.agent_count(), 1);
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_duplicate_refreshes_last_seen_for_stale_pruning() {
        let mut agg = Aggregator::with_stale_after(1, 50);

        let mut first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        first.sent_at_ms = 100;
        assert!(matches!(
            agg.ingest_envelope_at(first, 100).unwrap(),
            IngestResult::Accepted(_)
        ));

        let mut duplicate = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        duplicate.sent_at_ms = 1;
        assert!(matches!(
            agg.ingest_envelope_at(duplicate, 130).unwrap(),
            IngestResult::Duplicate { .. }
        ));

        let mut second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        second.sent_at_ms = 10_000;
        let err = agg
            .ingest_envelope_at(second, 160)
            .expect_err("duplicate should refresh last_seen so sender-a is not stale yet");
        assert!(matches!(
            err,
            WireProtocolError::TooManyAgents { max: 1, sender: _ }
        ));
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));
        assert_eq!(agg.agent_last_seq("agent-b"), None);
        assert_eq!(agg.total_rejected(), 1);
    }

    #[test]
    fn aggregator_stale_existing_sender_reset_is_not_trapped_by_old_dedup_state() {
        let mut agg = Aggregator::with_stale_after(2, 50);

        let first = WireEnvelope::new(5, "agent-a", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope_at(first, 100).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert_eq!(agg.agent_last_seq("agent-a"), Some(5));

        let restarted = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope_at(restarted, 200).unwrap(),
            IngestResult::Accepted(_)
        ));
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));

        let snapshot = agg
            .agent_session_snapshot("agent-a")
            .expect("session recreated");
        assert_eq!(snapshot.messages_received, 1);
        assert_eq!(snapshot.duplicates_skipped, 0);
        assert_eq!(snapshot.last_seen_ms, 200);
        assert_eq!(agg.total_accepted(), 2);
        assert_eq!(agg.total_rejected(), 0);

        let duplicate_after_restart =
            WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope_at(duplicate_after_restart, 210)
                .unwrap(),
            IngestResult::Duplicate { .. }
        ));
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));
    }

    #[test]
    fn aggregator_accepted_envelope_does_not_regress_last_seen_for_stale_pruning() {
        let mut agg = Aggregator::with_stale_after(1, 50);

        let mut first = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        first.sent_at_ms = 100;
        assert!(matches!(
            agg.ingest_envelope_at(first, 100).unwrap(),
            IngestResult::Accepted(_)
        ));

        // Simulate sender clock regression on a new accepted sequence.
        let mut regressed = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        regressed.sent_at_ms = 90;
        assert!(matches!(
            agg.ingest_envelope_at(regressed, 140).unwrap(),
            IngestResult::Accepted(_)
        ));

        let mut second = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        second.sent_at_ms = 1_000;
        let err = agg
            .ingest_envelope_at(second, 180)
            .expect_err("accepted seq with regressed timestamp must not make sender-a look stale");
        assert!(matches!(
            err,
            WireProtocolError::TooManyAgents { max: 1, sender: _ }
        ));
        assert_eq!(agg.agent_last_seq("agent-a"), Some(2));
        assert_eq!(agg.agent_last_seq("agent-b"), None);
        assert_eq!(agg.total_rejected(), 1);
    }

    // ── Batch: DarkBadger wa-1u90p.7.1 ──────────────────────

    // ── ConnectionState coverage ────────────────────────────

    #[test]
    fn connection_state_debug_clone_copy() {
        let s = ConnectionState::Connected;
        let dbg = format!("{:?}", s);
        assert!(dbg.contains("Connected"));
        let copied = s; // Copy
        let cloned = s; // Clone
        assert_eq!(copied, cloned);
    }

    #[test]
    fn connection_state_serde_roundtrip_all() {
        let states = [
            ConnectionState::Disconnected,
            ConnectionState::Connecting,
            ConnectionState::Connected,
            ConnectionState::Reconnecting { attempt: 3 },
        ];
        for state in &states {
            let json = serde_json::to_string(state).unwrap();
            let back: ConnectionState = serde_json::from_str(&json).unwrap();
            assert_eq!(*state, back);
        }
    }

    #[test]
    fn connection_state_equality() {
        assert_eq!(ConnectionState::Disconnected, ConnectionState::Disconnected);
        assert_ne!(ConnectionState::Connected, ConnectionState::Disconnected);
        assert_eq!(
            ConnectionState::Reconnecting { attempt: 2 },
            ConnectionState::Reconnecting { attempt: 2 }
        );
        assert_ne!(
            ConnectionState::Reconnecting { attempt: 1 },
            ConnectionState::Reconnecting { attempt: 2 }
        );
    }

    // ── BackoffConfig coverage ──────────────────────────────

    #[test]
    fn backoff_default_values() {
        let b = BackoffConfig::default();
        assert_eq!(b.initial_ms, 500);
        assert_eq!(b.max_ms, 30_000);
        assert!((b.multiplier - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn backoff_debug_clone() {
        let b = BackoffConfig::default();
        let dbg = format!("{:?}", b);
        assert!(dbg.contains("BackoffConfig"));
        let b2 = b.clone();
        assert_eq!(b2.initial_ms, 500);
    }

    #[test]
    fn backoff_delay_attempt_zero() {
        let b = BackoffConfig::default();
        assert_eq!(b.delay_ms(0), 500);
    }

    #[test]
    fn backoff_delay_caps_large_attempts_without_i32_wrap() {
        let b = BackoffConfig::default();
        assert_eq!(b.delay_ms(u32::MAX), b.max_ms);
    }

    #[test]
    fn backoff_delay_invalid_config_fails_slow_instead_of_hot_loop() {
        let zero_initial = BackoffConfig {
            initial_ms: 0,
            max_ms: 30_000,
            multiplier: 2.0,
        };
        assert_eq!(zero_initial.delay_ms(1), 30_000);

        let zero_multiplier = BackoffConfig {
            initial_ms: 500,
            max_ms: 30_000,
            multiplier: 0.0,
        };
        assert_eq!(zero_multiplier.delay_ms(1), 30_000);
    }

    // ── WireProtocolError coverage ──────────────────────────

    #[test]
    fn wire_error_debug_format() {
        let err = WireProtocolError::MessageTooLarge {
            size: 2_000_000,
            max: MAX_MESSAGE_SIZE,
        };
        let dbg = format!("{:?}", err);
        assert!(dbg.contains("MessageTooLarge"));
    }

    #[test]
    fn wire_error_display_all_variants() {
        let e1 = WireProtocolError::MessageTooLarge {
            size: 999,
            max: 100,
        };
        let d1 = format!("{}", e1);
        assert!(d1.contains("too large"));

        let e2 = WireProtocolError::VersionMismatch {
            expected: 1,
            got: 2,
        };
        let d2 = format!("{}", e2);
        assert!(d2.contains("mismatch"));

        let e3 = WireProtocolError::TooManyAgents {
            max: 5,
            sender: "x".to_string(),
        };
        let d3 = format!("{}", e3);
        assert!(d3.contains("capacity"));
    }

    // ── IngestResult coverage ───────────────────────────────

    #[test]
    fn ingest_result_debug_clone() {
        let r = IngestResult::Duplicate {
            sender: "agent-x".to_string(),
            seq: 42,
        };
        let dbg = format!("{:?}", r);
        assert!(dbg.contains("Duplicate"));
        let r2 = r.clone();
        assert_eq!(r, r2);
    }

    #[test]
    fn ingest_result_accepted_partial_eq() {
        let r1 = IngestResult::Accepted(WirePayload::Gap(sample_gap()));
        let r2 = IngestResult::Accepted(WirePayload::Gap(sample_gap()));
        assert_eq!(r1, r2);
    }

    // ── WireEnvelope coverage ───────────────────────────────

    #[test]
    fn envelope_debug_clone() {
        let e = WireEnvelope::new(1, "agent", WirePayload::Gap(sample_gap()));
        let dbg = format!("{:?}", e);
        assert!(dbg.contains("WireEnvelope"));
        let e2 = e.clone();
        assert_eq!(e, e2);
    }

    // ── AgentStreamer coverage ───────────────────────────────

    #[test]
    fn streamer_counters_initially_zero() {
        let s = AgentStreamer::new("test");
        assert_eq!(s.messages_filtered(), 0);
        assert_eq!(s.messages_sent(), 0);
    }

    #[test]
    fn streamer_increments_messages_filtered_on_local_only_events() {
        // Local-only events (workflows, user-vars, pane-disappearance)
        // do not produce wire envelopes. They must still be counted in
        // `messages_filtered` so operators can distinguish "event class
        // is being filtered as designed" from "event class went missing
        // entirely". Before this wiring, all 11 main.rs telemetry sites
        // logged `messages_filtered=0` regardless of activity, hiding
        // both filter health and the actual filter rate.
        let mut s = AgentStreamer::new("test");

        let workflow_started = Event::WorkflowStarted {
            workflow_id: "wf-1".into(),
            workflow_name: "test".into(),
            pane_id: 1,
        };
        let user_var = Event::UserVarReceived {
            pane_id: 2,
            name: "FOO".into(),
            payload: crate::events::UserVarPayload {
                value: "bar".into(),
                event_type: None,
                event_data: None,
            },
        };
        let pane_disappeared = Event::PaneDisappeared { pane_id: 3 };

        assert!(s.event_to_envelope(&workflow_started).is_none());
        assert!(s.event_to_envelope(&user_var).is_none());
        assert!(s.event_to_envelope(&pane_disappeared).is_none());

        assert_eq!(s.messages_filtered(), 3);
        // No envelopes were produced, so messages_sent / seq stay put.
        assert_eq!(s.messages_sent(), 0);
        assert_eq!(s.seq(), 0);

        // A streamable event still increments messages_sent and not
        // messages_filtered.
        let gap = Event::GapDetected {
            pane_id: 1,
            seq_before: 1,
            seq_after: 2,
            reason: "test".into(),
            detected_at_ms: 100,
        };
        assert!(s.event_to_envelope(&gap).is_some());
        assert_eq!(s.messages_sent(), 1);
        assert_eq!(s.messages_filtered(), 3);
    }

    #[test]
    fn streamer_messages_filtered_saturates() {
        let mut s = AgentStreamer::new("test");
        s.messages_filtered = u64::MAX;
        let workflow = Event::WorkflowStarted {
            workflow_id: "wf-1".into(),
            workflow_name: "test".into(),
            pane_id: 1,
        };
        assert!(s.event_to_envelope(&workflow).is_none());
        assert_eq!(s.messages_filtered(), u64::MAX);
    }

    #[test]
    fn streamer_seq_exhausted_increments_dedicated_counter_not_messages_filtered() {
        // The streamer guard at `event_to_envelope` returns `None` when
        // seq has reached the reserved u64::MAX sentinel. Before the
        // dedicated counter, that path silently returned None without
        // touching messages_sent or messages_filtered — operators saw
        // both counters go quiet for an event class that was actually
        // still flowing through. This test pins the new counter so
        // saturation is observable.
        let mut s = AgentStreamer::new("test");
        // Pre-saturate seq one short of u64::MAX so the next streamable
        // event lands in the saturation arm. We can't actually pump
        // 18 quintillion events through; the guard fires at >= MAX-1.
        s.seq = u64::MAX - 1;

        let gap = Event::GapDetected {
            pane_id: 1,
            seq_before: 1,
            seq_after: 2,
            reason: "test".into(),
            detected_at_ms: 100,
        };
        assert!(s.event_to_envelope(&gap).is_none());

        assert_eq!(s.messages_seq_exhausted(), 1);
        // Saturation is NOT a "filter" event — keep the two semantics
        // separated so operator dashboards can tell them apart.
        assert_eq!(s.messages_filtered(), 0);
        // No envelope produced, so messages_sent doesn't advance, and
        // seq stays at MAX-1 (we did not increment it).
        assert_eq!(s.messages_sent(), 0);
        assert_eq!(s.seq(), u64::MAX - 1);

        // Subsequent saturated calls keep counting (they did not
        // produce envelopes either), and the counter saturates at
        // u64::MAX rather than wrapping.
        for _ in 0..3 {
            assert!(s.event_to_envelope(&gap).is_none());
        }
        assert_eq!(s.messages_seq_exhausted(), 4);

        // Local-only events on a saturated streamer are still filtered,
        // not double-counted as exhausted.
        let workflow = Event::WorkflowStarted {
            workflow_id: "wf-1".into(),
            workflow_name: "test".into(),
            pane_id: 1,
        };
        assert!(s.event_to_envelope(&workflow).is_none());
        assert_eq!(s.messages_filtered(), 1);
        assert_eq!(s.messages_seq_exhausted(), 4);
    }

    #[test]
    fn streamer_messages_seq_exhausted_saturates() {
        let mut s = AgentStreamer::new("test");
        s.seq = u64::MAX - 1;
        s.messages_seq_exhausted = u64::MAX;
        let gap = Event::GapDetected {
            pane_id: 1,
            seq_before: 1,
            seq_after: 2,
            reason: "test".into(),
            detected_at_ms: 100,
        };
        assert!(s.event_to_envelope(&gap).is_none());
        assert_eq!(s.messages_seq_exhausted(), u64::MAX);
    }

    #[test]
    fn streamer_with_backoff_custom() {
        let backoff = BackoffConfig {
            initial_ms: 100,
            max_ms: 5_000,
            multiplier: 1.5,
        };
        let s = AgentStreamer::with_backoff("test", backoff);
        assert_eq!(s.state(), ConnectionState::Disconnected);
        assert_eq!(s.seq(), 0);
    }

    #[test]
    fn streamer_mark_disconnected() {
        let mut s = AgentStreamer::new("test");
        s.mark_connected();
        assert_eq!(s.state(), ConnectionState::Connected);
        s.mark_disconnected();
        assert_eq!(s.state(), ConnectionState::Disconnected);
    }

    // ── Aggregator coverage ─────────────────────────────────

    #[test]
    fn aggregator_agent_count_tracks_senders() {
        let mut agg = Aggregator::new(10);
        assert_eq!(agg.agent_count(), 0);
        let e = WireEnvelope::new(1, "a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope(e);
        assert_eq!(agg.agent_count(), 1);
    }

    #[test]
    fn aggregator_agent_last_seq_nonexistent() {
        let agg = Aggregator::new(10);
        assert_eq!(agg.agent_last_seq("nonexistent"), None);
    }

    // ── Constants coverage ──────────────────────────────────

    #[test]
    fn protocol_constants() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(MAX_MESSAGE_SIZE, 1_048_576);
        const {
            assert!(DEFAULT_AGENT_STALE_AFTER_MS > 0);
        }
    }

    // ── WirePayload coverage ────────────────────────────────

    #[test]
    fn payload_debug_clone_all_variants() {
        let payloads = vec![
            WirePayload::PaneMeta(sample_pane_meta()),
            WirePayload::PaneDelta(sample_pane_delta()),
            WirePayload::Gap(sample_gap()),
            WirePayload::Detection(sample_detection()),
            WirePayload::PanesMeta(sample_panes_meta()),
        ];
        for p in &payloads {
            let dbg = format!("{:?}", p);
            assert_ne!(dbg, "");
            let p2 = p.clone();
            assert_eq!(*p, p2);
        }
    }

    // ── PaneMeta/PaneDelta/GapNotice/DetectionNotice ────────

    #[test]
    fn pane_meta_debug_clone_eq() {
        let pm = sample_pane_meta();
        let dbg = format!("{:?}", pm);
        assert!(dbg.contains("PaneMeta"));
        let pm2 = pm.clone();
        assert_eq!(pm, pm2);
    }

    #[test]
    fn gap_notice_debug_clone_eq() {
        let g = sample_gap();
        let dbg = format!("{:?}", g);
        assert!(dbg.contains("GapNotice"));
        let g2 = g.clone();
        assert_eq!(g, g2);
    }

    #[test]
    fn detection_notice_debug_clone() {
        let d = sample_detection();
        let dbg = format!("{:?}", d);
        assert!(dbg.contains("DetectionNotice"));
        let d2 = d.clone();
        assert_eq!(d, d2);
    }

    // ── Interleaved multi-agent ordering + rollback (wa-nu4.4.3.3) ──

    #[test]
    fn aggregator_rollback_restores_previous_snapshot() {
        let mut agg = Aggregator::new(10);
        let now = 1_000i64;

        // Ingest two messages from agent-a.
        let e1 = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e1, now);
        let snapshot_after_1 = agg.agent_session_snapshot("agent-a");

        let e2 = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e2, now + 10);
        assert_eq!(agg.agent_last_seq("agent-a"), Some(2));
        assert_eq!(agg.total_accepted(), 2);

        // Rollback to snapshot after message 1.
        agg.rollback_accepted("agent-a", snapshot_after_1);
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));
        assert_eq!(agg.total_accepted(), 1);
    }

    #[test]
    fn aggregator_rollback_to_none_removes_agent() {
        let mut agg = Aggregator::new(10);
        let e1 = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e1, 1000);
        assert_eq!(agg.agent_count(), 1);

        // Rollback to None removes the agent entirely.
        agg.rollback_accepted("agent-a", None);
        assert_eq!(agg.agent_count(), 0);
        assert_eq!(agg.agent_last_seq("agent-a"), None);
        assert_eq!(agg.total_accepted(), 0);
    }

    #[test]
    fn aggregator_rollback_then_reingest_works() {
        let mut agg = Aggregator::new(10);
        let now = 1_000i64;

        let e1 = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e1, now);
        let snap = agg.agent_session_snapshot("agent-a");

        let e2 = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e2, now + 10);

        // Rollback seq 2.
        agg.rollback_accepted("agent-a", snap);

        // Re-ingest with seq 2 should succeed again.
        let e2_retry = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        let result = agg.ingest_envelope_at(e2_retry, now + 20).unwrap();
        assert!(matches!(result, IngestResult::Accepted(_)));
        assert_eq!(agg.agent_last_seq("agent-a"), Some(2));
    }

    #[test]
    fn aggregator_rollback_subtracts_all_uncommitted_accepts() {
        let mut agg = Aggregator::new(10);
        let now = 1_000i64;

        let e1 = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e1, now).unwrap();
        let snapshot_after_1 = agg.agent_session_snapshot("agent-a");

        let e2 = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e2, now + 10).unwrap();
        let e3 = WireEnvelope::new(3, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e3, now + 20).unwrap();
        assert_eq!(agg.total_accepted(), 3);
        assert_eq!(agg.agent_last_seq("agent-a"), Some(3));

        agg.rollback_accepted("agent-a", snapshot_after_1);

        assert_eq!(
            agg.total_accepted(),
            1,
            "rollback must subtract every accepted sequence newer than the snapshot"
        );
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));
    }

    #[test]
    fn aggregator_interleaved_multi_agent_preserves_per_agent_ordering() {
        let mut agg = Aggregator::new(64);
        let now = 1_000i64;

        // Simulate 5 agents each sending 20 messages, interleaved round-robin.
        let agent_count = 5;
        let msgs_per_agent = 20u64;
        let mut expected_seqs = vec![0u64; agent_count];

        for msg_idx in 0..msgs_per_agent {
            for (agent_idx, expected_seq) in expected_seqs.iter_mut().enumerate() {
                let sender = format!("agent-{agent_idx}");
                let seq = msg_idx + 1; // 1-based seq
                let envelope = WireEnvelope::new(seq, &sender, WirePayload::Gap(sample_gap()));
                let result = agg
                    .ingest_envelope_at(envelope, now + (msg_idx as i64) * 100)
                    .unwrap();
                assert!(
                    matches!(result, IngestResult::Accepted(_)),
                    "agent-{agent_idx} seq {seq} should be accepted"
                );
                *expected_seq = seq;
            }
        }

        // Verify each agent's last_seq is correct.
        for agent_idx in 0..agent_count {
            let sender = format!("agent-{agent_idx}");
            assert_eq!(agg.agent_last_seq(&sender), Some(msgs_per_agent));
        }
        assert_eq!(agg.agent_count(), agent_count);
        assert_eq!(agg.total_accepted(), (agent_count as u64) * msgs_per_agent);
        assert_eq!(agg.total_rejected(), 0);
    }

    #[test]
    fn aggregator_interleaved_with_gaps_and_duplicates() {
        let mut agg = Aggregator::new(10);
        let now = 1_000i64;

        // Agent A: 1, 3, 5 (gaps between seqs)
        // Agent B: 1, 1, 2 (duplicate at seq 1)
        // Agent C: 10 (high starting seq)
        let messages: Vec<(&str, u64, bool)> = vec![
            ("a", 1, true),  // accepted
            ("b", 1, true),  // accepted
            ("a", 3, true),  // accepted (gap is ok, just monotonic)
            ("b", 1, false), // duplicate
            ("c", 10, true), // accepted (high seq ok for first msg)
            ("a", 5, true),  // accepted
            ("b", 2, true),  // accepted
            ("a", 3, false), // duplicate (already seen 5)
            ("c", 9, false), // duplicate (already seen 10)
        ];

        for (sender, seq, should_accept) in messages {
            let envelope = WireEnvelope::new(seq, sender, WirePayload::Gap(sample_gap()));
            let result = agg.ingest_envelope_at(envelope, now).unwrap();
            if should_accept {
                assert!(
                    matches!(result, IngestResult::Accepted(_)),
                    "{sender} seq {seq} should be accepted"
                );
            } else {
                assert!(
                    matches!(result, IngestResult::Duplicate { .. }),
                    "{sender} seq {seq} should be duplicate"
                );
            }
        }

        assert_eq!(agg.agent_last_seq("a"), Some(5));
        assert_eq!(agg.agent_last_seq("b"), Some(2));
        assert_eq!(agg.agent_last_seq("c"), Some(10));
        assert_eq!(agg.total_accepted(), 6);
    }

    #[test]
    fn aggregator_capacity_eviction_interleaved_with_stale_pruning() {
        // Capacity=2, stale_after=100ms. Three agents compete for 2 slots.
        // prune_stale_agents retains sessions where (now - last_seen) < stale_after.
        let mut agg = Aggregator::with_stale_after(2, 100);

        // Agent A at t=0
        let e_a = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope_at(e_a, 0).unwrap(),
            IngestResult::Accepted(_)
        ));

        // Agent B at t=60 (will still be fresh at t=150 since 150-60=90 < 100)
        let e_b = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope_at(e_b, 60).unwrap(),
            IngestResult::Accepted(_)
        ));

        // Agent C at t=150 — agent-a is stale (last_seen=0, 150-0=150 >= 100)
        // agent-b is fresh (last_seen=60, 150-60=90 < 100)
        // Prune agent-a, accept agent-c.
        let e_c = WireEnvelope::new(1, "agent-c", WirePayload::Gap(sample_gap()));
        assert!(matches!(
            agg.ingest_envelope_at(e_c, 150).unwrap(),
            IngestResult::Accepted(_)
        ));

        assert_eq!(agg.agent_count(), 2);
        assert_eq!(agg.agent_last_seq("agent-a"), None);
        assert_eq!(agg.agent_last_seq("agent-b"), Some(1));
        assert_eq!(agg.agent_last_seq("agent-c"), Some(1));
    }

    #[test]
    fn aggregator_snapshot_roundtrip_preserves_all_fields() {
        let mut agg = Aggregator::new(10);
        let now = 1_000i64;

        // Send 3 messages, 1 duplicate.
        let e1 = WireEnvelope::new(1, "agent-snap", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e1, now);
        let e2 = WireEnvelope::new(2, "agent-snap", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(e2, now + 10);
        let dup = WireEnvelope::new(1, "agent-snap", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(dup, now + 20);

        let snap = agg.agent_session_snapshot("agent-snap").unwrap();

        // Wipe and restore from snapshot.
        agg.rollback_accepted("agent-snap", None);
        assert_eq!(agg.agent_count(), 0);

        agg.rollback_accepted("agent-snap", Some(snap));
        // After restore, agent should have seq=2 and next ingest of seq=2 should be dup.
        let e2_again = WireEnvelope::new(2, "agent-snap", WirePayload::Gap(sample_gap()));
        let result = agg.ingest_envelope_at(e2_again, now + 30).unwrap();
        assert!(matches!(result, IngestResult::Duplicate { .. }));

        // seq=3 should be accepted.
        let e3 = WireEnvelope::new(3, "agent-snap", WirePayload::Gap(sample_gap()));
        let result = agg.ingest_envelope_at(e3, now + 40).unwrap();
        assert!(matches!(result, IngestResult::Accepted(_)));
    }

    #[test]
    fn aggregator_rollback_does_not_affect_other_agents() {
        let mut agg = Aggregator::new(10);
        let now = 1_000i64;

        let ea = WireEnvelope::new(1, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(ea, now);
        let eb = WireEnvelope::new(1, "agent-b", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(eb, now);

        let snap_a = agg.agent_session_snapshot("agent-a");

        let ea2 = WireEnvelope::new(2, "agent-a", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(ea2, now + 10);
        let eb2 = WireEnvelope::new(2, "agent-b", WirePayload::Gap(sample_gap()));
        let _ = agg.ingest_envelope_at(eb2, now + 10);

        // Rollback only agent-a.
        agg.rollback_accepted("agent-a", snap_a);

        // agent-a rolled back to seq=1.
        assert_eq!(agg.agent_last_seq("agent-a"), Some(1));
        // agent-b unaffected, still at seq=2.
        assert_eq!(agg.agent_last_seq("agent-b"), Some(2));
    }

    #[test]
    fn aggregator_concurrent_style_burst_from_many_agents() {
        // Simulate a burst: 20 agents each send 50 messages as fast as possible.
        // Verify no cross-contamination between agent state.
        let mut agg = Aggregator::new(64);
        let now = 1_000i64;
        let agent_count = 20usize;
        let msgs = 50u64;

        for seq in 1..=msgs {
            for a in 0..agent_count {
                let sender = format!("agent-{a}");
                let envelope = WireEnvelope::new(
                    seq,
                    &sender,
                    WirePayload::PaneDelta(PaneDelta {
                        capture_uuid: None,
                        pane_id: a as u64,
                        seq,
                        content: format!("data-{a}-{seq}"),
                        content_len: format!("data-{a}-{seq}").len(),
                        captured_at_ms: now,
                    }),
                );
                let result = agg.ingest_envelope_at(envelope, now + seq as i64).unwrap();
                assert!(matches!(result, IngestResult::Accepted(_)));
            }
        }

        assert_eq!(agg.agent_count(), agent_count);
        assert_eq!(agg.total_accepted(), (agent_count as u64) * msgs);
        for a in 0..agent_count {
            assert_eq!(
                agg.agent_last_seq(&format!("agent-{a}")),
                Some(msgs),
                "agent-{a} should have last_seq={msgs}"
            );
        }
    }

    // ── br-ft-crpvd: wire-protocol clock-anomaly observability ──

    #[test]
    fn wire_protocol_epoch_ms_post_epoch_no_anomaly_ft_crpvd() {
        super::reset_wire_protocol_clock_anomaly_count_for_test();
        let post = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_704_067_200);
        let ms = super::epoch_ms_now_from(post);
        assert!(ms > 0);
        assert_eq!(super::wire_protocol_clock_anomaly_count(), 0);
    }

    #[test]
    fn wire_protocol_epoch_ms_pre_epoch_bumps_counter_ft_crpvd() {
        super::reset_wire_protocol_clock_anomaly_count_for_test();
        let pre = std::time::UNIX_EPOCH - std::time::Duration::from_secs(100);
        let ms = super::epoch_ms_now_from(pre);
        assert_eq!(ms, 0);
        assert_eq!(super::wire_protocol_clock_anomaly_count(), 1);
    }
}
