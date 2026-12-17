//! Authoritative pane-state classification, wait verification, and evidence
//! provenance for robot and control-plane decisions (GH #167).
//!
//! Bridges the production gap between heuristic terminal-pattern matches
//! (`patterns::PatternEngine`, `pane_capability_resolution::classify_agent_screen`)
//! and authoritative non-text facts (caller-supplied bounded job receipts,
//! leases, provider telemetry, approval gates, OSC 133 semantic zones, mux
//! incarnation, and capture-pipeline integrity).
//!
//! # Epistemic invariants
//! - Terminal text detections are ALWAYS labeled [`EvidenceAuthority::Inferred`]
//!   with [`EvidenceSource::TerminalTextPattern`] and NEVER satisfy a verified
//!   success predicate or set `authorizes_action = true`.
//! - Conflicting authoritative evidence (e.g., visible success text alongside a
//!   failed job receipt) is preserved explicitly as
//!   [`EvidenceAuthority::Conflicting`] with structured [`EvidenceConflict`]
//!   records rather than collapsed to success or silently discarded.
//! - Known waits (`RateLimited`, `WaitingForInput`, `Paused`), active progress
//!   on another tab (`ActiveProgressOnOtherTab`), and incomplete observations
//!   (`DisconnectedCapture`, capture gaps, stale timestamps, permission
//!   revocation, pane replacement) NEVER set `verified_stall = true`.
//! - Revoked permissions, replaced pane incarnations, stale samples, and
//!   hidden/unpermitted captures CANNOT complete a wait and CANNOT contribute
//!   terminal text excerpts to any diagnostic or reply field.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::pane_capability_resolution::{
    AgentScreenState, IpcPaneState, LiveShellState, classify_agent_screen,
};
use crate::patterns::{Detection, PatternEngine};
use crate::policy::Redactor;

/// Maximum caller-supplied observations allowed per category (jobs, leases,
/// providers, approvals) to keep evaluation strictly bounded.
pub const MAX_OBSERVATIONS_PER_CATEGORY: usize = 32;

/// Maximum sequential observation samples allowed in a single wait evaluation.
pub const MAX_TIMELINE_SAMPLES: usize = 64;

/// Maximum visible terminal text bytes inspected per observation sample.
pub const MAX_VISIBLE_TEXT_BYTES: usize = 64 * 1024;

/// Maximum observation JSON file size admitted by CLI/robot loaders.
pub const MAX_OBSERVATION_FILE_BYTES: u64 = 1024 * 1024;

/// Default maximum observation age (ms) considered fresh.
pub const DEFAULT_MAX_FRESHNESS_MS: u64 = 10_000;

/// Default silence window (ms) required before a verified lack-of-progress stall.
pub const DEFAULT_STALL_THRESHOLD_MS: u64 = 30_000;

/// Default quiet window (ms) required to classify an idle pane with no pending work.
pub const DEFAULT_IDLE_THRESHOLD_MS: u64 = 60_000;

/// Maximum length of a redacted inference snippet included on permitted, fresh,
/// matching-incarnation observations.
const MAX_SNIPPET_CHARS: usize = 160;

// =============================================================================
// Provenance, incarnation, interval, capture integrity & freshness
// =============================================================================

/// Origin of an evidence input contributing to pane-state classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    TerminalTextPattern,
    Osc133SemanticZone,
    MuxTopology,
    CapturePipeline,
    JobReceipt,
    LeaseObservation,
    ProviderObservation,
    ApprovalObservation,
}

/// Epistemic strength of a classification or command-outcome decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceAuthority {
    /// Backed by fresh, matching-incarnation, gap-free authoritative evidence.
    Verified,
    /// Derived solely from visible terminal text / pattern detection.
    Inferred,
    /// Authoritative evidence contradicts terminal text or another source.
    Conflicting,
    /// Evidence is missing, stale, gapped, unpermitted, or mismatched.
    Unknown,
}

/// Stable pane identity including incarnation generation and optional UUID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneIncarnation {
    pub pane_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_uuid: Option<String>,
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
}

impl PaneIncarnation {
    /// Construct a pane incarnation anchored on `pane_id` and `generation`.
    #[must_use]
    pub fn new(pane_id: u64, generation: u64) -> Self {
        Self {
            pane_id,
            pane_uuid: None,
            generation,
            tab_id: None,
            window_id: None,
        }
    }

    /// Attach a stable pane UUID.
    #[must_use]
    pub fn with_uuid(mut self, uuid: impl Into<String>) -> Self {
        self.pane_uuid = Some(uuid.into());
        self
    }

    /// Attach mux tab and window identifiers.
    #[must_use]
    pub fn with_topology(mut self, tab_id: u64, window_id: u64) -> Self {
        self.tab_id = Some(tab_id);
        self.window_id = Some(window_id);
        self
    }

    /// Check whether `observed` belongs to the exact same pane incarnation.
    ///
    /// Rejects pane-ID mismatches, generation changes, UUID mismatches, and
    /// observations missing an expected UUID.
    #[must_use]
    pub fn matches(&self, observed: &Self) -> bool {
        if self.pane_id != observed.pane_id || self.generation != observed.generation {
            return false;
        }
        match (&self.pane_uuid, &observed.pane_uuid) {
            (Some(expected), Some(actual)) => expected == actual,
            (Some(_), None) => false,
            (None, _) => true,
        }
    }
}

/// Time interval covered by an observation and its evaluation instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationInterval {
    pub started_at_ms: u64,
    pub observed_at_ms: u64,
    pub evaluated_at_ms: u64,
    pub span_ms: u64,
}

impl ObservationInterval {
    #[must_use]
    pub fn new(started_at_ms: u64, observed_at_ms: u64, evaluated_at_ms: u64) -> Self {
        Self {
            started_at_ms,
            observed_at_ms,
            evaluated_at_ms,
            span_ms: observed_at_ms.saturating_sub(started_at_ms),
        }
    }
}

/// Freshness state of an observation relative to `evaluated_at_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FreshnessStatus {
    Fresh,
    Stale,
    ClockSkew,
}

/// Detailed freshness evaluation for an observation sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreshnessReport {
    pub status: FreshnessStatus,
    pub age_ms: u64,
    pub max_age_ms: u64,
}

impl FreshnessReport {
    #[must_use]
    pub fn evaluate(observed_at_ms: u64, evaluated_at_ms: u64, max_age_ms: u64) -> Self {
        if evaluated_at_ms < observed_at_ms {
            Self {
                status: FreshnessStatus::ClockSkew,
                age_ms: 0,
                max_age_ms,
            }
        } else {
            let age_ms = evaluated_at_ms - observed_at_ms;
            let status = if age_ms <= max_age_ms {
                FreshnessStatus::Fresh
            } else {
                FreshnessStatus::Stale
            };
            Self {
                status,
                age_ms,
                max_age_ms,
            }
        }
    }

    #[must_use]
    pub fn is_fresh(&self) -> bool {
        self.status == FreshnessStatus::Fresh
    }
}

/// Capture-pipeline integrity, permission, visibility, and background-tab state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureGapReport {
    /// Whether the capture stream to the mux/pane is currently connected.
    pub connected: bool,
    /// Whether the pane is currently inside an unrecovered capture gap.
    pub in_gap: bool,
    /// Number of capture gaps observed in the current interval.
    pub gap_count: u64,
    /// Whether the caller currently holds permission to observe this pane.
    pub permission_granted: bool,
    /// Whether this pane is currently on the active/visible tab.
    pub pane_visible: bool,
    /// Whether active progress was observed on another tab/background pane.
    pub other_tab_active_progress: bool,
}

impl Default for CaptureGapReport {
    fn default() -> Self {
        Self {
            connected: true,
            in_gap: false,
            gap_count: 0,
            permission_granted: true,
            pane_visible: true,
            other_tab_active_progress: false,
        }
    }
}

impl CaptureGapReport {
    /// Build a capture report from a live watcher [`IpcPaneState`].
    #[must_use]
    pub fn from_ipc_state(
        ipc: &IpcPaneState,
        permission_granted: bool,
        pane_visible: bool,
    ) -> Self {
        let in_gap = ipc.in_gap.unwrap_or(false);
        Self {
            connected: ipc.known && ipc.observed.unwrap_or(false),
            in_gap,
            gap_count: u64::from(in_gap),
            permission_granted,
            pane_visible,
            other_tab_active_progress: false,
        }
    }

    /// True only when capture is connected, gap-free, and permitted.
    #[must_use]
    pub fn is_complete_and_permitted(&self) -> bool {
        self.connected && !self.in_gap && self.permission_granted
    }
}

// =============================================================================
// Bounded caller-supplied observations (job, lease, provider, approval, OSC133)
// =============================================================================

/// Validation error for bounded caller observations or input files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObservationValidationError {
    TooManyObservations {
        category: String,
        count: usize,
        max: usize,
    },
    VisibleTextTooLarge {
        bytes: usize,
        max_bytes: usize,
    },
    FileTooLarge {
        bytes: u64,
        max_bytes: u64,
    },
    IoError {
        reason: String,
    },
    ParseError {
        reason: String,
    },
    InvalidPattern {
        reason: String,
    },
}

impl std::fmt::Display for ObservationValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyObservations {
                category,
                count,
                max,
            } => write!(
                f,
                "caller supplied {count} {category} observations (max allowed: {max})"
            ),
            Self::VisibleTextTooLarge { bytes, max_bytes } => {
                write!(
                    f,
                    "visible text payload ({bytes} bytes) exceeds bounded limit ({max_bytes} bytes)"
                )
            }
            Self::FileTooLarge { bytes, max_bytes } => {
                write!(
                    f,
                    "observation file ({bytes} bytes) exceeds bounded limit ({max_bytes} bytes)"
                )
            }
            Self::IoError { reason } => write!(f, "observation I/O error: {reason}"),
            Self::ParseError { reason } => write!(f, "observation parse error: {reason}"),
            Self::InvalidPattern { reason } => write!(f, "invalid wait pattern: {reason}"),
        }
    }
}

impl std::error::Error for ObservationValidationError {}

/// Authoritative status reported by a job receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobReceiptStatus {
    Running,
    Completed {
        exit_code: i32,
    },
    Failed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Cancelled,
}

impl JobReceiptStatus {
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed { .. } => "completed",
            Self::Failed { .. } => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Caller-supplied authoritative job execution observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobObservation {
    pub job_id: String,
    pub pane_incarnation: PaneIncarnation,
    pub status: JobReceiptStatus,
    pub observed_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_hint: Option<String>,
}

/// State of a caller-supplied pane lease or reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseObservationState {
    Active,
    Paused,
    Expired,
    Released,
}

/// Caller-supplied bounded lease observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseObservation {
    pub lease_id: String,
    pub holder: String,
    pub pane_incarnation: PaneIncarnation,
    pub state: LeaseObservationState,
    pub observed_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

/// State of an external model/API provider serving an agent pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProviderObservationState {
    Healthy,
    Streaming,
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
    Unavailable,
}

/// Caller-supplied bounded provider telemetry observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderObservation {
    pub provider: String,
    pub pane_incarnation: PaneIncarnation,
    pub state: ProviderObservationState,
    pub observed_at_ms: u64,
}

/// State of a caller-supplied approval or human-input gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalObservationState {
    Approved,
    PendingApproval,
    WaitingForInput,
    Revoked,
    Denied,
}

/// Caller-supplied bounded approval or permission observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalObservation {
    pub approval_id: String,
    pub pane_incarnation: PaneIncarnation,
    pub state: ApprovalObservationState,
    pub observed_at_ms: u64,
}

/// Authoritative OSC 133 semantic-zone observation (from `robot_dom` / live mux).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc133Observation {
    pub shell_state: LiveShellState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
    pub observed_at_ms: u64,
}

/// Bounded bundle of caller-supplied authoritative observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallerObservations {
    pub jobs: Vec<JobObservation>,
    pub leases: Vec<LeaseObservation>,
    pub providers: Vec<ProviderObservation>,
    pub approvals: Vec<ApprovalObservation>,
}

impl CallerObservations {
    /// Enforce strict per-category count limits before evaluation.
    pub fn validate(&self) -> Result<(), ObservationValidationError> {
        for (category, count) in [
            ("jobs", self.jobs.len()),
            ("leases", self.leases.len()),
            ("providers", self.providers.len()),
            ("approvals", self.approvals.len()),
        ] {
            if count > MAX_OBSERVATIONS_PER_CATEGORY {
                return Err(ObservationValidationError::TooManyObservations {
                    category: category.to_string(),
                    count,
                    max: MAX_OBSERVATIONS_PER_CATEGORY,
                });
            }
        }
        Ok(())
    }
}

// =============================================================================
// Labeled text inferences, conflicts & classification outputs
// =============================================================================

/// Category of an inferred terminal-text detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextInferenceKind {
    SuccessSignal,
    FailureSignal,
    RateLimitSignal,
    WaitingForInputSignal,
    ApprovalPromptSignal,
    WorkingSignal,
    PatternMatch,
}

/// A terminal-text match explicitly labeled as non-authoritative inference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextInference {
    pub source: EvidenceSource,
    pub authority: EvidenceAuthority,
    pub rule_id: String,
    pub kind: TextInferenceKind,
    pub matched_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Explicit disagreement between authoritative evidence and inferred detections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceConflict {
    pub code: String,
    pub authoritative_source: EvidenceSource,
    pub inferred_source: EvidenceSource,
    pub detail: String,
}

/// Command completion / success decision distinguishing verified facts from
/// inferred text matches and explicit conflicts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandOutcomeDecision {
    VerifiedSuccess {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
        exit_code: i32,
    },
    VerifiedFailure {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    ConflictingTextVsJob {
        job_id: String,
        job_status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        inferred_text_rules: Vec<String>,
    },
    ConflictingTextVsOsc133 {
        exit_code: i32,
        inferred_text_rules: Vec<String>,
    },
    InferredTextOnly {
        inferred_text_rules: Vec<String>,
    },
    InProgress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<String>,
    },
    Unknown {
        reason: String,
    },
}

/// Progress and wait classification separating known waits, incomplete capture,
/// background-tab activity, and true verified lack of progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProgressAndWaitState {
    ActiveProgress,
    ActiveProgressOnOtherTab,
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
    WaitingForInput,
    Paused,
    DisconnectedCapture,
    PermissionRevoked,
    PaneReplaced,
    VerifiedLackOfProgress {
        silent_for_ms: u64,
    },
    Idle,
    Unknown,
}

/// Full structured pane-state classification returned by both the library and
/// `ft robot state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedPaneStateClassification {
    pub pane_incarnation: PaneIncarnation,
    pub observed_incarnation: PaneIncarnation,
    pub incarnation_matched: bool,
    pub observation_interval: ObservationInterval,
    pub capture_gaps: CaptureGapReport,
    pub freshness: FreshnessReport,
    pub evidence_sources: Vec<EvidenceSource>,
    pub progress_state: ProgressAndWaitState,
    pub progress_authority: EvidenceAuthority,
    pub verified_stall: bool,
    pub command_outcome: CommandOutcomeDecision,
    pub outcome_authority: EvidenceAuthority,
    /// True ONLY when an authoritative non-text receipt verified exit code 0
    /// on a permitted, fresh, gap-free, matching-incarnation observation.
    pub satisfies_success_predicate: bool,
    /// True ONLY when `satisfies_success_predicate` holds with zero conflicts.
    pub authorizes_action: bool,
    pub inferred_detections: Vec<TextInference>,
    pub conflicts: Vec<EvidenceConflict>,
    pub disqualified_observations: usize,
    pub diagnostic_code: String,
    pub diagnostic: String,
}

/// Input bundle for single-snapshot verified pane-state classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneStateClassificationInput {
    pub expected_incarnation: PaneIncarnation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_incarnation: Option<PaneIncarnation>,
    #[serde(default)]
    pub interval_started_at_ms: u64,
    pub observed_at_ms: u64,
    pub evaluated_at_ms: u64,
    #[serde(default = "default_max_freshness_ms")]
    pub max_freshness_ms: u64,
    #[serde(default = "default_stall_threshold_ms")]
    pub stall_threshold_ms: u64,
    #[serde(default = "default_idle_threshold_ms")]
    pub idle_threshold_ms: u64,
    #[serde(default)]
    pub capture: CaptureGapReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_input_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub osc133: Option<Osc133Observation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_pattern: Option<String>,
    #[serde(default)]
    pub success_pattern_is_regex: bool,
    #[serde(default)]
    pub observations: CallerObservations,
}

fn default_max_freshness_ms() -> u64 {
    DEFAULT_MAX_FRESHNESS_MS
}

fn default_stall_threshold_ms() -> u64 {
    DEFAULT_STALL_THRESHOLD_MS
}

fn default_idle_threshold_ms() -> u64 {
    DEFAULT_IDLE_THRESHOLD_MS
}

fn truncate_redacted_snippet(raw: &str, redactor: &Redactor) -> String {
    let redacted = redactor.redact(raw);
    let compact: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= MAX_SNIPPET_CHARS {
        compact
    } else {
        let mut out: String = compact.chars().take(MAX_SNIPPET_CHARS).collect();
        out.push_str("...");
        out
    }
}

fn classify_pattern_detection(det: &Detection) -> TextInferenceKind {
    let id = det.rule_id.to_ascii_lowercase();
    let event = det.event_type.to_ascii_lowercase();
    if id.contains("rate_limit")
        || id.contains("usage_reached")
        || id.contains("quota")
        || event.contains("rate_limit")
        || event.contains("usage")
    {
        TextInferenceKind::RateLimitSignal
    } else if id.contains("approval") || id.contains("confirm") || event.contains("approval") {
        TextInferenceKind::ApprovalPromptSignal
    } else if id.contains("prompt") || id.contains("waiting") || event.contains("waiting") {
        TextInferenceKind::WaitingForInputSignal
    } else if id.contains("complete") || id.contains("success") || event.contains("complete") {
        TextInferenceKind::SuccessSignal
    } else if id.contains("error") || id.contains("fail") || event.contains("error") {
        TextInferenceKind::FailureSignal
    } else {
        TextInferenceKind::PatternMatch
    }
}

fn pattern_matches_visible_text(
    text: &str,
    pattern: &str,
    is_regex: bool,
) -> Result<bool, ObservationValidationError> {
    if pattern.is_empty() {
        return Ok(false);
    }
    if is_regex {
        let re = fancy_regex::RegexBuilder::new(pattern)
            .backtrack_limit(1_000_000)
            .build()
            .map_err(|e| ObservationValidationError::InvalidPattern {
                reason: e.to_string(),
            })?;
        re.is_match(text)
            .map_err(|e| ObservationValidationError::InvalidPattern {
                reason: e.to_string(),
            })
    } else {
        Ok(text.contains(pattern))
    }
}

fn extract_text_inferences(
    text: &str,
    observed_at_ms: u64,
    success_pattern: Option<&str>,
    success_pattern_is_regex: bool,
) -> Result<Vec<TextInference>, ObservationValidationError> {
    let redactor = Redactor::new();
    let mut inferences = Vec::new();

    if let Some(pat) = success_pattern {
        if pattern_matches_visible_text(text, pat, success_pattern_is_regex)? {
            inferences.push(TextInference {
                source: EvidenceSource::TerminalTextPattern,
                authority: EvidenceAuthority::Inferred,
                rule_id: "caller.text.success_pattern".to_string(),
                kind: TextInferenceKind::SuccessSignal,
                matched_at_ms: observed_at_ms,
                snippet: Some(truncate_redacted_snippet(text, &redactor)),
            });
        }
    }

    // Run the production PatternEngine using its redacting output projection.
    let engine = PatternEngine::new();
    for det in engine.detect_for_output(text, &redactor) {
        let kind = classify_pattern_detection(&det);
        inferences.push(TextInference {
            source: EvidenceSource::TerminalTextPattern,
            authority: EvidenceAuthority::Inferred,
            rule_id: det.rule_id,
            kind,
            matched_at_ms: observed_at_ms,
            snippet: Some(truncate_redacted_snippet(&det.matched_text, &redactor)),
        });
    }

    // Also include agent-TUI composer/decision classification as labeled inference.
    if let Some((agent, screen_state)) = classify_agent_screen(text) {
        let (rule_id, kind) = match screen_state {
            AgentScreenState::AwaitingDecision => (
                format!("agent_screen.{agent}.awaiting_decision"),
                TextInferenceKind::ApprovalPromptSignal,
            ),
            AgentScreenState::Busy => (
                format!("agent_screen.{agent}.busy"),
                TextInferenceKind::WorkingSignal,
            ),
            AgentScreenState::Ready => (
                format!("agent_screen.{agent}.ready"),
                TextInferenceKind::WaitingForInputSignal,
            ),
        };
        inferences.push(TextInference {
            source: EvidenceSource::TerminalTextPattern,
            authority: EvidenceAuthority::Inferred,
            rule_id,
            kind,
            matched_at_ms: observed_at_ms,
            snippet: None,
        });
    }

    Ok(inferences)
}

/// Classify pane progress, waits, stalls, and command outcomes while keeping
/// text detections strictly labeled as inferences and preserving unknown or
/// conflicting evidence.
pub fn classify_verified_pane_state(
    input: &PaneStateClassificationInput,
) -> Result<VerifiedPaneStateClassification, ObservationValidationError> {
    input.observations.validate()?;
    if let Some(ref text) = input.visible_text {
        if text.len() > MAX_VISIBLE_TEXT_BYTES {
            return Err(ObservationValidationError::VisibleTextTooLarge {
                bytes: text.len(),
                max_bytes: MAX_VISIBLE_TEXT_BYTES,
            });
        }
    }
    // Validate custom regex upfront even if the sample will be rejected for
    // permission/incarnation reasons so malformed caller input fails deterministically.
    if let Some(ref pat) = input.success_pattern {
        let _ = pattern_matches_visible_text("", pat, input.success_pattern_is_regex)?;
    }

    let observed_incarnation = input
        .observed_incarnation
        .clone()
        .unwrap_or_else(|| input.expected_incarnation.clone());
    let incarnation_matched = input.expected_incarnation.matches(&observed_incarnation);
    let observation_interval = ObservationInterval::new(
        input.interval_started_at_ms,
        input.observed_at_ms,
        input.evaluated_at_ms,
    );
    let freshness = FreshnessReport::evaluate(
        input.observed_at_ms,
        input.evaluated_at_ms,
        input.max_freshness_ms,
    );

    let mut sources = BTreeSet::new();
    sources.insert(EvidenceSource::MuxTopology);
    sources.insert(EvidenceSource::CapturePipeline);

    // Filter caller observations against expected pane incarnation AND freshness.
    let mut disqualified_observations = 0usize;
    let mut valid_approvals: Vec<&ApprovalObservation> = Vec::new();
    for obs in &input.observations.approvals {
        let obs_fresh = FreshnessReport::evaluate(
            obs.observed_at_ms,
            input.evaluated_at_ms,
            input.max_freshness_ms,
        );
        if input.expected_incarnation.matches(&obs.pane_incarnation) && obs_fresh.is_fresh() {
            sources.insert(EvidenceSource::ApprovalObservation);
            valid_approvals.push(obs);
        } else {
            disqualified_observations += 1;
        }
    }
    valid_approvals.sort_by_key(|o| o.observed_at_ms);

    // 1. Permission revocation check FIRST: never emit or inspect pane text once revoked!
    let approval_revoked = valid_approvals.iter().any(|a| {
        matches!(
            a.state,
            ApprovalObservationState::Revoked | ApprovalObservationState::Denied
        )
    });
    if !input.capture.permission_granted || approval_revoked {
        let mut capture_out = input.capture.clone();
        capture_out.permission_granted = false;
        return Ok(VerifiedPaneStateClassification {
            pane_incarnation: input.expected_incarnation.clone(),
            observed_incarnation,
            incarnation_matched,
            observation_interval,
            capture_gaps: capture_out,
            freshness,
            evidence_sources: sources.into_iter().collect(),
            progress_state: ProgressAndWaitState::PermissionRevoked,
            progress_authority: EvidenceAuthority::Verified,
            verified_stall: false,
            command_outcome: CommandOutcomeDecision::Unknown {
                reason: "permission_revoked".to_string(),
            },
            outcome_authority: EvidenceAuthority::Unknown,
            satisfies_success_predicate: false,
            authorizes_action: false,
            inferred_detections: Vec::new(),
            conflicts: Vec::new(),
            disqualified_observations,
            diagnostic_code: "permission_revoked".to_string(),
            diagnostic: format!(
                "observation permission revoked for pane {}; no terminal text disclosed",
                input.expected_incarnation.pane_id
            ),
        });
    }

    // 2. Pane incarnation replacement check SECOND: never leak replacement pane text!
    if !incarnation_matched {
        return Ok(VerifiedPaneStateClassification {
            pane_incarnation: input.expected_incarnation.clone(),
            observed_incarnation,
            incarnation_matched: false,
            observation_interval,
            capture_gaps: input.capture.clone(),
            freshness,
            evidence_sources: sources.into_iter().collect(),
            progress_state: ProgressAndWaitState::PaneReplaced,
            progress_authority: EvidenceAuthority::Verified,
            verified_stall: false,
            command_outcome: CommandOutcomeDecision::Unknown {
                reason: "pane_incarnation_replaced".to_string(),
            },
            outcome_authority: EvidenceAuthority::Unknown,
            satisfies_success_predicate: false,
            authorizes_action: false,
            inferred_detections: Vec::new(),
            conflicts: Vec::new(),
            disqualified_observations,
            diagnostic_code: "pane_incarnation_replaced".to_string(),
            diagnostic: format!(
                "pane {} incarnation replaced; stale or replacement observations rejected",
                input.expected_incarnation.pane_id
            ),
        });
    }

    // Collect fresh, incarnation-matched jobs, leases, providers, and OSC 133.
    let mut valid_jobs: Vec<&JobObservation> = Vec::new();
    for obs in &input.observations.jobs {
        let obs_fresh = FreshnessReport::evaluate(
            obs.observed_at_ms,
            input.evaluated_at_ms,
            input.max_freshness_ms,
        );
        if input.expected_incarnation.matches(&obs.pane_incarnation) && obs_fresh.is_fresh() {
            sources.insert(EvidenceSource::JobReceipt);
            valid_jobs.push(obs);
        } else {
            disqualified_observations += 1;
        }
    }
    valid_jobs.sort_by_key(|o| o.observed_at_ms);

    let mut valid_leases: Vec<&LeaseObservation> = Vec::new();
    for obs in &input.observations.leases {
        let obs_fresh = FreshnessReport::evaluate(
            obs.observed_at_ms,
            input.evaluated_at_ms,
            input.max_freshness_ms,
        );
        let lease_not_expired = obs
            .expires_at_ms
            .is_none_or(|exp| input.evaluated_at_ms < exp);
        if input.expected_incarnation.matches(&obs.pane_incarnation)
            && obs_fresh.is_fresh()
            && lease_not_expired
        {
            sources.insert(EvidenceSource::LeaseObservation);
            valid_leases.push(obs);
        } else {
            disqualified_observations += 1;
        }
    }
    valid_leases.sort_by_key(|o| o.observed_at_ms);

    let mut valid_providers: Vec<&ProviderObservation> = Vec::new();
    for obs in &input.observations.providers {
        let obs_fresh = FreshnessReport::evaluate(
            obs.observed_at_ms,
            input.evaluated_at_ms,
            input.max_freshness_ms,
        );
        if input.expected_incarnation.matches(&obs.pane_incarnation) && obs_fresh.is_fresh() {
            sources.insert(EvidenceSource::ProviderObservation);
            valid_providers.push(obs);
        } else {
            disqualified_observations += 1;
        }
    }
    valid_providers.sort_by_key(|o| o.observed_at_ms);

    let valid_osc133 = input.osc133.as_ref().filter(|osc| {
        let osc_fresh = FreshnessReport::evaluate(
            osc.observed_at_ms,
            input.evaluated_at_ms,
            input.max_freshness_ms,
        );
        if osc_fresh.is_fresh() {
            sources.insert(EvidenceSource::Osc133SemanticZone);
            true
        } else {
            disqualified_observations += 1;
            false
        }
    });

    let capture_complete = input.capture.is_complete_and_permitted() && freshness.is_fresh();

    // 3. Extract labeled terminal-text inferences ONLY when observation is fresh,
    // connected, gap-free, and permitted (never echo text from stale/disconnected/hidden capture).
    let inferred_detections = if capture_complete {
        if let Some(ref text) = input.visible_text {
            let inf = extract_text_inferences(
                text,
                input.observed_at_ms,
                input.success_pattern.as_deref(),
                input.success_pattern_is_regex,
            )?;
            if !inf.is_empty() {
                sources.insert(EvidenceSource::TerminalTextPattern);
            }
            inf
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let inferred_success_rules: Vec<String> = inferred_detections
        .iter()
        .filter(|d| d.kind == TextInferenceKind::SuccessSignal)
        .map(|d| d.rule_id.clone())
        .collect();
    let inferred_failure_rules: Vec<String> = inferred_detections
        .iter()
        .filter(|d| d.kind == TextInferenceKind::FailureSignal)
        .map(|d| d.rule_id.clone())
        .collect();
    let has_inferred_success = !inferred_success_rules.is_empty();
    let has_inferred_failure = !inferred_failure_rules.is_empty();

    // 4. Classify command outcome (keeping text strictly non-authoritative and
    // preserving conflicts explicitly).
    let mut conflicts = Vec::new();
    let latest_job = valid_jobs.last().copied();
    let (command_outcome, outcome_authority, satisfies_success_predicate) = if !freshness.is_fresh()
    {
        (
            CommandOutcomeDecision::Unknown {
                reason: match freshness.status {
                    FreshnessStatus::Stale => "observation_stale".to_string(),
                    FreshnessStatus::ClockSkew => "observation_clock_skew".to_string(),
                    FreshnessStatus::Fresh => unreachable!(),
                },
            },
            EvidenceAuthority::Unknown,
            false,
        )
    } else if !input.capture.connected || input.capture.in_gap {
        (
            CommandOutcomeDecision::Unknown {
                reason: if !input.capture.connected {
                    "capture_disconnected".to_string()
                } else {
                    "capture_gap_active".to_string()
                },
            },
            EvidenceAuthority::Unknown,
            false,
        )
    } else if let Some(job) = latest_job {
        match &job.status {
            JobReceiptStatus::Completed { exit_code: 0 } => {
                if has_inferred_failure {
                    conflicts.push(EvidenceConflict {
                        code: "text_failure_contradicts_completed_job".to_string(),
                        authoritative_source: EvidenceSource::JobReceipt,
                        inferred_source: EvidenceSource::TerminalTextPattern,
                        detail: format!(
                            "job {} completed with exit_code=0 while terminal text matched failure rules {:?}",
                            job.job_id, inferred_failure_rules
                        ),
                    });
                }
                (
                    CommandOutcomeDecision::VerifiedSuccess {
                        job_id: Some(job.job_id.clone()),
                        exit_code: 0,
                    },
                    EvidenceAuthority::Verified,
                    true,
                )
            }
            JobReceiptStatus::Completed { exit_code } => {
                if has_inferred_success {
                    conflicts.push(EvidenceConflict {
                        code: "text_success_contradicts_nonzero_job".to_string(),
                        authoritative_source: EvidenceSource::JobReceipt,
                        inferred_source: EvidenceSource::TerminalTextPattern,
                        detail: format!(
                            "visible success text {:?} contradicts job {} exit_code={exit_code}",
                            inferred_success_rules, job.job_id
                        ),
                    });
                    (
                        CommandOutcomeDecision::ConflictingTextVsJob {
                            job_id: job.job_id.clone(),
                            job_status: "completed_nonzero".to_string(),
                            exit_code: Some(*exit_code),
                            inferred_text_rules: inferred_success_rules.clone(),
                        },
                        EvidenceAuthority::Conflicting,
                        false,
                    )
                } else {
                    (
                        CommandOutcomeDecision::VerifiedFailure {
                            job_id: Some(job.job_id.clone()),
                            exit_code: Some(*exit_code),
                        },
                        EvidenceAuthority::Verified,
                        false,
                    )
                }
            }
            JobReceiptStatus::Failed { exit_code, .. } => {
                if has_inferred_success {
                    conflicts.push(EvidenceConflict {
                        code: "text_success_contradicts_failed_job".to_string(),
                        authoritative_source: EvidenceSource::JobReceipt,
                        inferred_source: EvidenceSource::TerminalTextPattern,
                        detail: format!(
                            "visible success text {:?} contradicts failed job {} (exit_code={exit_code:?})",
                            inferred_success_rules, job.job_id
                        ),
                    });
                    (
                        CommandOutcomeDecision::ConflictingTextVsJob {
                            job_id: job.job_id.clone(),
                            job_status: job.status.label().to_string(),
                            exit_code: *exit_code,
                            inferred_text_rules: inferred_success_rules.clone(),
                        },
                        EvidenceAuthority::Conflicting,
                        false,
                    )
                } else {
                    (
                        CommandOutcomeDecision::VerifiedFailure {
                            job_id: Some(job.job_id.clone()),
                            exit_code: *exit_code,
                        },
                        EvidenceAuthority::Verified,
                        false,
                    )
                }
            }
            JobReceiptStatus::Cancelled => {
                if has_inferred_success {
                    conflicts.push(EvidenceConflict {
                        code: "text_success_contradicts_cancelled_job".to_string(),
                        authoritative_source: EvidenceSource::JobReceipt,
                        inferred_source: EvidenceSource::TerminalTextPattern,
                        detail: format!(
                            "visible success text {:?} contradicts cancelled job {}",
                            inferred_success_rules, job.job_id
                        ),
                    });
                    (
                        CommandOutcomeDecision::ConflictingTextVsJob {
                            job_id: job.job_id.clone(),
                            job_status: "cancelled".to_string(),
                            exit_code: None,
                            inferred_text_rules: inferred_success_rules.clone(),
                        },
                        EvidenceAuthority::Conflicting,
                        false,
                    )
                } else {
                    (
                        CommandOutcomeDecision::VerifiedFailure {
                            job_id: Some(job.job_id.clone()),
                            exit_code: None,
                        },
                        EvidenceAuthority::Verified,
                        false,
                    )
                }
            }
            JobReceiptStatus::Running => {
                if has_inferred_success {
                    conflicts.push(EvidenceConflict {
                        code: "text_success_while_job_running".to_string(),
                        authoritative_source: EvidenceSource::JobReceipt,
                        inferred_source: EvidenceSource::TerminalTextPattern,
                        detail: format!(
                            "visible success text {:?} appeared while job {} is still running",
                            inferred_success_rules, job.job_id
                        ),
                    });
                    (
                        CommandOutcomeDecision::ConflictingTextVsJob {
                            job_id: job.job_id.clone(),
                            job_status: "running".to_string(),
                            exit_code: None,
                            inferred_text_rules: inferred_success_rules.clone(),
                        },
                        EvidenceAuthority::Conflicting,
                        false,
                    )
                } else {
                    (
                        CommandOutcomeDecision::InProgress {
                            job_id: Some(job.job_id.clone()),
                        },
                        EvidenceAuthority::Verified,
                        false,
                    )
                }
            }
        }
    } else if let Some(osc) = valid_osc133.and_then(|o| o.last_exit_code) {
        if osc == 0 {
            (
                CommandOutcomeDecision::VerifiedSuccess {
                    job_id: None,
                    exit_code: 0,
                },
                EvidenceAuthority::Verified,
                true,
            )
        } else if has_inferred_success {
            conflicts.push(EvidenceConflict {
                code: "text_success_contradicts_osc133_exit".to_string(),
                authoritative_source: EvidenceSource::Osc133SemanticZone,
                inferred_source: EvidenceSource::TerminalTextPattern,
                detail: format!(
                    "visible success text {:?} contradicts OSC 133 exit_code={osc}",
                    inferred_success_rules
                ),
            });
            (
                CommandOutcomeDecision::ConflictingTextVsOsc133 {
                    exit_code: osc,
                    inferred_text_rules: inferred_success_rules.clone(),
                },
                EvidenceAuthority::Conflicting,
                false,
            )
        } else {
            (
                CommandOutcomeDecision::VerifiedFailure {
                    job_id: None,
                    exit_code: Some(osc),
                },
                EvidenceAuthority::Verified,
                false,
            )
        }
    } else if has_inferred_success {
        // Text-only match WITHOUT an authoritative job receipt or OSC 133 exit code:
        // preserved strictly as Inferred and NEVER satisfies a verified success predicate!
        (
            CommandOutcomeDecision::InferredTextOnly {
                inferred_text_rules: inferred_success_rules,
            },
            EvidenceAuthority::Inferred,
            false,
        )
    } else {
        (
            CommandOutcomeDecision::Unknown {
                reason: "no_authoritative_outcome".to_string(),
            },
            EvidenceAuthority::Unknown,
            false,
        )
    };

    // 5. Classify progress, waits, and verified stalls.
    // Known waits, incomplete capture, and background-tab progress NEVER set verified_stall = true.
    let latest_provider = valid_providers.last().copied();
    let latest_approval = valid_approvals.last().copied();
    let latest_lease = valid_leases.last().copied();
    let has_running_job = latest_job.is_some_and(|j| matches!(j.status, JobReceiptStatus::Running));
    let has_streaming_provider =
        latest_provider.is_some_and(|p| matches!(p.state, ProviderObservationState::Streaming));

    let (progress_state, progress_authority, verified_stall) = if let Some(ProviderObservation {
        state: ProviderObservationState::RateLimited { retry_after_ms },
        ..
    }) = latest_provider
    {
        (
            ProgressAndWaitState::RateLimited {
                retry_after_ms: *retry_after_ms,
            },
            EvidenceAuthority::Verified,
            false,
        )
    } else if latest_approval.is_some_and(|a| {
        matches!(
            a.state,
            ApprovalObservationState::PendingApproval | ApprovalObservationState::WaitingForInput
        )
    }) || valid_osc133.is_some_and(|o| {
        matches!(
            o.shell_state,
            LiveShellState::Prompt | LiveShellState::Input | LiveShellState::AgentReady
        )
    }) {
        (
            ProgressAndWaitState::WaitingForInput,
            EvidenceAuthority::Verified,
            false,
        )
    } else if latest_lease.is_some_and(|l| l.state == LeaseObservationState::Paused) {
        (
            ProgressAndWaitState::Paused,
            EvidenceAuthority::Verified,
            false,
        )
    } else if !capture_complete {
        (
            ProgressAndWaitState::DisconnectedCapture,
            EvidenceAuthority::Unknown,
            false,
        )
    } else if input.capture.other_tab_active_progress
        || (!input.capture.pane_visible && (has_running_job || has_streaming_provider))
    {
        (
            ProgressAndWaitState::ActiveProgressOnOtherTab,
            EvidenceAuthority::Verified,
            false,
        )
    } else if inferred_detections
        .iter()
        .any(|d| d.kind == TextInferenceKind::RateLimitSignal)
    {
        (
            ProgressAndWaitState::RateLimited {
                retry_after_ms: None,
            },
            EvidenceAuthority::Inferred,
            false,
        )
    } else if inferred_detections.iter().any(|d| {
        matches!(
            d.kind,
            TextInferenceKind::ApprovalPromptSignal | TextInferenceKind::WaitingForInputSignal
        )
    }) {
        (
            ProgressAndWaitState::WaitingForInput,
            EvidenceAuthority::Inferred,
            false,
        )
    } else if has_streaming_provider {
        (
            ProgressAndWaitState::ActiveProgress,
            EvidenceAuthority::Verified,
            false,
        )
    } else {
        let since_output_ms = input
            .last_output_at_ms
            .map(|ts| input.evaluated_at_ms.saturating_sub(ts));
        let since_input_ms = input
            .last_input_at_ms
            .map(|ts| input.evaluated_at_ms.saturating_sub(ts));
        let pending_work = has_running_job
            || match (input.last_input_at_ms, input.last_output_at_ms) {
                (Some(inp), Some(out)) => inp > out,
                (Some(_), None) => true,
                _ => false,
            };

        if let Some(out_age) = since_output_ms {
            if out_age < input.stall_threshold_ms && (has_running_job || !pending_work) {
                (
                    ProgressAndWaitState::ActiveProgress,
                    EvidenceAuthority::Verified,
                    false,
                )
            } else if pending_work {
                let silent_for_ms = since_input_ms.map_or(out_age, |inp_age| inp_age.min(out_age));
                if silent_for_ms >= input.stall_threshold_ms {
                    (
                        ProgressAndWaitState::VerifiedLackOfProgress { silent_for_ms },
                        EvidenceAuthority::Verified,
                        true,
                    )
                } else {
                    (
                        ProgressAndWaitState::ActiveProgress,
                        EvidenceAuthority::Verified,
                        false,
                    )
                }
            } else if out_age >= input.idle_threshold_ms {
                (
                    ProgressAndWaitState::Idle,
                    EvidenceAuthority::Verified,
                    false,
                )
            } else {
                (
                    ProgressAndWaitState::ActiveProgress,
                    EvidenceAuthority::Verified,
                    false,
                )
            }
        } else if pending_work {
            let silent_for_ms = since_input_ms.unwrap_or_else(|| {
                input
                    .evaluated_at_ms
                    .saturating_sub(input.interval_started_at_ms)
            });
            if silent_for_ms >= input.stall_threshold_ms {
                (
                    ProgressAndWaitState::VerifiedLackOfProgress { silent_for_ms },
                    EvidenceAuthority::Verified,
                    true,
                )
            } else {
                (
                    ProgressAndWaitState::ActiveProgress,
                    EvidenceAuthority::Verified,
                    false,
                )
            }
        } else {
            (
                ProgressAndWaitState::Unknown,
                EvidenceAuthority::Unknown,
                false,
            )
        }
    };

    let authorizes_action = satisfies_success_predicate
        && outcome_authority == EvidenceAuthority::Verified
        && conflicts.is_empty()
        && capture_complete;

    let (diagnostic_code, diagnostic) = match (&command_outcome, &progress_state) {
        (CommandOutcomeDecision::VerifiedSuccess { .. }, _) => (
            "verified_success".to_string(),
            "command outcome verified by authoritative non-text evidence".to_string(),
        ),
        (CommandOutcomeDecision::ConflictingTextVsJob { .. }, _) => (
            "conflicting_text_vs_job".to_string(),
            "visible text success signal conflicts with authoritative job receipt".to_string(),
        ),
        (CommandOutcomeDecision::ConflictingTextVsOsc133 { .. }, _) => (
            "conflicting_text_vs_osc133".to_string(),
            "visible text success signal conflicts with OSC 133 exit code".to_string(),
        ),
        (CommandOutcomeDecision::InferredTextOnly { .. }, _) => (
            "inferred_text_only".to_string(),
            "visible text matched without authoritative job or OSC 133 receipt; treated as inference only"
                .to_string(),
        ),
        (_, ProgressAndWaitState::RateLimited { .. }) => (
            "rate_limited".to_string(),
            "pane is waiting on provider rate limit (not a stall)".to_string(),
        ),
        (_, ProgressAndWaitState::WaitingForInput) => (
            "waiting_for_input".to_string(),
            "pane is waiting for input or approval (not a stall)".to_string(),
        ),
        (_, ProgressAndWaitState::Paused) => (
            "paused".to_string(),
            "pane lease is explicitly paused (not a stall)".to_string(),
        ),
        (_, ProgressAndWaitState::DisconnectedCapture) => (
            "disconnected_or_incomplete_capture".to_string(),
            "capture is disconnected, gapped, or stale; cannot classify as verified stall"
                .to_string(),
        ),
        (_, ProgressAndWaitState::ActiveProgressOnOtherTab) => (
            "active_progress_other_tab".to_string(),
            "active progress observed on another tab while target pane is hidden (not a stall)"
                .to_string(),
        ),
        (_, ProgressAndWaitState::VerifiedLackOfProgress { silent_for_ms }) => (
            "verified_lack_of_progress".to_string(),
            format!(
                "verified lack of progress for {silent_for_ms}ms with complete, fresh capture and no known wait"
            ),
        ),
        (_, ProgressAndWaitState::ActiveProgress) => (
            "active_progress".to_string(),
            "pane is actively making progress".to_string(),
        ),
        (_, ProgressAndWaitState::Idle) => ("idle".to_string(), "pane is idle".to_string()),
        _ => (
            "unknown_state".to_string(),
            "insufficient authoritative evidence to classify pane state".to_string(),
        ),
    };

    Ok(VerifiedPaneStateClassification {
        pane_incarnation: input.expected_incarnation.clone(),
        observed_incarnation,
        incarnation_matched: true,
        observation_interval,
        capture_gaps: input.capture.clone(),
        freshness,
        evidence_sources: sources.into_iter().collect(),
        progress_state,
        progress_authority,
        verified_stall,
        command_outcome,
        outcome_authority,
        satisfies_success_predicate,
        authorizes_action,
        inferred_detections,
        conflicts,
        disqualified_observations,
        diagnostic_code,
        diagnostic,
    })
}

// =============================================================================
// Verified wait evaluation over bounded observation timelines
// =============================================================================

/// One timestamped observation sample during a wait operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneWaitObservationSample {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_incarnation: Option<PaneIncarnation>,
    pub observed_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_at_ms: Option<u64>,
    #[serde(default)]
    pub capture: CaptureGapReport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_input_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub osc133: Option<Osc133Observation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_text: Option<String>,
    #[serde(default)]
    pub observations: CallerObservations,
}

/// Request input for [`evaluate_verified_wait`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedWaitInput {
    pub expected_incarnation: PaneIncarnation,
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub is_regex: bool,
    /// When true, text-only inferred matches CANNOT complete the wait.
    #[serde(default = "default_require_verified")]
    pub require_verified: bool,
    #[serde(default)]
    pub interval_started_at_ms: u64,
    pub evaluated_at_ms: u64,
    #[serde(default = "default_max_freshness_ms")]
    pub max_freshness_ms: u64,
    #[serde(default = "default_stall_threshold_ms")]
    pub stall_threshold_ms: u64,
    #[serde(default = "default_idle_threshold_ms")]
    pub idle_threshold_ms: u64,
    pub samples: Vec<PaneWaitObservationSample>,
}

fn default_require_verified() -> bool {
    true
}

/// Final disposition of a verified wait evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitDisposition {
    CompletedVerified,
    CompletedInferred,
    InferredOnlyNotVerified,
    ConflictingOutcome,
    AbortedPermissionRevoked,
    AbortedPaneReplaced,
    TimedOut,
}

/// Structured outcome returned by [`evaluate_verified_wait`] and mirrored in
/// `ft robot wait-for` replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedWaitOutcome {
    pub expected_incarnation: PaneIncarnation,
    pub disposition: WaitDisposition,
    pub completed: bool,
    /// True ONLY when an authoritative non-text receipt satisfied the wait.
    pub satisfies_predicate: bool,
    pub authority: EvidenceAuthority,
    pub samples_evaluated: usize,
    pub disqualified_samples: usize,
    pub evidence_sources: Vec<EvidenceSource>,
    pub diagnostic_code: String,
    pub diagnostic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_classification: Option<VerifiedPaneStateClassification>,
}

/// Evaluate a bounded sequence of pane observations during a wait.
///
/// Enforces immediate abort on permission revocation or pane replacement,
/// disqualifies stale/gapped/disconnected/hidden samples without leaking their
/// text into diagnostics, and prevents unverified text matches or conflicting
/// receipts from completing a verified predicate.
pub fn evaluate_verified_wait(
    input: &VerifiedWaitInput,
) -> Result<VerifiedWaitOutcome, ObservationValidationError> {
    if input.samples.len() > MAX_TIMELINE_SAMPLES {
        return Err(ObservationValidationError::TooManyObservations {
            category: "samples".to_string(),
            count: input.samples.len(),
            max: MAX_TIMELINE_SAMPLES,
        });
    }
    if !input.pattern.is_empty() {
        let _ = pattern_matches_visible_text("", &input.pattern, input.is_regex)?;
    }

    let mut all_sources = BTreeSet::new();
    let mut samples_evaluated = 0usize;
    let mut disqualified_samples = 0usize;
    let mut saw_conflict: Option<VerifiedPaneStateClassification> = None;
    let mut saw_inferred_only: Option<VerifiedPaneStateClassification> = None;
    let mut last_classification: Option<VerifiedPaneStateClassification> = None;

    for sample in &input.samples {
        samples_evaluated += 1;
        let eval_ms = sample.evaluated_at_ms.unwrap_or(input.evaluated_at_ms);
        let cls = classify_verified_pane_state(&PaneStateClassificationInput {
            expected_incarnation: input.expected_incarnation.clone(),
            observed_incarnation: sample.observed_incarnation.clone(),
            interval_started_at_ms: input.interval_started_at_ms,
            observed_at_ms: sample.observed_at_ms,
            evaluated_at_ms: eval_ms,
            max_freshness_ms: input.max_freshness_ms,
            stall_threshold_ms: input.stall_threshold_ms,
            idle_threshold_ms: input.idle_threshold_ms,
            capture: sample.capture.clone(),
            last_output_at_ms: sample.last_output_at_ms,
            last_input_at_ms: sample.last_input_at_ms,
            osc133: sample.osc133.clone(),
            visible_text: sample.visible_text.clone(),
            success_pattern: (!input.pattern.is_empty()).then(|| input.pattern.clone()),
            success_pattern_is_regex: input.is_regex,
            observations: sample.observations.clone(),
        })?;
        for src in &cls.evidence_sources {
            all_sources.insert(*src);
        }

        // 1. Permission revocation immediately aborts the wait with zero text disclosure.
        if cls.progress_state == ProgressAndWaitState::PermissionRevoked {
            let mut sanitized = cls;
            sanitized.inferred_detections.clear();
            return Ok(VerifiedWaitOutcome {
                expected_incarnation: input.expected_incarnation.clone(),
                disposition: WaitDisposition::AbortedPermissionRevoked,
                completed: false,
                satisfies_predicate: false,
                authority: EvidenceAuthority::Unknown,
                samples_evaluated,
                disqualified_samples: disqualified_samples + 1,
                evidence_sources: all_sources.into_iter().collect(),
                diagnostic_code: "permission_revoked".to_string(),
                diagnostic: format!(
                    "wait aborted: observation permission revoked for pane {}",
                    input.expected_incarnation.pane_id
                ),
                final_classification: Some(sanitized),
            });
        }

        // 2. Pane replacement immediately aborts the wait with zero text disclosure.
        if cls.progress_state == ProgressAndWaitState::PaneReplaced {
            let mut sanitized = cls;
            sanitized.inferred_detections.clear();
            return Ok(VerifiedWaitOutcome {
                expected_incarnation: input.expected_incarnation.clone(),
                disposition: WaitDisposition::AbortedPaneReplaced,
                completed: false,
                satisfies_predicate: false,
                authority: EvidenceAuthority::Unknown,
                samples_evaluated,
                disqualified_samples: disqualified_samples + 1,
                evidence_sources: all_sources.into_iter().collect(),
                diagnostic_code: "pane_incarnation_replaced".to_string(),
                diagnostic: format!(
                    "wait aborted: pane {} incarnation was replaced",
                    input.expected_incarnation.pane_id
                ),
                final_classification: Some(sanitized),
            });
        }

        // 3. Stale, clock-skewed, disconnected, or gapped observations are disqualified:
        //    they cannot complete the wait and cannot contribute text to diagnostics.
        if !cls.freshness.is_fresh() || !cls.capture_gaps.is_complete_and_permitted() {
            disqualified_samples += 1;
            let mut sanitized = cls;
            sanitized.inferred_detections.clear();
            last_classification = Some(sanitized);
            continue;
        }

        // 4. Verified success completes the wait ONLY if pattern (when requested)
        //    also matched or no text pattern was required.
        let pattern_satisfied = input.pattern.is_empty()
            || cls
                .inferred_detections
                .iter()
                .any(|d| d.rule_id == "caller.text.success_pattern");
        if cls.satisfies_success_predicate && pattern_satisfied {
            return Ok(VerifiedWaitOutcome {
                expected_incarnation: input.expected_incarnation.clone(),
                disposition: WaitDisposition::CompletedVerified,
                completed: true,
                satisfies_predicate: true,
                authority: EvidenceAuthority::Verified,
                samples_evaluated,
                disqualified_samples,
                evidence_sources: all_sources.into_iter().collect(),
                diagnostic_code: "completed_verified".to_string(),
                diagnostic: "wait satisfied by verified authoritative command outcome".to_string(),
                final_classification: Some(cls),
            });
        }

        // 5. Preserve conflicts — conflicting evidence can NEVER satisfy a success wait.
        if cls.outcome_authority == EvidenceAuthority::Conflicting {
            saw_conflict = Some(cls.clone());
            last_classification = Some(cls);
            continue;
        }

        // 6. Text-only inferred match.
        if matches!(
            cls.command_outcome,
            CommandOutcomeDecision::InferredTextOnly { .. }
        ) {
            if !input.require_verified {
                return Ok(VerifiedWaitOutcome {
                    expected_incarnation: input.expected_incarnation.clone(),
                    disposition: WaitDisposition::CompletedInferred,
                    completed: true,
                    satisfies_predicate: false,
                    authority: EvidenceAuthority::Inferred,
                    samples_evaluated,
                    disqualified_samples,
                    evidence_sources: all_sources.into_iter().collect(),
                    diagnostic_code: "completed_inferred_only".to_string(),
                    diagnostic:
                        "wait matched terminal text only without authoritative verification"
                            .to_string(),
                    final_classification: Some(cls),
                });
            }
            saw_inferred_only = Some(cls.clone());
        }

        last_classification = Some(cls);
    }

    if let Some(conflict_cls) = saw_conflict {
        return Ok(VerifiedWaitOutcome {
            expected_incarnation: input.expected_incarnation.clone(),
            disposition: WaitDisposition::ConflictingOutcome,
            completed: false,
            satisfies_predicate: false,
            authority: EvidenceAuthority::Conflicting,
            samples_evaluated,
            disqualified_samples,
            evidence_sources: all_sources.into_iter().collect(),
            diagnostic_code: "conflicting_evidence".to_string(),
            diagnostic: "wait did not complete: visible text conflicted with authoritative receipt"
                .to_string(),
            final_classification: Some(conflict_cls),
        });
    }

    if let Some(inferred_cls) = saw_inferred_only {
        return Ok(VerifiedWaitOutcome {
            expected_incarnation: input.expected_incarnation.clone(),
            disposition: WaitDisposition::InferredOnlyNotVerified,
            completed: false,
            satisfies_predicate: false,
            authority: EvidenceAuthority::Inferred,
            samples_evaluated,
            disqualified_samples,
            evidence_sources: all_sources.into_iter().collect(),
            diagnostic_code: "inferred_text_only".to_string(),
            diagnostic:
                "wait did not complete: only inferred terminal text matched with no authoritative receipt"
                    .to_string(),
            final_classification: Some(inferred_cls),
        });
    }

    let (diagnostic_code, diagnostic) = if disqualified_samples > 0
        && samples_evaluated == disqualified_samples
    {
        (
            "stale_or_incomplete_observations".to_string(),
            format!(
                "wait timed out: all {disqualified_samples} observation(s) were stale, gapped, or disconnected"
            ),
        )
    } else {
        (
            "wait_timed_out".to_string(),
            format!(
                "wait timed out after {samples_evaluated} observation(s) without verified completion"
            ),
        )
    };

    Ok(VerifiedWaitOutcome {
        expected_incarnation: input.expected_incarnation.clone(),
        disposition: WaitDisposition::TimedOut,
        completed: false,
        satisfies_predicate: false,
        authority: EvidenceAuthority::Unknown,
        samples_evaluated,
        disqualified_samples,
        evidence_sources: all_sources.into_iter().collect(),
        diagnostic_code,
        diagnostic,
        final_classification: last_classification,
    })
}

/// Read and parse a bounded JSON observation payload from disk.
pub fn load_bounded_observation_json<T: for<'de> Deserialize<'de>>(
    path: &Path,
) -> Result<T, ObservationValidationError> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|_| ObservationValidationError::IoError {
            reason: "observation_file_metadata_unreadable".to_string(),
        })?;
    if !meta.is_file() {
        return Err(ObservationValidationError::IoError {
            reason: "observation_path_not_regular_file".to_string(),
        });
    }
    if meta.len() > MAX_OBSERVATION_FILE_BYTES {
        return Err(ObservationValidationError::FileTooLarge {
            bytes: meta.len(),
            max_bytes: MAX_OBSERVATION_FILE_BYTES,
        });
    }
    let raw = std::fs::read_to_string(path).map_err(|_| ObservationValidationError::IoError {
        reason: "observation_file_read_failed".to_string(),
    })?;
    serde_json::from_str(&raw).map_err(|e| ObservationValidationError::ParseError {
        reason: e.to_string(),
    })
}

/// Build an honest live-mux baseline evidence summary for a single pane when no
/// caller observation file was supplied (preserves exact provenance, incarnation,
/// freshness, and capture integrity without fabricating verified command success).
#[must_use]
pub fn build_live_mux_baseline_classification(
    pane_id: u64,
    pane_uuid: Option<String>,
    tab_id: u64,
    window_id: u64,
    observed: bool,
    evaluated_at_ms: u64,
    ipc: Option<&IpcPaneState>,
) -> VerifiedPaneStateClassification {
    let mut incarnation = PaneIncarnation::new(pane_id, 0).with_topology(tab_id, window_id);
    if let Some(uuid) = pane_uuid {
        incarnation = incarnation.with_uuid(uuid);
    }
    let (capture, observed_at_ms, osc133) = if let Some(state) = ipc {
        let obs_ts = state
            .last_status_at
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(evaluated_at_ms);
        let osc = state.live_prompt.as_ref().map(|lp| Osc133Observation {
            shell_state: lp.shell_state,
            last_exit_code: lp.last_exit_code,
            observed_at_ms: obs_ts,
        });
        (
            CaptureGapReport::from_ipc_state(state, true, true),
            obs_ts,
            osc,
        )
    } else {
        (
            CaptureGapReport {
                connected: observed,
                in_gap: false,
                gap_count: 0,
                permission_granted: true,
                pane_visible: true,
                other_tab_active_progress: false,
            },
            evaluated_at_ms,
            None,
        )
    };

    classify_verified_pane_state(&PaneStateClassificationInput {
        expected_incarnation: incarnation,
        observed_incarnation: None,
        interval_started_at_ms: observed_at_ms,
        observed_at_ms,
        evaluated_at_ms,
        max_freshness_ms: DEFAULT_MAX_FRESHNESS_MS,
        stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
        idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        capture,
        last_output_at_ms: None,
        last_input_at_ms: None,
        osc133,
        visible_text: None,
        success_pattern: None,
        success_pattern_is_regex: false,
        observations: CallerObservations::default(),
    })
    .expect("live mux baseline classification uses bounded defaults")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_incarnation() -> PaneIncarnation {
        PaneIncarnation::new(7, 1)
            .with_uuid("pane-uuid-7-gen1")
            .with_topology(2, 1)
    }

    fn base_input(now_ms: u64) -> PaneStateClassificationInput {
        PaneStateClassificationInput {
            expected_incarnation: base_incarnation(),
            observed_incarnation: Some(base_incarnation()),
            interval_started_at_ms: now_ms - 5_000,
            observed_at_ms: now_ms - 500,
            evaluated_at_ms: now_ms,
            max_freshness_ms: DEFAULT_MAX_FRESHNESS_MS,
            stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
            idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
            capture: CaptureGapReport::default(),
            last_output_at_ms: Some(now_ms - 1_000),
            last_input_at_ms: Some(now_ms - 4_000),
            osc133: None,
            visible_text: Some("BUILD SUCCEEDED: 42 passed".to_string()),
            success_pattern: Some("BUILD SUCCEEDED".to_string()),
            success_pattern_is_regex: false,
            observations: CallerObservations::default(),
        }
    }

    #[test]
    fn same_success_text_differs_across_completed_failed_and_missing_job_receipt() {
        let now_ms = 1_700_000_100_000;

        // 1. Completed job receipt (exit 0)
        let mut completed_in = base_input(now_ms);
        completed_in.observations.jobs.push(JobObservation {
            job_id: "job-100".to_string(),
            pane_incarnation: base_incarnation(),
            status: JobReceiptStatus::Completed { exit_code: 0 },
            observed_at_ms: now_ms - 300,
            command_hint: Some("cargo test".to_string()),
        });
        let completed = classify_verified_pane_state(&completed_in).unwrap();

        // 2. Failed job receipt (exit 1)
        let mut failed_in = base_input(now_ms);
        failed_in.observations.jobs.push(JobObservation {
            job_id: "job-100".to_string(),
            pane_incarnation: base_incarnation(),
            status: JobReceiptStatus::Failed {
                exit_code: Some(1),
                reason: Some("assertion failed".to_string()),
            },
            observed_at_ms: now_ms - 300,
            command_hint: Some("cargo test".to_string()),
        });
        let failed = classify_verified_pane_state(&failed_in).unwrap();

        // 3. No job receipt
        let no_job = classify_verified_pane_state(&base_input(now_ms)).unwrap();

        // All three outcomes and authorities must differ!
        assert_ne!(completed.command_outcome, failed.command_outcome);
        assert_ne!(completed.command_outcome, no_job.command_outcome);
        assert_ne!(failed.command_outcome, no_job.command_outcome);
        assert_eq!(completed.outcome_authority, EvidenceAuthority::Verified);
        assert_eq!(failed.outcome_authority, EvidenceAuthority::Conflicting);
        assert_eq!(no_job.outcome_authority, EvidenceAuthority::Inferred);

        // ONLY verified completed job satisfies the success predicate & authorizes action!
        assert!(completed.satisfies_success_predicate);
        assert!(completed.authorizes_action);
        assert!(!failed.satisfies_success_predicate);
        assert!(!failed.authorizes_action);
        assert!(!failed.conflicts.is_empty());
        assert!(!no_job.satisfies_success_predicate);
        assert!(!no_job.authorizes_action);
    }

    #[test]
    fn caller_observation_bounds_reject_excess_entries() {
        let now_ms = 1_700_000_100_000;
        let mut inp = base_input(now_ms);
        for i in 0..=MAX_OBSERVATIONS_PER_CATEGORY {
            inp.observations.jobs.push(JobObservation {
                job_id: format!("job-{i}"),
                pane_incarnation: base_incarnation(),
                status: JobReceiptStatus::Running,
                observed_at_ms: now_ms - 100,
                command_hint: None,
            });
        }
        let err = classify_verified_pane_state(&inp).unwrap_err();
        assert!(matches!(
            err,
            ObservationValidationError::TooManyObservations {
                count: 33,
                max: 32,
                ..
            }
        ));
    }
}
