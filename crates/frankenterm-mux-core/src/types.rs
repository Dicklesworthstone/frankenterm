//! Stable identities, bounded limits, delivery stages, and error contracts for
//! the portable FrankenTerm multiplexer core (`UCR-41`).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

/// Schema version for portable `ft.mux-delivery-trace.v1` traces emitted by
/// host mux server/client runs (`#165`) and consumed by this portable core.
pub const MUX_DELIVERY_TRACE_SCHEMA_VERSION: &str = "ft.mux-delivery-trace.v1";

/// Schema version for versioned differential fixtures validating this portable
/// multiplexer core against the pinned `ft.terminal.v1` client wire protocol.
pub const MUX_CORE_DIFFERENTIAL_FIXTURE_SCHEMA: &str = "ft.mux-core-differential-fixture.v1";

/// Stable 16-byte mux session incarnation identity (encoded as 32 lowercase hex chars).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionIncarnationId([u8; 16]);

impl SessionIncarnationId {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for SessionIncarnationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SessionIncarnationId({})", self.to_hex())
    }
}

impl fmt::Display for SessionIncarnationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Stable 16-byte PTY guardian daemon incarnation identity.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GuardianIncarnationId([u8; 16]);

impl GuardianIncarnationId {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for GuardianIncarnationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GuardianIncarnationId({})", self.to_hex())
    }
}

impl fmt::Display for GuardianIncarnationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Stable 16-byte durable pane identity (persisted across mux incarnations and
/// retained by the PTY guardian across crashes).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DurablePaneId([u8; 16]);

impl DurablePaneId {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for DurablePaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DurablePaneId({})", self.to_hex())
    }
}

impl fmt::Display for DurablePaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Non-reusable 16-byte live pane registration identity fencing stale writes
/// and stale focus bindings even if a numeric `PaneId` is revisited.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaneRegistrationId([u8; 16]);

impl PaneRegistrationId {
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }
}

impl fmt::Debug for PaneRegistrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PaneRegistrationId({})", self.to_hex())
    }
}

impl fmt::Display for PaneRegistrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Logical client identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientId(pub String);

impl ClientId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub type WindowId = u64;
pub type TabId = u64;
pub type PaneId = u64;
pub type TopologyRevision = u64;
pub type StreamSequence = u64;
pub type RenderGeneration = u64;
pub type InputSerial = u64;
pub type LeaseFence = u64;

/// Bounded terminal pane dimensions (without coupling to any VT parser).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dimensions {
    pub cols: u16,
    pub rows: u16,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

impl Dimensions {
    pub const MAX_COLS: u16 = 512;
    pub const MAX_ROWS: u16 = 512;
    pub const MAX_CELLS: u32 = 65_536;

    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols,
            rows,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    pub fn validate(self) -> Result<(), MuxCoreError> {
        let cells = u32::from(self.cols).saturating_mul(u32::from(self.rows));
        if self.cols == 0
            || self.rows == 0
            || self.cols > Self::MAX_COLS
            || self.rows > Self::MAX_ROWS
            || cells > Self::MAX_CELLS
            || self.pixel_width > 65_536
            || self.pixel_height > 65_536
        {
            return Err(MuxCoreError::InvalidDimensions {
                cols: self.cols,
                rows: self.rows,
            });
        }
        Ok(())
    }
}

/// Axis along which a pane split divides its parent rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    Horizontal,
    Vertical,
}

/// Explicit delivery acknowledgement stage (1:1 with `ft.mux-delivery-trace.v1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStage {
    Queued,
    Written,
    Applied,
    Durable,
    Unresolved,
    KnownNotApplied,
}

impl DeliveryStage {
    /// Whether advancing from `self` to `next` preserves stage honesty.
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
                Self::Applied | Self::Unresolved,
                Self::Applied | Self::Durable | Self::Unresolved
            ) | (Self::Durable, Self::Durable)
                | (Self::KnownNotApplied, Self::KnownNotApplied)
        )
    }
}

/// Lifecycle state of a pane in the portable multiplexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneLifecycle {
    Live,
    ModelOnlyInert,
    Ended,
}

/// Guardian custody state machine for a pane across birth, crash, and recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GuardianOwnershipState {
    /// Pane has no guardian lease (model-only or local-only).
    ModelOnly,
    /// Pane is actively owned by a live guardian lease at `(guardian_generation, lease_fence)`.
    Attached {
        guardian_incarnation: GuardianIncarnationId,
        guardian_generation: u64,
        lease_fence: LeaseFence,
        output_watermark_bytes: u64,
    },
    /// Guardian daemon crashed; pane awaits adoption verification without fabricating liveness.
    CrashPendingAdoption {
        prior_guardian_incarnation: GuardianIncarnationId,
        prior_guardian_generation: u64,
        output_watermark_bytes: u64,
    },
    /// Pane adoption was refused (stale registration, ended child, or unavailable guardian).
    UnadoptedInert { reason: StaleRegistrationReason },
}

/// Explicit reason a guardian adoption or client focus registration was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleRegistrationReason {
    RegistrationMismatch,
    DurablePaneIdMismatch,
    GuardianIncarnationMismatch,
    GuardianGenerationRegression,
    ModelOnlyCannotAdoptLive,
    GuardianUnavailable,
    GuardianChildEnded,
    UnknownAdoptionCandidate,
    TargetPaneMissing,
}

/// Content-free redacted summary of an input payload (never emits raw sensitive keystrokes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedInputSummary {
    pub byte_len: usize,
    pub sha256_hex: String,
}

impl RedactedInputSummary {
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        Self {
            byte_len: bytes.len(),
            sha256_hex: hex::encode(digest),
        }
    }
}

/// Bounded resource limits enforced across all portable multiplexer structures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxCoreLimits {
    pub max_windows: usize,
    pub max_tabs_per_window: usize,
    pub max_panes: usize,
    pub max_clients: usize,
    pub max_subscriptions_per_client: usize,
    pub max_in_flight_renders_per_client: usize,
    pub max_render_queue_depth_per_client: usize,
    pub max_input_bytes: usize,
    pub max_input_ledger_entries_per_client: usize,
    pub max_transcript_entries: usize,
    pub max_render_attempts: u16,
    pub render_retry_deadline_millis: u64,
}

impl Default for MuxCoreLimits {
    fn default() -> Self {
        Self {
            max_windows: 64,
            max_tabs_per_window: 64,
            max_panes: 256,
            max_clients: 64,
            max_subscriptions_per_client: 64,
            max_in_flight_renders_per_client: 1,
            max_render_queue_depth_per_client: 4,
            max_input_bytes: 64 * 1024,
            max_input_ledger_entries_per_client: 1_024,
            max_transcript_entries: 4_096,
            max_render_attempts: 4,
            render_retry_deadline_millis: 5_000,
        }
    }
}

/// Structured errors returned by the portable multiplexer core.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum MuxCoreError {
    #[error("authorization denied ({code})")]
    AuthorizationDenied { code: String },
    #[error("invalid dimensions {cols}x{rows}")]
    InvalidDimensions { cols: u16, rows: u16 },
    #[error("invalid split ratio {ratio_bps} bps (expected 1000..=9000)")]
    InvalidSplitRatio { ratio_bps: u16 },
    #[error("capacity limit exceeded: {limit}")]
    LimitExceeded { limit: &'static str },
    #[error("window {window_id} not found")]
    WindowNotFound { window_id: WindowId },
    #[error("tab {tab_id} not found")]
    TabNotFound { tab_id: TabId },
    #[error("pane {pane_id} not found")]
    PaneNotFound { pane_id: PaneId },
    #[error("client {client_id} not attached")]
    ClientNotAttached { client_id: String },
    #[error("client {client_id} already attached")]
    ClientAlreadyAttached { client_id: String },
    #[error("stale topology revision: expected {expected}, actual {actual}")]
    StaleTopologyRevision {
        expected: TopologyRevision,
        actual: TopologyRevision,
    },
    #[error("stale pane registration for pane {pane_id}")]
    StalePaneRegistration { pane_id: PaneId },
    #[error("pane {pane_id} is not live ({lifecycle:?})")]
    PaneNotLive {
        pane_id: PaneId,
        lifecycle: PaneLifecycle,
    },
    #[error("invalid input serial (must be > 0)")]
    InvalidInputSerial,
    #[error("input payload empty or exceeds max_input_bytes ({max_bytes})")]
    InvalidInputPayload { max_bytes: usize },
    #[error("input serial {input_serial} reused with conflicting payload digest")]
    InputPayloadConflict { input_serial: InputSerial },
    #[error("stale or unmatched render settlement for pane {pane_id}")]
    StaleRenderSettlement { pane_id: PaneId },
    #[error("pty port failure: {detail}")]
    PtyFailure { detail: String },
    #[error("persistence port failure: {detail}")]
    PersistenceFailure { detail: String },
    #[error("wire protocol error: {code}")]
    WireProtocol { code: String },
}

/// Deterministic 16-byte identity derivation from a domain tag and counter,
/// requiring zero ambient randomness or OS entropy.
#[must_use]
pub fn derive_deterministic_id16(domain_tag: &[u8], seed: &[u8; 16], counter: u64) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(domain_tag);
    hasher.update(seed);
    hasher.update(counter.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = [0_u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}
