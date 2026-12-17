//! Recorder retention manager and operational lifecycle engine.
//!
//! Bead: wa-oegrb.3.5 · wiring tracked by ft-y7x56 (GH #172)
//!
//! Implements both:
//! - [`RetentionManager`]: deterministic tier/phase transition selection over
//!   [`SegmentMeta`] (`Active -> Sealed -> Archived -> Purged`) with
//!   checkpoint-hold enforcement.
//! - [`RecorderRetentionEngine`]: the operational, opt-in retention engine
//!   wired to `ft record retention status|preview|sweep|hold|release-hold|
//!   register-reader|release-reader`. It discovers authoritative segment
//!   metadata from the selected `AppendLog` recorder store, validates policy
//!   and backend compatibility (explicitly refusing disabled policies and
//!   unsupported `Rusqlite`/`FrankenSqlite` stores, with a non-destructive
//!   disabled default during migration), separates read-only preview from
//!   explicitly authorized bounded execution, revalidates holds, live readers,
//!   active writers, the newest recovery anchor, and segment contiguity at
//!   application time, and persists recoverable sweep state and decision logs
//!   across interruptions and restarts.
//!
//! The DTOs (`RetentionConfig`,
//! `RetentionError`, `SensitivityTier`, `SegmentPhase`, `SegmentMeta`,
//! `RetentionStats`, `RetentionAuditEvent`, `RetentionAuditType`) live
//! in the leaf crate `frankenterm-core-audit-types`
//! (ft-xcsm0 / ft-8nqx0 Phase 4) so retention contracts can be
//! reviewed independently of the live deletion pipeline. Re-exported
//! below so existing `crate::recorder_retention::*` and
//! `frankenterm_core::recorder_retention::*` paths keep resolving.

pub use frankenterm_core_audit_types::recorder_retention_types::{
    RetentionAuditEvent, RetentionAuditType, RetentionConfig, RetentionError, RetentionStats,
    SegmentMeta, SegmentPhase, SensitivityTier,
};

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read as IoRead, Write as IoWrite};
use std::path::{Path, PathBuf};

use crate::lock::write_file_atomic;
use crate::recorder_storage::RecorderBackendKind;
use crate::recording::{RecorderEvent, RecorderEventPayload, RecorderRedactionLevel};

// =============================================================================
// Retention manager
// =============================================================================

/// Manages segment lifecycle transitions and purge operations.
#[derive(Debug)]
pub struct RetentionManager {
    config: RetentionConfig,
    segments: Vec<SegmentMeta>,
}

/// Result of a retention sweep.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetentionSweepResult {
    /// Segments transitioned to sealed.
    pub sealed: Vec<String>,
    /// Segments transitioned to archived.
    pub archived: Vec<String>,
    /// Segments eligible for purge (pending checkpoint check).
    pub purge_candidates: Vec<String>,
    /// Segments actually purged.
    pub purged: Vec<String>,
    /// Segments blocked from purge by consumer checkpoints.
    pub held: Vec<(String, String)>,
}

impl RetentionManager {
    /// Create a new retention manager.
    pub fn new(config: RetentionConfig) -> Result<Self, RetentionError> {
        config.validate()?;
        Ok(Self {
            config,
            segments: Vec::new(),
        })
    }

    /// Create with default configuration.
    pub fn with_defaults() -> Self {
        Self {
            config: RetentionConfig::default(),
            segments: Vec::new(),
        }
    }

    /// Register a new segment.
    pub fn add_segment(&mut self, meta: SegmentMeta) {
        self.segments.push(meta);
    }

    /// Number of tracked segments.
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Get a segment by ID.
    #[must_use]
    pub fn get_segment(&self, segment_id: &str) -> Option<&SegmentMeta> {
        self.segments.iter().find(|s| s.segment_id == segment_id)
    }

    /// Get a mutable reference to a segment by ID.
    pub fn get_segment_mut(&mut self, segment_id: &str) -> Option<&mut SegmentMeta> {
        self.segments
            .iter_mut()
            .find(|s| s.segment_id == segment_id)
    }

    /// List segments in a given phase.
    #[must_use]
    pub fn segments_in_phase(&self, phase: SegmentPhase) -> Vec<&SegmentMeta> {
        self.segments.iter().filter(|s| s.phase == phase).collect()
    }

    /// List segments by sensitivity tier.
    #[must_use]
    pub fn segments_by_tier(&self, tier: SensitivityTier) -> Vec<&SegmentMeta> {
        self.segments
            .iter()
            .filter(|s| s.sensitivity == tier)
            .collect()
    }

    /// Determine which segments need to roll (active segment exceeded size/time).
    #[must_use]
    pub fn segments_needing_roll(&self, now_ms: u64) -> Vec<&SegmentMeta> {
        self.segments
            .iter()
            .filter(|s| s.should_roll(&self.config, now_ms))
            .collect()
    }

    /// Run a retention sweep: compute eligible transitions and purge candidates.
    ///
    /// `checkpoint_holders` maps segment IDs to consumer names that hold
    /// checkpoint references into that segment. Segments with active holders
    /// cannot be purged.
    pub fn sweep(
        &mut self,
        now_ms: u64,
        checkpoint_holders: &std::collections::HashMap<String, Vec<String>>,
    ) -> RetentionSweepResult {
        let mut result = RetentionSweepResult::default();

        for idx in 0..self.segments.len() {
            loop {
                let target = {
                    let seg = &self.segments[idx];
                    seg.eligible_transition(&self.config, now_ms)
                };
                let Some(target) = target else { break };
                let seg_id = self.segments[idx].segment_id.clone();

                if target == SegmentPhase::Purged {
                    // Check checkpoint holds.
                    if let Some(holders) = checkpoint_holders.get(&seg_id) {
                        if !holders.is_empty() {
                            for h in holders {
                                result.held.push((seg_id.clone(), h.clone()));
                            }
                            result.purge_candidates.push(seg_id);
                            break;
                        }
                    }
                }

                let transitioned = {
                    let seg = &mut self.segments[idx];
                    seg.transition(target, now_ms).is_ok()
                };
                if !transitioned {
                    break;
                }

                match target {
                    SegmentPhase::Sealed => result.sealed.push(seg_id),
                    SegmentPhase::Archived => result.archived.push(seg_id),
                    SegmentPhase::Purged => result.purged.push(seg_id),
                    SegmentPhase::Active => {}
                }

                if target == SegmentPhase::Purged {
                    break;
                }
            }
        }

        result
    }

    /// Total data size across all non-purged segments.
    #[must_use]
    pub fn total_data_bytes(&self) -> u64 {
        self.segments
            .iter()
            .filter(|s| s.phase != SegmentPhase::Purged)
            .map(|s| s.size_bytes)
            .sum()
    }

    /// Total events across all non-purged segments.
    #[must_use]
    pub fn total_events(&self) -> u64 {
        self.segments
            .iter()
            .filter(|s| s.phase != SegmentPhase::Purged)
            .map(|s| s.event_count)
            .sum()
    }

    /// Statistics breakdown by phase.
    #[must_use]
    pub fn stats(&self) -> RetentionStats {
        let mut stats = RetentionStats::default();
        for seg in &self.segments {
            match seg.phase {
                SegmentPhase::Active => {
                    stats.active_count += 1;
                    stats.active_bytes += seg.size_bytes;
                }
                SegmentPhase::Sealed => {
                    stats.sealed_count += 1;
                    stats.sealed_bytes += seg.size_bytes;
                }
                SegmentPhase::Archived => {
                    stats.archived_count += 1;
                    stats.archived_bytes += seg.size_bytes;
                }
                SegmentPhase::Purged => {
                    stats.purged_count += 1;
                }
            }
        }
        stats
    }

    /// Configuration reference.
    #[must_use]
    pub fn config(&self) -> &RetentionConfig {
        &self.config
    }
}

// =============================================================================
// Operational recoverable retention engine (#172 / ft-y7x56)
// =============================================================================

/// Schema version for persisted retention catalog & resumable sweep state.
pub const RECORDER_RETENTION_STATE_SCHEMA_VERSION: &str = "ft.recorder.retention.state.v1";

/// Default upper bound on transitions applied per sweep invocation.
pub const DEFAULT_MAX_TRANSITIONS_PER_SWEEP: usize = 64;

/// Maximum bytes read from a single segment frame during metadata discovery.
const MAX_METADATA_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum bytes read for persisted retention state file.
const MAX_RETENTION_STATE_BYTES: u64 = 16 * 1024 * 1024;

/// Opt-in operational configuration for [`RecorderRetentionEngine`].
///
/// `enabled` defaults to `false` so upgrading or migrating workspaces never
/// enables a destructive retention default automatically.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecorderRetentionEngineConfig {
    /// Selected workspace recorder backend (`AppendLog` supported; `Rusqlite`
    /// and `FrankenSqlite` explicitly rejected as unsupported for segment-file
    /// lifecycle sweeps).
    pub backend: RecorderBackendKind,
    /// Directory containing recorder storage files (`events.log`, sealed segments, `state.json`).
    pub recorder_dir: PathBuf,
    /// Directory containing durable retention catalog (`state.json`) and decision log (`decisions.jsonl`).
    pub retention_state_dir: PathBuf,
    /// Explicit opt-in switch; `false` disables sweeps and transitions safely.
    pub enabled: bool,
    /// Validated governance retention windows (`hot_hours`, `warm_days`, `cold_days`, `t3_max_hours`, `t1_extended_days`).
    pub policy: RetentionConfig,
    /// Maximum segment transitions applied per bounded sweep invocation.
    pub max_transitions_per_sweep: usize,
}

impl RecorderRetentionEngineConfig {
    /// Build a default **disabled** (non-destructive) engine configuration
    /// rooted under `<ft_dir>/recorder-log` and `<ft_dir>/recorder-retention`.
    #[must_use]
    pub fn disabled_from_ft_dir(ft_dir: &Path, backend: RecorderBackendKind) -> Self {
        Self {
            backend,
            recorder_dir: ft_dir.join("recorder-log"),
            retention_state_dir: ft_dir.join("recorder-retention"),
            enabled: false,
            policy: RetentionConfig::default(),
            max_transitions_per_sweep: DEFAULT_MAX_TRANSITIONS_PER_SWEEP,
        }
    }

    /// Derive engine configuration from a loaded workspace `StorageConfig`.
    ///
    /// Keeps retention **disabled** whenever `storage.recorder_max_age_hours == 0`
    /// so migration never enables destructive purges implicitly.
    #[must_use]
    pub fn from_storage_config(ft_dir: &Path, storage: &crate::config::StorageConfig) -> Self {
        let mut cfg = Self::disabled_from_ft_dir(ft_dir, storage.recorder_backend);
        if storage.recorder_max_age_hours > 0 {
            cfg.enabled = true;
            cfg.policy.hot_hours = storage.recorder_max_age_hours.clamp(1, 24);
            let total_days = (storage.recorder_max_age_hours / 24).max(1);
            cfg.policy.warm_days = (total_days / 2).max(1);
            cfg.policy.cold_days = total_days.max(1);
            cfg.policy.t1_extended_days = total_days.min(90);
            cfg.policy.t3_max_hours = storage.recorder_max_age_hours.clamp(1, 24);
            cfg.policy.max_segment_bytes = u64::from(storage.recorder_roll_mb)
                .saturating_mul(1024 * 1024)
                .max(1);
            cfg.policy.max_segment_duration_secs =
                u64::from(storage.recorder_roll_interval_secs).max(1);
        }
        cfg
    }
}

/// Typed errors emitted by [`RecorderRetentionEngine`], distinguishing disabled
/// policies, unsupported backends/combinations, unauthorized execution,
/// interrupted sweeps requiring recovery, and storage/state failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RetentionEngineError {
    PolicyDisabled {
        reason: String,
    },
    UnsupportedBackend {
        backend: String,
        reason: String,
    },
    InvalidPolicy {
        reason: String,
    },
    ExecutionNotAuthorized {
        reason: String,
    },
    InterruptedSweepPending {
        sweep_id: String,
        completed_steps: usize,
        remaining_steps: usize,
    },
    StoreUnavailable {
        reason: String,
    },
    StateCorrupt {
        reason: String,
    },
}

impl RetentionEngineError {
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::PolicyDisabled { .. } => "recorder.retention.policy_disabled",
            Self::UnsupportedBackend { .. } => "recorder.retention.unsupported_backend",
            Self::InvalidPolicy { .. } => "recorder.retention.invalid_policy",
            Self::ExecutionNotAuthorized { .. } => "recorder.retention.execution_not_authorized",
            Self::InterruptedSweepPending { .. } => "recorder.retention.interrupted_sweep_pending",
            Self::StoreUnavailable { .. } => "recorder.retention.store_unavailable",
            Self::StateCorrupt { .. } => "recorder.retention.state_corrupt",
        }
    }
}

impl std::fmt::Display for RetentionEngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PolicyDisabled { reason } => write!(f, "retention policy disabled: {reason}"),
            Self::UnsupportedBackend { backend, reason } => {
                write!(f, "unsupported retention backend '{backend}': {reason}")
            }
            Self::InvalidPolicy { reason } => write!(f, "invalid retention policy: {reason}"),
            Self::ExecutionNotAuthorized { reason } => {
                write!(f, "retention execution not authorized: {reason}")
            }
            Self::InterruptedSweepPending {
                sweep_id,
                completed_steps,
                remaining_steps,
            } => write!(
                f,
                "interrupted retention sweep '{sweep_id}' pending recovery ({completed_steps} completed, {remaining_steps} remaining); re-run with resume"
            ),
            Self::StoreUnavailable { reason } => write!(f, "recorder store unavailable: {reason}"),
            Self::StateCorrupt { reason } => write!(f, "retention state corrupt: {reason}"),
        }
    }
}

impl std::error::Error for RetentionEngineError {}

/// Explicit pinned hold blocking purge of a segment until released.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentHold {
    pub segment_id: String,
    pub holder: String,
    pub reason: String,
    pub created_at_ms: u64,
}

/// Active reader lease pinning a segment or ordinal range during live reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveReaderLease {
    pub reader_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_ordinal: Option<u64>,
    pub registered_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

impl ActiveReaderLease {
    #[must_use]
    pub fn is_active_at(&self, now_ms: u64) -> bool {
        self.expires_at_ms.is_none_or(|expires| now_ms < expires)
    }

    #[must_use]
    pub fn protects_segment(
        &self,
        segment_id: &str,
        end_ordinal: Option<u64>,
        now_ms: u64,
    ) -> bool {
        if !self.is_active_at(now_ms) {
            return false;
        }
        if let Some(ref pinned_id) = self.segment_id {
            if pinned_id == segment_id {
                return true;
            }
        }
        if let (Some(min_ord), Some(seg_end)) = (self.min_ordinal, end_ordinal) {
            if seg_end > min_ord {
                return true;
            }
        }
        false
    }
}

/// Authoritative discovered segment record combining real on-disk `AppendLog`
/// files with persisted lifecycle timestamps (`sealed_at_ms`, `archived_at_ms`, `purged_at_ms`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSegmentRecord {
    pub segment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numeric_segment_id: Option<u64>,
    pub file_name: String,
    pub is_active_log: bool,
    pub sensitivity: SensitivityTier,
    pub phase: SegmentPhase,
    pub start_ordinal: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ordinal: Option<u64>,
    pub size_bytes: u64,
    pub event_count: u64,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purged_at_ms: Option<u64>,
}

impl PersistedSegmentRecord {
    fn to_segment_meta(&self) -> SegmentMeta {
        SegmentMeta {
            segment_id: self.segment_id.clone(),
            sensitivity: self.sensitivity,
            phase: self.phase,
            start_ordinal: self.start_ordinal,
            end_ordinal: self.end_ordinal,
            size_bytes: self.size_bytes,
            created_at_ms: self.created_at_ms,
            sealed_at_ms: self.sealed_at_ms,
            archived_at_ms: self.archived_at_ms,
            purged_at_ms: self.purged_at_ms,
            event_count: self.event_count,
        }
    }
}

/// One planned transition selected by `RetentionManager`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedSegmentTransition {
    pub segment_id: String,
    pub file_name: String,
    pub from_phase: SegmentPhase,
    pub to_phase: SegmentPhase,
    pub sensitivity: SensitivityTier,
}

/// Explanation for why a segment was NOT transitioned or purged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldSegmentReport {
    pub segment_id: String,
    pub file_name: String,
    pub phase: SegmentPhase,
    pub attempted_phase: SegmentPhase,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
}

/// Outcome recorded for one sweep step in durable `decisions.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionDecisionOutcome {
    Applied,
    DeferredAtApplicationTime,
    Interrupted,
    Recovered,
    PolicyDisabled,
    UnsupportedBackend,
}

/// Append-only audit/decision record persisted to `<retention_state_dir>/decisions.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionDecisionRecord {
    pub sweep_id: String,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_phase: Option<SegmentPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_phase: Option<SegmentPhase>,
    pub outcome: RetentionDecisionOutcome,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
}

/// Status of an in-flight resumable sweep checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepCheckpointStatus {
    InProgress,
    Interrupted,
    Completed,
}

/// Durable checkpoint persisted before and after every single segment transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightSweepState {
    pub sweep_id: String,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    pub status: SweepCheckpointStatus,
    pub planned_steps: Vec<PlannedSegmentTransition>,
    pub next_step_index: usize,
    pub completed_steps: Vec<PlannedSegmentTransition>,
    pub deferred_steps: Vec<HeldSegmentReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetentionCatalogFile {
    schema_version: String,
    #[serde(default)]
    next_sweep_seq: u64,
    #[serde(default)]
    segments: BTreeMap<String, PersistedSegmentRecord>,
    #[serde(default)]
    holds: Vec<SegmentHold>,
    #[serde(default)]
    active_readers: Vec<ActiveReaderLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_sweep: Option<InFlightSweepState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_completed_sweep_id: Option<String>,
}

impl Default for RetentionCatalogFile {
    fn default() -> Self {
        Self {
            schema_version: RECORDER_RETENTION_STATE_SCHEMA_VERSION.to_string(),
            next_sweep_seq: 1,
            segments: BTreeMap::new(),
            holds: Vec::new(),
            active_readers: Vec::new(),
            active_sweep: None,
            last_completed_sweep_id: None,
        }
    }
}

/// Read-only status summary of the retention subsystem for CLI/operator reporting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionStatusReport {
    pub backend: String,
    pub backend_supported: bool,
    pub policy_enabled: bool,
    pub policy_valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_reason: Option<String>,
    pub active_writer_detected: bool,
    pub segment_count: usize,
    pub holds: Vec<SegmentHold>,
    pub active_readers: Vec<ActiveReaderLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_sweep: Option<InFlightSweepState>,
    pub segments: Vec<PersistedSegmentRecord>,
}

/// Read-only preview of what an authorized sweep at `now_ms` would select.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionSweepPreview {
    pub backend: String,
    pub evaluated_at_ms: u64,
    pub active_writer_detected: bool,
    pub segments: Vec<PersistedSegmentRecord>,
    pub eligible_transitions: Vec<PlannedSegmentTransition>,
    pub held_segments: Vec<HeldSegmentReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_interrupted_sweep: Option<InFlightSweepState>,
}

/// Options controlling authorized bounded resumable sweep execution.
#[derive(Debug, Clone)]
pub struct RetentionSweepOptions {
    /// Explicit authorization gate (`false` fails closed; never mutates).
    pub authorized: bool,
    /// Evaluation timestamp in ms since epoch.
    pub now_ms: u64,
    /// Explicitly resume a pending interrupted sweep instead of starting fresh.
    pub resume: bool,
    /// Upper bound on transitions processed during this call (0 -> config default).
    pub max_transitions: usize,
    /// Optional deterministic interruption hook: stop and checkpoint as
    /// `Interrupted` after applying this many planned steps (for crash/restart tests).
    pub interrupt_after_steps: Option<usize>,
}

impl RetentionSweepOptions {
    #[must_use]
    pub fn authorized_at(now_ms: u64) -> Self {
        Self {
            authorized: true,
            now_ms,
            resume: false,
            max_transitions: DEFAULT_MAX_TRANSITIONS_PER_SWEEP,
            interrupt_after_steps: None,
        }
    }
}

/// Outcome returned by an authorized [`RecorderRetentionEngine::execute_sweep`] call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionSweepExecutionReport {
    pub sweep_id: String,
    pub resumed: bool,
    pub interrupted: bool,
    pub applied_transitions: Vec<PlannedSegmentTransition>,
    pub deferred_at_application: Vec<HeldSegmentReport>,
    pub remaining_steps: usize,
    pub total_planned_steps: usize,
    pub total_completed_steps: usize,
}

fn parse_append_log_sealed_name(log_name: &str, file_name: &str) -> Option<(u64, u64, u64)> {
    let rest = file_name.strip_prefix(log_name)?.strip_prefix('.')?;
    let (segment, range) = rest.split_once('.')?;
    let (first, end) = range.split_once('-')?;
    let is_20_digits = |part: &str| part.len() == 20 && part.bytes().all(|b| b.is_ascii_digit());
    if !(is_20_digits(segment) && is_20_digits(first) && is_20_digits(end)) {
        return None;
    }
    let parsed = (
        segment.parse::<u64>().ok()?,
        first.parse::<u64>().ok()?,
        end.parse::<u64>().ok()?,
    );
    (parsed.1 < parsed.2).then_some(parsed)
}

fn inspect_segment_frames(
    path: &Path,
) -> Result<(u64, Option<u64>, Option<u64>, SensitivityTier), RetentionEngineError> {
    let mut file = File::open(path).map_err(|_| RetentionEngineError::StoreUnavailable {
        reason: "segment_open_failed".to_string(),
    })?;
    let file_len = file
        .metadata()
        .map_err(|_| RetentionEngineError::StoreUnavailable {
            reason: "segment_metadata_failed".to_string(),
        })?
        .len();
    let mut offset = 0u64;
    let mut count = 0u64;
    let mut earliest_ts: Option<u64> = None;
    let mut latest_ts: Option<u64> = None;
    let mut strictest_tier = SensitivityTier::T1Standard;

    while offset < file_len {
        let mut len_buf = [0u8; 4];
        file.read_exact(&mut len_buf)
            .map_err(|_| RetentionEngineError::StoreUnavailable {
                reason: "segment_header_truncated".to_string(),
            })?;
        let payload_len = u32::from_le_bytes(len_buf) as usize;
        if payload_len == 0 || payload_len > MAX_METADATA_FRAME_BYTES {
            return Err(RetentionEngineError::StoreUnavailable {
                reason: "segment_frame_length_invalid".to_string(),
            });
        }
        let mut payload = vec![0u8; payload_len];
        file.read_exact(&mut payload)
            .map_err(|_| RetentionEngineError::StoreUnavailable {
                reason: "segment_payload_truncated".to_string(),
            })?;
        let event: RecorderEvent = serde_json::from_slice(&payload).map_err(|_| {
            RetentionEngineError::StoreUnavailable {
                reason: "segment_event_decode_failed".to_string(),
            }
        })?;
        earliest_ts = Some(match earliest_ts {
            Some(prev) => prev.min(event.occurred_at_ms),
            None => event.occurred_at_ms,
        });
        latest_ts = Some(match latest_ts {
            Some(prev) => prev.max(event.occurred_at_ms),
            None => event.occurred_at_ms,
        });
        let event_tier = match &event.payload {
            RecorderEventPayload::IngressText { redaction, .. }
            | RecorderEventPayload::EgressOutput { redaction, .. } => match redaction {
                RecorderRedactionLevel::None => SensitivityTier::T1Standard,
                RecorderRedactionLevel::Partial => SensitivityTier::T2Sensitive,
                RecorderRedactionLevel::Full => SensitivityTier::T3Restricted,
            },
            RecorderEventPayload::ControlMarker { .. }
            | RecorderEventPayload::LifecycleMarker { .. } => SensitivityTier::T1Standard,
        };
        if event_tier > strictest_tier {
            strictest_tier = event_tier;
        }
        count = count.saturating_add(1);
        offset = offset.saturating_add(4 + payload_len as u64);
    }

    Ok((count, earliest_ts, latest_ts, strictest_tier))
}

/// Probe whether a live `AppendLogRecorderStorage` writer currently holds its
/// exclusive advisory lock on `events.log`, `state.tmp.lock`, or `state.json`.
fn probe_active_writer_lock(recorder_dir: &Path) -> bool {
    for candidate in ["events.log", "state.tmp.lock", "state.json"] {
        let path = recorder_dir.join(candidate);
        let Ok(file) = File::open(&path) else {
            continue;
        };
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                let _ = fs2::FileExt::unlock(&file);
            }
            Err(_) => return true,
        }
    }
    false
}

/// Read-only view of consumer checkpoints persisted by `AppendLogRecorderStorage`
/// in `<recorder_dir>/state.json`, mapping `consumer_id -> upto_offset.ordinal`.
fn read_storage_checkpoints(recorder_dir: &Path) -> Vec<(String, u64)> {
    let path = recorder_dir.join("state.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(map) = val
        .get("checkpoints")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(map.len());
    for (consumer_id, entry) in map {
        let ordinal = entry
            .get("upto_offset")
            .and_then(|o| o.get("ordinal"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        out.push((consumer_id.clone(), ordinal));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Authoritative, policy-bound, recoverable recorder retention engine backed by
/// the real `AppendLog` recorder directory and `RetentionManager`.
pub struct RecorderRetentionEngine {
    config: RecorderRetentionEngineConfig,
}

impl RecorderRetentionEngine {
    /// Create a retention engine for the given configuration.
    #[must_use]
    pub fn new(config: RecorderRetentionEngineConfig) -> Self {
        Self { config }
    }

    /// Access the engine configuration.
    #[must_use]
    pub fn config(&self) -> &RecorderRetentionEngineConfig {
        &self.config
    }

    fn state_path(&self) -> PathBuf {
        self.config.retention_state_dir.join("state.json")
    }

    fn decisions_path(&self) -> PathBuf {
        self.config.retention_state_dir.join("decisions.jsonl")
    }

    fn validate_supported_backend(&self) -> Result<(), RetentionEngineError> {
        match self.config.backend {
            RecorderBackendKind::AppendLog => Ok(()),
            RecorderBackendKind::Rusqlite => Err(RetentionEngineError::UnsupportedBackend {
                backend: "rusqlite".to_string(),
                reason: "rusqlite uses monolithic DB byte-budget pruning, not sealed segment lifecycle transitions; use append_log for segment retention windows".to_string(),
            }),
            RecorderBackendKind::FrankenSqlite => Err(RetentionEngineError::UnsupportedBackend {
                backend: "frankensqlite".to_string(),
                reason: "frankensqlite recorder backend is not wired".to_string(),
            }),
        }
    }

    fn validate_policy_ready(&self) -> Result<(), RetentionEngineError> {
        self.validate_supported_backend()?;
        if !self.config.enabled {
            return Err(RetentionEngineError::PolicyDisabled {
                reason: "recorder segment retention policy is disabled (opt-in required so migration never purges recordings by default)".to_string(),
            });
        }
        self.config
            .policy
            .validate()
            .map_err(|err| RetentionEngineError::InvalidPolicy {
                reason: err.to_string(),
            })?;
        Ok(())
    }

    fn load_catalog(&self) -> Result<RetentionCatalogFile, RetentionEngineError> {
        let path = self.state_path();
        match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RetentionCatalogFile::default());
            }
            Err(_) => {
                return Err(RetentionEngineError::StateCorrupt {
                    reason: "retention_state_metadata_unreadable".to_string(),
                });
            }
            Ok(meta) => {
                if !meta.is_file() || meta.len() > MAX_RETENTION_STATE_BYTES {
                    return Err(RetentionEngineError::StateCorrupt {
                        reason: "retention_state_file_invalid".to_string(),
                    });
                }
            }
        }
        let raw =
            std::fs::read_to_string(&path).map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_state_read_failed".to_string(),
            })?;
        let catalog: RetentionCatalogFile =
            serde_json::from_str(&raw).map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_state_corrupt_json".to_string(),
            })?;
        if catalog.schema_version != RECORDER_RETENTION_STATE_SCHEMA_VERSION {
            return Err(RetentionEngineError::StateCorrupt {
                reason: "retention_state_unsupported_schema".to_string(),
            });
        }
        Ok(catalog)
    }

    fn save_catalog(&self, catalog: &RetentionCatalogFile) -> Result<(), RetentionEngineError> {
        std::fs::create_dir_all(&self.config.retention_state_dir).map_err(|_| {
            RetentionEngineError::StateCorrupt {
                reason: "retention_state_dir_create_failed".to_string(),
            }
        })?;
        let bytes =
            serde_json::to_vec_pretty(catalog).map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_state_serialize_failed".to_string(),
            })?;
        write_file_atomic(&self.state_path(), &bytes).map_err(|_| {
            RetentionEngineError::StateCorrupt {
                reason: "retention_state_persist_failed".to_string(),
            }
        })?;
        Ok(())
    }

    fn append_decision(
        &self,
        record: &RetentionDecisionRecord,
    ) -> Result<(), RetentionEngineError> {
        std::fs::create_dir_all(&self.config.retention_state_dir).map_err(|_| {
            RetentionEngineError::StateCorrupt {
                reason: "retention_state_dir_create_failed".to_string(),
            }
        })?;
        let mut line =
            serde_json::to_string(record).map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_decision_serialize_failed".to_string(),
            })?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.decisions_path())
            .map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_decisions_open_failed".to_string(),
            })?;
        file.write_all(line.as_bytes())
            .map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_decisions_write_failed".to_string(),
            })?;
        file.sync_all()
            .map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_decisions_sync_failed".to_string(),
            })?;
        Ok(())
    }

    /// Read all persisted decision records from `decisions.jsonl`.
    pub fn read_decisions(&self) -> Result<Vec<RetentionDecisionRecord>, RetentionEngineError> {
        let path = self.decisions_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw =
            std::fs::read_to_string(&path).map_err(|_| RetentionEngineError::StateCorrupt {
                reason: "retention_decisions_read_failed".to_string(),
            })?;
        let mut records = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let rec: RetentionDecisionRecord =
                serde_json::from_str(line).map_err(|_| RetentionEngineError::StateCorrupt {
                    reason: "retention_decisions_corrupt_json".to_string(),
                })?;
            records.push(rec);
        }
        Ok(records)
    }

    /// Register a durable pinned hold on `segment_id` blocking purge until released.
    pub fn add_hold(
        &self,
        segment_id: impl Into<String>,
        holder: impl Into<String>,
        reason: impl Into<String>,
        now_ms: u64,
    ) -> Result<SegmentHold, RetentionEngineError> {
        let mut catalog = self.load_catalog()?;
        let hold = SegmentHold {
            segment_id: segment_id.into(),
            holder: holder.into(),
            reason: reason.into(),
            created_at_ms: now_ms,
        };
        catalog
            .holds
            .retain(|h| !(h.segment_id == hold.segment_id && h.holder == hold.holder));
        catalog.holds.push(hold.clone());
        self.save_catalog(&catalog)?;
        Ok(hold)
    }

    /// Release a previously registered pinned hold.
    pub fn release_hold(
        &self,
        segment_id: &str,
        holder: &str,
    ) -> Result<bool, RetentionEngineError> {
        let mut catalog = self.load_catalog()?;
        let before = catalog.holds.len();
        catalog
            .holds
            .retain(|h| !(h.segment_id == segment_id && h.holder == holder));
        let removed = catalog.holds.len() < before;
        if removed {
            self.save_catalog(&catalog)?;
        }
        Ok(removed)
    }

    /// Register an active reader lease protecting a segment or ordinal range.
    pub fn register_reader(
        &self,
        lease: ActiveReaderLease,
    ) -> Result<ActiveReaderLease, RetentionEngineError> {
        let mut catalog = self.load_catalog()?;
        catalog
            .active_readers
            .retain(|r| r.reader_id != lease.reader_id);
        catalog.active_readers.push(lease.clone());
        self.save_catalog(&catalog)?;
        Ok(lease)
    }

    /// Release an active reader lease.
    pub fn release_reader(&self, reader_id: &str) -> Result<bool, RetentionEngineError> {
        let mut catalog = self.load_catalog()?;
        let before = catalog.active_readers.len();
        catalog.active_readers.retain(|r| r.reader_id != reader_id);
        let removed = catalog.active_readers.len() < before;
        if removed {
            self.save_catalog(&catalog)?;
        }
        Ok(removed)
    }

    /// Discover authoritative segment metadata from the real on-disk `AppendLog`
    /// directory, reconciled with durable lifecycle timestamps in `catalog`.
    fn discover_segments(
        &self,
        catalog: &RetentionCatalogFile,
        now_ms: u64,
    ) -> Result<Vec<PersistedSegmentRecord>, RetentionEngineError> {
        if !self.config.recorder_dir.is_dir() {
            return Err(RetentionEngineError::StoreUnavailable {
                reason: "recorder_dir_missing".to_string(),
            });
        }
        if self.config.recorder_dir.join("events.log.rolling").exists() {
            return Err(RetentionEngineError::StoreUnavailable {
                reason: "append_log_rotation_in_progress".to_string(),
            });
        }

        let mut sealed_raw: Vec<(u64, u64, u64, String, PathBuf, u64)> = Vec::new();
        let entries = std::fs::read_dir(&self.config.recorder_dir).map_err(|_| {
            RetentionEngineError::StoreUnavailable {
                reason: "recorder_dir_unreadable".to_string(),
            }
        })?;
        for entry in entries {
            let entry = entry.map_err(|_| RetentionEngineError::StoreUnavailable {
                reason: "recorder_dir_entry_failed".to_string(),
            })?;
            let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some((seg_num, first_ord, end_ord)) =
                parse_append_log_sealed_name("events.log", &file_name)
            else {
                continue;
            };
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|_| {
                RetentionEngineError::StoreUnavailable {
                    reason: "segment_metadata_failed".to_string(),
                }
            })?;
            if !meta.is_file() {
                continue;
            }
            sealed_raw.push((seg_num, first_ord, end_ord, file_name, path, meta.len()));
        }
        sealed_raw.sort_by_key(|item| item.0);

        // Enforce contiguous sealed segments before making any lifecycle decision.
        for pair in sealed_raw.windows(2) {
            if pair[0].0.checked_add(1) != Some(pair[1].0) || pair[0].2 != pair[1].1 {
                return Err(RetentionEngineError::StoreUnavailable {
                    reason: "append_log_noncontiguous_segments".to_string(),
                });
            }
        }

        let mut discovered = Vec::with_capacity(sealed_raw.len() + 1);
        for (seg_num, first_ord, end_ord, file_name, path, size_bytes) in &sealed_raw {
            let segment_id = format!("seg-{seg_num:020}");
            let (event_count, earliest_ts, latest_ts, sensitivity) = inspect_segment_frames(path)?;
            let prior = catalog.segments.get(&segment_id);
            let created_at_ms = earliest_ts
                .or_else(|| prior.map(|p| p.created_at_ms))
                .unwrap_or(now_ms);
            let phase = prior
                .map(|p| p.phase)
                .filter(|p| matches!(p, SegmentPhase::Sealed | SegmentPhase::Archived))
                .unwrap_or(SegmentPhase::Sealed);
            let sealed_at_ms = prior
                .and_then(|p| p.sealed_at_ms)
                .or(latest_ts)
                .or(Some(created_at_ms));
            let archived_at_ms = if phase == SegmentPhase::Archived {
                prior.and_then(|p| p.archived_at_ms).or(Some(created_at_ms))
            } else {
                None
            };
            discovered.push(PersistedSegmentRecord {
                segment_id,
                numeric_segment_id: Some(*seg_num),
                file_name: file_name.clone(),
                is_active_log: false,
                sensitivity,
                phase,
                start_ordinal: *first_ord,
                end_ordinal: Some(*end_ord),
                size_bytes: *size_bytes,
                event_count,
                created_at_ms,
                sealed_at_ms,
                archived_at_ms,
                purged_at_ms: None,
            });
        }

        let active_path = self.config.recorder_dir.join("events.log");
        if active_path.is_file() {
            let meta = std::fs::symlink_metadata(&active_path).map_err(|_| {
                RetentionEngineError::StoreUnavailable {
                    reason: "active_log_metadata_failed".to_string(),
                }
            })?;
            let (event_count, earliest_ts, _latest_ts, sensitivity) =
                inspect_segment_frames(&active_path)?;
            let active_start = sealed_raw.last().map_or(0, |last| last.2);
            let active_end = if event_count > 0 {
                Some(active_start.saturating_add(event_count))
            } else {
                None
            };
            let prior = catalog.segments.get("active");
            let created_at_ms = earliest_ts
                .or_else(|| prior.map(|p| p.created_at_ms))
                .unwrap_or(now_ms);
            discovered.push(PersistedSegmentRecord {
                segment_id: "active".to_string(),
                numeric_segment_id: None,
                file_name: "events.log".to_string(),
                is_active_log: true,
                sensitivity,
                phase: SegmentPhase::Active,
                start_ordinal: active_start,
                end_ordinal: active_end,
                size_bytes: meta.len(),
                event_count,
                created_at_ms,
                sealed_at_ms: None,
                archived_at_ms: None,
                purged_at_ms: None,
            });
        }

        Ok(discovered)
    }

    fn build_checkpoint_holders(
        &self,
        catalog: &RetentionCatalogFile,
        segments: &[PersistedSegmentRecord],
        now_ms: u64,
    ) -> HashMap<String, Vec<String>> {
        let mut holders: HashMap<String, Vec<String>> = HashMap::new();
        for hold in &catalog.holds {
            holders
                .entry(hold.segment_id.clone())
                .or_default()
                .push(format!("pinned_hold:{}", hold.holder));
        }
        let storage_checkpoints = read_storage_checkpoints(&self.config.recorder_dir);
        for seg in segments {
            for reader in &catalog.active_readers {
                if reader.protects_segment(&seg.segment_id, seg.end_ordinal, now_ms) {
                    holders
                        .entry(seg.segment_id.clone())
                        .or_default()
                        .push(format!("active_reader:{}", reader.reader_id));
                }
            }
            for (consumer_id, upto_ordinal) in &storage_checkpoints {
                if seg.end_ordinal.is_some_and(|end| end > *upto_ordinal) {
                    holders
                        .entry(seg.segment_id.clone())
                        .or_default()
                        .push(format!("consumer_checkpoint:{consumer_id}"));
                }
            }
        }
        holders
    }

    /// Compute the authoritative plan using [`RetentionManager::new`] plus
    /// `AppendLog` safety barriers (active writer, newest sealed recovery
    /// anchor, and prefix-contiguous purge ordering).
    fn plan_transitions(
        &self,
        catalog: &RetentionCatalogFile,
        segments: &[PersistedSegmentRecord],
        active_writer: bool,
        now_ms: u64,
    ) -> Result<(Vec<PlannedSegmentTransition>, Vec<HeldSegmentReport>), RetentionEngineError> {
        let mut manager = RetentionManager::new(self.config.policy.clone()).map_err(|err| {
            RetentionEngineError::InvalidPolicy {
                reason: err.to_string(),
            }
        })?;
        for seg in segments {
            manager.add_segment(seg.to_segment_meta());
        }
        let checkpoint_holders = self.build_checkpoint_holders(catalog, segments, now_ms);
        let sweep_res = manager.sweep(now_ms, &checkpoint_holders);

        let seg_by_id: HashMap<&str, &PersistedSegmentRecord> = segments
            .iter()
            .map(|s| (s.segment_id.as_str(), s))
            .collect();
        let newest_sealed_id = segments
            .iter()
            .filter(|s| !s.is_active_log)
            .max_by_key(|s| s.numeric_segment_id.unwrap_or(0))
            .map(|s| s.segment_id.clone());

        let mut planned = Vec::new();
        let mut held = Vec::new();

        // 1. Report checkpoint/reader holds observed by RetentionManager.
        for (seg_id, holder) in &sweep_res.held {
            if let Some(seg) = seg_by_id.get(seg_id.as_str()) {
                held.push(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: if holder.starts_with("active_reader:") {
                        "active_reader".to_string()
                    } else if holder.starts_with("consumer_checkpoint:") {
                        "consumer_checkpoint".to_string()
                    } else {
                        "pinned_hold".to_string()
                    },
                    holder: Some(holder.clone()),
                });
            }
        }

        // 2. Active segment protection (active writer / non-destructive active log).
        for seg_id in &sweep_res.sealed {
            if let Some(seg) = seg_by_id.get(seg_id.as_str()) {
                if seg.is_active_log {
                    held.push(HeldSegmentReport {
                        segment_id: seg.segment_id.clone(),
                        file_name: seg.file_name.clone(),
                        phase: seg.phase,
                        attempted_phase: SegmentPhase::Sealed,
                        reason: if active_writer {
                            "active_writer".to_string()
                        } else {
                            "active_log_managed_by_writer".to_string()
                        },
                        holder: active_writer.then(|| "active_writer".to_string()),
                    });
                }
            }
        }

        // 3. Non-destructive Sealed -> Archived transitions (safe for any sealed segment).
        for seg_id in &sweep_res.archived {
            if let Some(seg) = seg_by_id.get(seg_id.as_str()) {
                if !seg.is_active_log && seg.phase == SegmentPhase::Sealed {
                    planned.push(PlannedSegmentTransition {
                        segment_id: seg.segment_id.clone(),
                        file_name: seg.file_name.clone(),
                        from_phase: SegmentPhase::Sealed,
                        to_phase: SegmentPhase::Archived,
                        sensitivity: seg.sensitivity,
                    });
                }
            }
        }

        // 4. Destructive Archived -> Purged transitions: MUST preserve newest sealed
        // recovery anchor and strict oldest-prefix contiguity for AppendLogEventReader.
        let purge_eligible_set: std::collections::HashSet<&str> =
            sweep_res.purged.iter().map(String::as_str).collect();
        let mut sealed_ordered: Vec<&PersistedSegmentRecord> =
            segments.iter().filter(|s| !s.is_active_log).collect();
        sealed_ordered.sort_by_key(|s| s.numeric_segment_id.unwrap_or(0));

        let mut prefix_blocked_by: Option<String> = None;
        for seg in sealed_ordered {
            let wants_purge = purge_eligible_set.contains(seg.segment_id.as_str());
            if !wants_purge {
                // Any non-purged segment stops prefix purging of all newer sealed segments.
                if prefix_blocked_by.is_none() {
                    prefix_blocked_by = Some(seg.segment_id.clone());
                }
                continue;
            }
            if newest_sealed_id.as_deref() == Some(seg.segment_id.as_str()) {
                held.push(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "recovery_anchor".to_string(),
                    holder: Some("append_log_recovery_anchor".to_string()),
                });
                if prefix_blocked_by.is_none() {
                    prefix_blocked_by = Some(seg.segment_id.clone());
                }
                continue;
            }
            if let Some(ref blocker) = prefix_blocked_by {
                held.push(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "contiguity_barrier".to_string(),
                    holder: Some(blocker.clone()),
                });
                continue;
            }

            // If segment transitioned Sealed -> Archived -> Purged in one pass, the
            // Sealed -> Archived step was already pushed above; now push Archived -> Purged.
            planned.push(PlannedSegmentTransition {
                segment_id: seg.segment_id.clone(),
                file_name: seg.file_name.clone(),
                from_phase: SegmentPhase::Archived,
                to_phase: SegmentPhase::Purged,
                sensitivity: seg.sensitivity,
            });
        }

        Ok((planned, held))
    }

    /// Inspect current retention status without mutating storage or state.
    pub fn status(&self, now_ms: u64) -> Result<RetentionStatusReport, RetentionEngineError> {
        let catalog = self.load_catalog()?;
        let backend_check = self.validate_supported_backend();
        let policy_valid = self.config.policy.validate().is_ok();
        let active_writer = probe_active_writer_lock(&self.config.recorder_dir);

        let (backend_supported, status_reason, segments) = match backend_check {
            Err(err) => (false, Some(err.to_string()), Vec::new()),
            Ok(()) => {
                let segs = if self.config.recorder_dir.is_dir() {
                    self.discover_segments(&catalog, now_ms)?
                } else {
                    Vec::new()
                };
                let reason = if !self.config.enabled {
                    Some("policy_disabled".to_string())
                } else if !policy_valid {
                    Some("invalid_policy".to_string())
                } else if catalog.active_sweep.is_some() {
                    Some("interrupted_sweep_pending".to_string())
                } else {
                    None
                };
                (true, reason, segs)
            }
        };

        Ok(RetentionStatusReport {
            backend: self.config.backend.to_string(),
            backend_supported,
            policy_enabled: self.config.enabled,
            policy_valid,
            status_reason,
            active_writer_detected: active_writer,
            segment_count: segments.len(),
            holds: catalog.holds,
            active_readers: catalog
                .active_readers
                .into_iter()
                .filter(|r| r.is_active_at(now_ms))
                .collect(),
            interrupted_sweep: catalog.active_sweep,
            segments,
        })
    }

    /// Read-only preview of eligible segment transitions and active holds at `now_ms`.
    pub fn preview_sweep(
        &self,
        now_ms: u64,
    ) -> Result<RetentionSweepPreview, RetentionEngineError> {
        self.validate_policy_ready()?;
        let catalog = self.load_catalog()?;
        let segments = self.discover_segments(&catalog, now_ms)?;
        let active_writer = probe_active_writer_lock(&self.config.recorder_dir);
        let (eligible_transitions, held_segments) =
            self.plan_transitions(&catalog, &segments, active_writer, now_ms)?;
        Ok(RetentionSweepPreview {
            backend: self.config.backend.to_string(),
            evaluated_at_ms: now_ms,
            active_writer_detected: active_writer,
            segments,
            eligible_transitions,
            held_segments,
            pending_interrupted_sweep: catalog.active_sweep,
        })
    }

    /// Revalidate whether `step` is still permitted at application time against
    /// fresh disk state (catching holds/readers/writers introduced between
    /// selection and application).
    fn revalidate_step_at_application(
        &self,
        step: &PlannedSegmentTransition,
        catalog: &RetentionCatalogFile,
        segments: &[PersistedSegmentRecord],
        now_ms: u64,
    ) -> Option<HeldSegmentReport> {
        let Some(seg) = segments.iter().find(|s| s.segment_id == step.segment_id) else {
            return Some(HeldSegmentReport {
                segment_id: step.segment_id.clone(),
                file_name: step.file_name.clone(),
                phase: step.from_phase,
                attempted_phase: step.to_phase,
                reason: "segment_no_longer_present".to_string(),
                holder: None,
            });
        };

        if seg.is_active_log {
            return Some(HeldSegmentReport {
                segment_id: seg.segment_id.clone(),
                file_name: seg.file_name.clone(),
                phase: seg.phase,
                attempted_phase: step.to_phase,
                reason: "active_writer".to_string(),
                holder: Some("active_writer".to_string()),
            });
        }

        if step.to_phase == SegmentPhase::Purged {
            // 1. Re-check explicit pinned holds on disk.
            if let Some(hold) = catalog
                .holds
                .iter()
                .find(|h| h.segment_id == seg.segment_id)
            {
                return Some(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "pinned_hold".to_string(),
                    holder: Some(format!("pinned_hold:{}", hold.holder)),
                });
            }
            // 2. Re-check live active readers on disk.
            if let Some(reader) = catalog
                .active_readers
                .iter()
                .find(|r| r.protects_segment(&seg.segment_id, seg.end_ordinal, now_ms))
            {
                return Some(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "active_reader".to_string(),
                    holder: Some(format!("active_reader:{}", reader.reader_id)),
                });
            }
            // 2b. Re-check committed AppendLog consumer checkpoints in state.json.
            if let Some((consumer_id, _)) = read_storage_checkpoints(&self.config.recorder_dir)
                .into_iter()
                .find(|(_, upto_ordinal)| seg.end_ordinal.is_some_and(|end| end > *upto_ordinal))
            {
                return Some(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "consumer_checkpoint".to_string(),
                    holder: Some(format!("consumer_checkpoint:{consumer_id}")),
                });
            }
            // 3. Re-check newest sealed recovery anchor.
            let mut sealed_ordered: Vec<&PersistedSegmentRecord> =
                segments.iter().filter(|s| !s.is_active_log).collect();
            sealed_ordered.sort_by_key(|s| s.numeric_segment_id.unwrap_or(0));
            if sealed_ordered
                .last()
                .is_some_and(|last| last.segment_id == seg.segment_id)
            {
                return Some(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "recovery_anchor".to_string(),
                    holder: Some("append_log_recovery_anchor".to_string()),
                });
            }
            // 4. Re-check strict oldest-prefix contiguity: segment being purged MUST
            // be the current oldest sealed segment on disk so no hole is created.
            if sealed_ordered
                .first()
                .is_some_and(|oldest| oldest.segment_id != seg.segment_id)
            {
                let blocker = sealed_ordered
                    .first()
                    .map(|oldest| oldest.segment_id.clone());
                return Some(HeldSegmentReport {
                    segment_id: seg.segment_id.clone(),
                    file_name: seg.file_name.clone(),
                    phase: seg.phase,
                    attempted_phase: SegmentPhase::Purged,
                    reason: "contiguity_barrier".to_string(),
                    holder: blocker,
                });
            }
        }

        None
    }

    /// Execute an explicitly authorized, bounded, recoverable retention sweep.
    ///
    /// Persists durable sweep progress before and after each transition and
    /// revalidates holds, live readers, recovery anchor, and contiguity at
    /// application time.
    pub fn execute_sweep(
        &self,
        opts: RetentionSweepOptions,
    ) -> Result<RetentionSweepExecutionReport, RetentionEngineError> {
        self.validate_policy_ready()?;
        if !opts.authorized {
            return Err(RetentionEngineError::ExecutionNotAuthorized {
                reason: "retention sweep requires explicit authorization (--apply); run preview for read-only inspection".to_string(),
            });
        }
        let max_steps = if opts.max_transitions == 0 {
            self.config.max_transitions_per_sweep.max(1)
        } else {
            opts.max_transitions
        };

        let mut catalog = self.load_catalog()?;
        let segments_initial = self.discover_segments(&catalog, opts.now_ms)?;
        // Refresh catalog segment entries for discovered segments before sweeping.
        for seg in &segments_initial {
            catalog
                .segments
                .entry(seg.segment_id.clone())
                .or_insert_with(|| seg.clone());
        }

        let (mut sweep, resumed) = if let Some(mut existing) = catalog.active_sweep.take() {
            if !opts.resume {
                let remaining = existing
                    .planned_steps
                    .len()
                    .saturating_sub(existing.next_step_index);
                return Err(RetentionEngineError::InterruptedSweepPending {
                    sweep_id: existing.sweep_id,
                    completed_steps: existing.completed_steps.len(),
                    remaining_steps: remaining,
                });
            }
            existing.status = SweepCheckpointStatus::InProgress;
            existing.updated_at_ms = opts.now_ms;
            self.append_decision(&RetentionDecisionRecord {
                sweep_id: existing.sweep_id.clone(),
                timestamp_ms: opts.now_ms,
                segment_id: None,
                from_phase: None,
                to_phase: None,
                outcome: RetentionDecisionOutcome::Recovered,
                reason: format!(
                    "resuming interrupted sweep at step {}/{}",
                    existing.next_step_index,
                    existing.planned_steps.len()
                ),
                holder: None,
            })?;
            (existing, true)
        } else {
            let active_writer = probe_active_writer_lock(&self.config.recorder_dir);
            let (planned_steps, _held) =
                self.plan_transitions(&catalog, &segments_initial, active_writer, opts.now_ms)?;
            let sweep_id = format!("sweep-{:06}", catalog.next_sweep_seq);
            catalog.next_sweep_seq = catalog.next_sweep_seq.saturating_add(1);
            (
                InFlightSweepState {
                    sweep_id,
                    started_at_ms: opts.now_ms,
                    updated_at_ms: opts.now_ms,
                    status: SweepCheckpointStatus::InProgress,
                    planned_steps,
                    next_step_index: 0,
                    completed_steps: Vec::new(),
                    deferred_steps: Vec::new(),
                },
                false,
            )
        };

        // Persist sweep plan atomically BEFORE applying any transition.
        catalog.active_sweep = Some(sweep.clone());
        self.save_catalog(&catalog)?;

        let mut applied_this_run = Vec::new();
        let mut deferred_this_run = Vec::new();
        let mut steps_processed_this_run = 0usize;
        let mut interrupted = false;

        while sweep.next_step_index < sweep.planned_steps.len() {
            if steps_processed_this_run >= max_steps
                || opts
                    .interrupt_after_steps
                    .is_some_and(|limit| steps_processed_this_run >= limit)
            {
                interrupted = true;
                sweep.status = SweepCheckpointStatus::Interrupted;
                sweep.updated_at_ms = opts.now_ms;
                catalog = self.load_catalog()?;
                catalog.active_sweep = Some(sweep.clone());
                self.save_catalog(&catalog)?;
                self.append_decision(&RetentionDecisionRecord {
                    sweep_id: sweep.sweep_id.clone(),
                    timestamp_ms: opts.now_ms,
                    segment_id: None,
                    from_phase: None,
                    to_phase: None,
                    outcome: RetentionDecisionOutcome::Interrupted,
                    reason: format!(
                        "sweep checkpointed after {} step(s); {} remaining",
                        sweep.next_step_index,
                        sweep
                            .planned_steps
                            .len()
                            .saturating_sub(sweep.next_step_index)
                    ),
                    holder: None,
                })?;
                break;
            }

            let step = sweep.planned_steps[sweep.next_step_index].clone();

            // Reload durable catalog and live disk segments right before applying
            // this step so holds/readers introduced after selection are honored.
            catalog = self.load_catalog()?;
            let live_segments = self.discover_segments(&catalog, opts.now_ms)?;

            // Idempotent crash-recovery: if a prior run crashed after applying
            // this transition to disk/catalog but before advancing next_step_index,
            // reconcile once without duplicating the transition or failing.
            let already_archived = step.to_phase == SegmentPhase::Archived
                && live_segments
                    .iter()
                    .any(|s| s.segment_id == step.segment_id && s.phase == SegmentPhase::Archived);
            let already_purged_on_disk = resumed
                && step.to_phase == SegmentPhase::Purged
                && live_segments
                    .iter()
                    .all(|s| s.segment_id != step.segment_id)
                && !self.config.recorder_dir.join(&step.file_name).exists();
            if already_archived || already_purged_on_disk {
                if already_purged_on_disk {
                    if let Some(entry) = catalog.segments.get_mut(&step.segment_id) {
                        entry.phase = SegmentPhase::Purged;
                        entry.purged_at_ms.get_or_insert(opts.now_ms);
                    }
                }
                self.append_decision(&RetentionDecisionRecord {
                    sweep_id: sweep.sweep_id.clone(),
                    timestamp_ms: opts.now_ms,
                    segment_id: Some(step.segment_id.clone()),
                    from_phase: Some(step.from_phase),
                    to_phase: Some(step.to_phase),
                    outcome: RetentionDecisionOutcome::Recovered,
                    reason: if already_purged_on_disk {
                        "segment_already_purged_on_disk".to_string()
                    } else {
                        "segment_already_archived_in_catalog".to_string()
                    },
                    holder: None,
                })?;
                if !sweep.completed_steps.contains(&step) {
                    sweep.completed_steps.push(step);
                }
                sweep.next_step_index = sweep.next_step_index.saturating_add(1);
                sweep.updated_at_ms = opts.now_ms;
                catalog.active_sweep = Some(sweep.clone());
                self.save_catalog(&catalog)?;
                steps_processed_this_run = steps_processed_this_run.saturating_add(1);
                continue;
            }

            if let Some(held_report) =
                self.revalidate_step_at_application(&step, &catalog, &live_segments, opts.now_ms)
            {
                self.append_decision(&RetentionDecisionRecord {
                    sweep_id: sweep.sweep_id.clone(),
                    timestamp_ms: opts.now_ms,
                    segment_id: Some(step.segment_id.clone()),
                    from_phase: Some(step.from_phase),
                    to_phase: Some(step.to_phase),
                    outcome: RetentionDecisionOutcome::DeferredAtApplicationTime,
                    reason: held_report.reason.clone(),
                    holder: held_report.holder.clone(),
                })?;
                deferred_this_run.push(held_report.clone());
                sweep.deferred_steps.push(held_report);
                sweep.next_step_index = sweep.next_step_index.saturating_add(1);
                sweep.updated_at_ms = opts.now_ms;
                catalog.active_sweep = Some(sweep.clone());
                self.save_catalog(&catalog)?;
                steps_processed_this_run = steps_processed_this_run.saturating_add(1);
                continue;
            }

            // Apply the single validated transition.
            let mut seg_record = live_segments
                .iter()
                .find(|s| s.segment_id == step.segment_id)
                .cloned()
                .ok_or_else(|| RetentionEngineError::StoreUnavailable {
                    reason: "segment_missing_before_apply".to_string(),
                })?;

            match step.to_phase {
                SegmentPhase::Archived => {
                    seg_record.phase = SegmentPhase::Archived;
                    seg_record.archived_at_ms = Some(opts.now_ms);
                    catalog
                        .segments
                        .insert(seg_record.segment_id.clone(), seg_record);
                }
                SegmentPhase::Purged => {
                    let target_path = self.config.recorder_dir.join(&seg_record.file_name);
                    if target_path.exists() {
                        std::fs::remove_file(&target_path).map_err(|_| {
                            RetentionEngineError::StoreUnavailable {
                                reason: "segment_purge_unlink_failed".to_string(),
                            }
                        })?;
                    }
                    seg_record.phase = SegmentPhase::Purged;
                    seg_record.purged_at_ms = Some(opts.now_ms);
                    catalog
                        .segments
                        .insert(seg_record.segment_id.clone(), seg_record);
                }
                other => {
                    return Err(RetentionEngineError::InvalidPolicy {
                        reason: format!("unsupported runtime transition target: {other:?}"),
                    });
                }
            }

            self.append_decision(&RetentionDecisionRecord {
                sweep_id: sweep.sweep_id.clone(),
                timestamp_ms: opts.now_ms,
                segment_id: Some(step.segment_id.clone()),
                from_phase: Some(step.from_phase),
                to_phase: Some(step.to_phase),
                outcome: RetentionDecisionOutcome::Applied,
                reason: format!("{:?} -> {:?}", step.from_phase, step.to_phase),
                holder: None,
            })?;

            applied_this_run.push(step.clone());
            sweep.completed_steps.push(step);
            sweep.next_step_index = sweep.next_step_index.saturating_add(1);
            sweep.updated_at_ms = opts.now_ms;
            catalog.active_sweep = Some(sweep.clone());
            self.save_catalog(&catalog)?;
            steps_processed_this_run = steps_processed_this_run.saturating_add(1);
        }

        let remaining_steps = sweep
            .planned_steps
            .len()
            .saturating_sub(sweep.next_step_index);
        if remaining_steps == 0 && !interrupted {
            catalog = self.load_catalog()?;
            catalog.active_sweep = None;
            catalog.last_completed_sweep_id = Some(sweep.sweep_id.clone());
            self.save_catalog(&catalog)?;
        }

        Ok(RetentionSweepExecutionReport {
            sweep_id: sweep.sweep_id,
            resumed,
            interrupted,
            applied_transitions: applied_this_run,
            deferred_at_application: deferred_this_run,
            remaining_steps,
            total_planned_steps: sweep.planned_steps.len(),
            total_completed_steps: sweep.completed_steps.len(),
        })
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::RecorderRedactionLevel;
    use std::collections::HashMap;

    fn ms(hours: u64) -> u64 {
        hours * 3600 * 1000
    }

    fn ms_days(days: u64) -> u64 {
        days * 24 * 3600 * 1000
    }

    fn make_segment(
        id: &str,
        tier: SensitivityTier,
        phase: SegmentPhase,
        created_at_ms: u64,
    ) -> SegmentMeta {
        SegmentMeta {
            segment_id: id.to_string(),
            sensitivity: tier,
            phase,
            start_ordinal: 0,
            end_ordinal: Some(100),
            size_bytes: 1024,
            event_count: 100,
            created_at_ms,
            sealed_at_ms: if phase >= SegmentPhase::Sealed {
                Some(created_at_ms + ms(24))
            } else {
                None
            },
            archived_at_ms: if phase >= SegmentPhase::Archived {
                Some(created_at_ms + ms(24) + ms_days(7))
            } else {
                None
            },
            purged_at_ms: None,
        }
    }

    // -----------------------------------------------------------------------
    // RetentionConfig
    // -----------------------------------------------------------------------

    #[test]
    fn config_default_valid() {
        let cfg = RetentionConfig::default();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn config_rejects_zero_hot_hours() {
        let cfg = RetentionConfig {
            hot_hours: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn config_rejects_t1_extended_over_90() {
        let cfg = RetentionConfig {
            t1_extended_days: 91,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn config_retention_hours_by_tier() {
        let cfg = RetentionConfig {
            hot_hours: 24,
            warm_days: 7,
            cold_days: 30,
            t3_max_hours: 24,
            t1_extended_days: 60,
            ..Default::default()
        };
        assert_eq!(
            cfg.retention_hours(SensitivityTier::T1Standard),
            24 + 7 * 24 + 60 * 24
        );
        assert_eq!(
            cfg.retention_hours(SensitivityTier::T2Sensitive),
            24 + 7 * 24 + 30 * 24
        );
        assert_eq!(cfg.retention_hours(SensitivityTier::T3Restricted), 24);
    }

    #[test]
    fn config_serialization_roundtrip() {
        let cfg = RetentionConfig::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: RetentionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.hot_hours, cfg.hot_hours);
        assert_eq!(parsed.cold_days, cfg.cold_days);
    }

    // -----------------------------------------------------------------------
    // SensitivityTier
    // -----------------------------------------------------------------------

    #[test]
    fn tier_classify_none_is_t1() {
        assert_eq!(
            SensitivityTier::classify(RecorderRedactionLevel::None, false),
            SensitivityTier::T1Standard
        );
    }

    #[test]
    fn tier_classify_partial_is_t2() {
        assert_eq!(
            SensitivityTier::classify(RecorderRedactionLevel::Partial, false),
            SensitivityTier::T2Sensitive
        );
    }

    #[test]
    fn tier_classify_full_is_t2() {
        assert_eq!(
            SensitivityTier::classify(RecorderRedactionLevel::Full, false),
            SensitivityTier::T2Sensitive
        );
    }

    #[test]
    fn tier_classify_unredacted_is_t3() {
        assert_eq!(
            SensitivityTier::classify(RecorderRedactionLevel::None, true),
            SensitivityTier::T3Restricted
        );
    }

    #[test]
    fn tier_ordering() {
        assert!(SensitivityTier::T1Standard < SensitivityTier::T2Sensitive);
        assert!(SensitivityTier::T2Sensitive < SensitivityTier::T3Restricted);
    }

    #[test]
    fn tier_t3_requires_accelerated_purge() {
        assert!(SensitivityTier::T3Restricted.requires_accelerated_purge());
        assert!(!SensitivityTier::T2Sensitive.requires_accelerated_purge());
        assert!(!SensitivityTier::T1Standard.requires_accelerated_purge());
    }

    // -----------------------------------------------------------------------
    // SegmentPhase
    // -----------------------------------------------------------------------

    #[test]
    fn phase_active_is_writable() {
        assert!(SegmentPhase::Active.is_writable());
        assert!(!SegmentPhase::Sealed.is_writable());
    }

    #[test]
    fn phase_queryable() {
        assert!(SegmentPhase::Active.is_queryable());
        assert!(SegmentPhase::Sealed.is_queryable());
        assert!(SegmentPhase::Archived.is_queryable());
        assert!(!SegmentPhase::Purged.is_queryable());
    }

    #[test]
    fn phase_valid_transitions() {
        assert!(SegmentPhase::Active.can_transition_to(SegmentPhase::Sealed));
        assert!(!SegmentPhase::Active.can_transition_to(SegmentPhase::Archived));
        assert!(!SegmentPhase::Active.can_transition_to(SegmentPhase::Purged));
        assert!(SegmentPhase::Sealed.can_transition_to(SegmentPhase::Archived));
        assert!(SegmentPhase::Archived.can_transition_to(SegmentPhase::Purged));
        assert!(SegmentPhase::Purged.valid_transitions().is_empty());
    }

    #[test]
    fn phase_ordering() {
        assert!(SegmentPhase::Active < SegmentPhase::Sealed);
        assert!(SegmentPhase::Sealed < SegmentPhase::Archived);
        assert!(SegmentPhase::Archived < SegmentPhase::Purged);
    }

    // -----------------------------------------------------------------------
    // SegmentMeta
    // -----------------------------------------------------------------------

    #[test]
    fn segment_make_id() {
        let id = SegmentMeta::make_id(42, SensitivityTier::T2Sensitive, 1000);
        assert_eq!(id, "42_t2_1000");
    }

    #[test]
    fn segment_should_roll_by_size() {
        let cfg = RetentionConfig {
            max_segment_bytes: 100,
            ..Default::default()
        };
        let seg = SegmentMeta {
            segment_id: "test".into(),
            sensitivity: SensitivityTier::T1Standard,
            phase: SegmentPhase::Active,
            start_ordinal: 0,
            end_ordinal: None,
            size_bytes: 100,
            event_count: 10,
            created_at_ms: 0,
            sealed_at_ms: None,
            archived_at_ms: None,
            purged_at_ms: None,
        };
        assert!(seg.should_roll(&cfg, 1000));
    }

    #[test]
    fn segment_should_roll_by_time() {
        let cfg = RetentionConfig {
            max_segment_duration_secs: 60,
            ..Default::default()
        };
        let seg = SegmentMeta {
            segment_id: "test".into(),
            sensitivity: SensitivityTier::T1Standard,
            phase: SegmentPhase::Active,
            start_ordinal: 0,
            end_ordinal: None,
            size_bytes: 10,
            event_count: 1,
            created_at_ms: 0,
            sealed_at_ms: None,
            archived_at_ms: None,
            purged_at_ms: None,
        };
        assert!(seg.should_roll(&cfg, 61_000)); // 61 seconds
    }

    #[test]
    fn segment_no_roll_if_sealed() {
        let cfg = RetentionConfig::default();
        let seg = SegmentMeta {
            segment_id: "test".into(),
            sensitivity: SensitivityTier::T1Standard,
            phase: SegmentPhase::Sealed,
            start_ordinal: 0,
            end_ordinal: Some(100),
            size_bytes: 999_999_999,
            event_count: 100,
            created_at_ms: 0,
            sealed_at_ms: Some(1000),
            archived_at_ms: None,
            purged_at_ms: None,
        };
        assert!(!seg.should_roll(&cfg, ms(1000)));
    }

    #[test]
    fn segment_transition_valid() {
        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        assert!(seg.transition(SegmentPhase::Sealed, 1000).is_ok());
        assert_eq!(seg.phase, SegmentPhase::Sealed);
        assert_eq!(seg.sealed_at_ms, Some(1000));
    }

    #[test]
    fn segment_transition_invalid() {
        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        let result = seg.transition(SegmentPhase::Purged, 1000);
        assert!(result.is_err());
    }

    #[test]
    fn segment_eligible_hot_to_sealed() {
        let cfg = RetentionConfig {
            hot_hours: 24,
            ..Default::default()
        };
        let seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        assert_eq!(seg.eligible_transition(&cfg, ms(23)), None);
        assert_eq!(
            seg.eligible_transition(&cfg, ms(24)),
            Some(SegmentPhase::Sealed)
        );
    }

    #[test]
    fn segment_eligible_sealed_to_archived() {
        let cfg = RetentionConfig {
            warm_days: 7,
            ..Default::default()
        };
        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        seg.transition(SegmentPhase::Sealed, ms(24)).unwrap();

        // 6 days after sealing — not eligible
        assert_eq!(seg.eligible_transition(&cfg, ms(24) + ms_days(6)), None);
        // 7 days after sealing — eligible
        assert_eq!(
            seg.eligible_transition(&cfg, ms(24) + ms_days(7)),
            Some(SegmentPhase::Archived)
        );
    }

    #[test]
    fn segment_eligible_archived_to_purged() {
        let cfg = RetentionConfig {
            cold_days: 30,
            ..Default::default()
        };
        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        seg.transition(SegmentPhase::Sealed, ms(24)).unwrap();
        seg.transition(SegmentPhase::Archived, ms(24) + ms_days(7))
            .unwrap();

        let archive_time = ms(24) + ms_days(7);
        assert_eq!(
            seg.eligible_transition(&cfg, archive_time + ms_days(29)),
            None
        );
        assert_eq!(
            seg.eligible_transition(&cfg, archive_time + ms_days(30)),
            Some(SegmentPhase::Purged)
        );
    }

    #[test]
    fn segment_t3_accelerated_purge() {
        let cfg = RetentionConfig {
            t3_max_hours: 24,
            ..Default::default()
        };
        let seg = make_segment("s1", SensitivityTier::T3Restricted, SegmentPhase::Active, 0);
        // At 24 hours, T3 should be eligible for transition
        assert_eq!(
            seg.eligible_transition(&cfg, ms(24)),
            Some(SegmentPhase::Sealed)
        );
    }

    #[test]
    fn segment_t1_extended_retention() {
        let cfg = RetentionConfig {
            cold_days: 30,
            t1_extended_days: 60,
            ..Default::default()
        };
        let mut seg = make_segment("s1", SensitivityTier::T1Standard, SegmentPhase::Active, 0);
        seg.transition(SegmentPhase::Sealed, ms(24)).unwrap();
        seg.transition(SegmentPhase::Archived, ms(24) + ms_days(7))
            .unwrap();

        let archive_time = ms(24) + ms_days(7);
        // T1 should use extended retention (60 days)
        assert_eq!(
            seg.eligible_transition(&cfg, archive_time + ms_days(30)),
            None
        );
        assert_eq!(
            seg.eligible_transition(&cfg, archive_time + ms_days(59)),
            None
        );
        assert_eq!(
            seg.eligible_transition(&cfg, archive_time + ms_days(60)),
            Some(SegmentPhase::Purged)
        );
    }

    // -----------------------------------------------------------------------
    // RetentionManager
    // -----------------------------------------------------------------------

    #[test]
    fn manager_add_and_count_segments() {
        let mut mgr = RetentionManager::with_defaults();
        mgr.add_segment(make_segment(
            "s1",
            SensitivityTier::T1Standard,
            SegmentPhase::Active,
            0,
        ));
        mgr.add_segment(make_segment(
            "s2",
            SensitivityTier::T2Sensitive,
            SegmentPhase::Sealed,
            0,
        ));
        assert_eq!(mgr.segment_count(), 2);
    }

    #[test]
    fn manager_get_segment() {
        let mut mgr = RetentionManager::with_defaults();
        mgr.add_segment(make_segment(
            "s1",
            SensitivityTier::T1Standard,
            SegmentPhase::Active,
            0,
        ));
        assert!(mgr.get_segment("s1").is_some());
        assert!(mgr.get_segment("s99").is_none());
    }

    #[test]
    fn manager_segments_in_phase() {
        let mut mgr = RetentionManager::with_defaults();
        mgr.add_segment(make_segment(
            "s1",
            SensitivityTier::T1Standard,
            SegmentPhase::Active,
            0,
        ));
        mgr.add_segment(make_segment(
            "s2",
            SensitivityTier::T1Standard,
            SegmentPhase::Sealed,
            0,
        ));
        mgr.add_segment(make_segment(
            "s3",
            SensitivityTier::T2Sensitive,
            SegmentPhase::Sealed,
            0,
        ));

        assert_eq!(mgr.segments_in_phase(SegmentPhase::Active).len(), 1);
        assert_eq!(mgr.segments_in_phase(SegmentPhase::Sealed).len(), 2);
        assert_eq!(mgr.segments_in_phase(SegmentPhase::Archived).len(), 0);
    }

    #[test]
    fn manager_segments_by_tier() {
        let mut mgr = RetentionManager::with_defaults();
        mgr.add_segment(make_segment(
            "s1",
            SensitivityTier::T1Standard,
            SegmentPhase::Active,
            0,
        ));
        mgr.add_segment(make_segment(
            "s2",
            SensitivityTier::T2Sensitive,
            SegmentPhase::Active,
            0,
        ));
        mgr.add_segment(make_segment(
            "s3",
            SensitivityTier::T3Restricted,
            SegmentPhase::Active,
            0,
        ));

        assert_eq!(mgr.segments_by_tier(SensitivityTier::T1Standard).len(), 1);
        assert_eq!(mgr.segments_by_tier(SensitivityTier::T3Restricted).len(), 1);
    }

    #[test]
    fn manager_sweep_seals_old_active() {
        let mut mgr = RetentionManager::new(RetentionConfig {
            hot_hours: 24,
            ..Default::default()
        })
        .unwrap();

        mgr.add_segment(make_segment(
            "s1",
            SensitivityTier::T2Sensitive,
            SegmentPhase::Active,
            0,
        ));
        let result = mgr.sweep(ms(25), &HashMap::new());
        assert_eq!(result.sealed, vec!["s1".to_string()]);
        assert_eq!(mgr.get_segment("s1").unwrap().phase, SegmentPhase::Sealed);
    }

    #[test]
    fn manager_sweep_archives_old_sealed() {
        let mut mgr = RetentionManager::new(RetentionConfig {
            hot_hours: 24,
            warm_days: 7,
            ..Default::default()
        })
        .unwrap();

        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        seg.transition(SegmentPhase::Sealed, ms(24)).unwrap();
        mgr.add_segment(seg);

        let now = ms(24) + ms_days(8);
        let result = mgr.sweep(now, &HashMap::new());
        assert_eq!(result.archived, vec!["s1".to_string()]);
    }

    #[test]
    fn manager_sweep_purges_old_archived() {
        let mut mgr = RetentionManager::new(RetentionConfig {
            cold_days: 30,
            ..Default::default()
        })
        .unwrap();

        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        seg.transition(SegmentPhase::Sealed, ms(24)).unwrap();
        seg.transition(SegmentPhase::Archived, ms(24) + ms_days(7))
            .unwrap();
        mgr.add_segment(seg);

        let now = ms(24) + ms_days(7) + ms_days(31);
        let result = mgr.sweep(now, &HashMap::new());
        assert_eq!(result.purged, vec!["s1".to_string()]);
    }

    #[test]
    fn manager_sweep_blocks_purge_on_checkpoint() {
        let mut mgr = RetentionManager::new(RetentionConfig {
            cold_days: 1,
            ..Default::default()
        })
        .unwrap();

        let mut seg = make_segment("s1", SensitivityTier::T2Sensitive, SegmentPhase::Active, 0);
        seg.transition(SegmentPhase::Sealed, ms(24)).unwrap();
        seg.transition(SegmentPhase::Archived, ms(24) + ms_days(1))
            .unwrap();
        mgr.add_segment(seg);

        let mut holders = HashMap::new();
        holders.insert("s1".to_string(), vec!["indexer".to_string()]);

        let now = ms(24) + ms_days(1) + ms_days(2);
        let result = mgr.sweep(now, &holders);
        assert_eq!(result.purged, [] as [std::string::String; 0]);
        assert_eq!(result.held.len(), 1);
        assert_eq!(result.held[0], ("s1".to_string(), "indexer".to_string()));
    }

    #[test]
    fn manager_sweep_t3_converges_in_single_pass() {
        let mut mgr = RetentionManager::new(RetentionConfig {
            t3_max_hours: 24,
            ..Default::default()
        })
        .unwrap();

        mgr.add_segment(make_segment(
            "t3",
            SensitivityTier::T3Restricted,
            SegmentPhase::Active,
            0,
        ));

        let result = mgr.sweep(ms(24) + ms_days(1), &HashMap::new());
        assert_eq!(result.sealed, vec!["t3".to_string()]);
        assert_eq!(result.archived, vec!["t3".to_string()]);
        assert_eq!(result.purged, vec!["t3".to_string()]);
        assert_eq!(mgr.get_segment("t3").unwrap().phase, SegmentPhase::Purged);
    }

    #[test]
    fn manager_stats() {
        let mut mgr = RetentionManager::with_defaults();
        let mut s1 = make_segment("s1", SensitivityTier::T1Standard, SegmentPhase::Active, 0);
        s1.size_bytes = 500;
        let mut s2 = make_segment("s2", SensitivityTier::T2Sensitive, SegmentPhase::Sealed, 0);
        s2.size_bytes = 300;
        mgr.add_segment(s1);
        mgr.add_segment(s2);

        let stats = mgr.stats();
        assert_eq!(stats.active_count, 1);
        assert_eq!(stats.active_bytes, 500);
        assert_eq!(stats.sealed_count, 1);
        assert_eq!(stats.sealed_bytes, 300);
        assert_eq!(stats.live_count(), 2);
        assert_eq!(stats.live_bytes(), 800);
    }

    #[test]
    fn manager_total_data_bytes() {
        let mut mgr = RetentionManager::with_defaults();
        let mut s1 = make_segment("s1", SensitivityTier::T1Standard, SegmentPhase::Active, 0);
        s1.size_bytes = 1000;
        mgr.add_segment(s1);
        assert_eq!(mgr.total_data_bytes(), 1000);
    }

    // -----------------------------------------------------------------------
    // RetentionAuditEvent
    // -----------------------------------------------------------------------

    #[test]
    fn audit_event_serializes() {
        let event = RetentionAuditEvent {
            audit_version: "ft.recorder.audit.v1".to_string(),
            event_type: RetentionAuditType::SegmentSealed,
            segment_id: "0_t2_1000".to_string(),
            ordinal_range: Some((0, 100)),
            sensitivity: SensitivityTier::T2Sensitive,
            from_phase: Some(SegmentPhase::Active),
            to_phase: SegmentPhase::Sealed,
            timestamp_ms: 5000,
            justification: None,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("segment_sealed"));
        assert!(json.contains("t2_sensitive"));
    }

    // -----------------------------------------------------------------------
    // ErrorCounts
    // -----------------------------------------------------------------------

    #[test]
    fn error_display() {
        let err = RetentionError::InvalidConfig("bad value".into());
        assert!(err.to_string().contains("bad value"));

        let err = RetentionError::CheckpointHold {
            segment_id: "s1".into(),
            consumer: "indexer".into(),
        };
        assert!(err.to_string().contains("indexer"));
    }

    #[test]
    fn retention_stats_default_zero() {
        let stats = RetentionStats::default();
        assert_eq!(stats.live_count(), 0);
        assert_eq!(stats.live_bytes(), 0);
    }

    // Batch: DarkBadger wa-1u90p.7.1

    fn make_test_segment(id: &str, tier: SensitivityTier, created_at_ms: u64) -> SegmentMeta {
        make_segment(id, tier, SegmentPhase::Active, created_at_ms)
    }

    #[test]
    fn retention_config_debug_clone() {
        let c = RetentionConfig::default();
        let c2 = c.clone();
        assert_eq!(c.hot_hours, c2.hot_hours);
        assert_eq!(c.warm_days, c2.warm_days);
        let _ = format!("{:?}", c);
    }

    #[test]
    fn retention_config_default_values() {
        let c = RetentionConfig::default();
        assert_eq!(c.hot_hours, 24);
        assert_eq!(c.warm_days, 7);
        assert_eq!(c.cold_days, 30);
        assert_eq!(c.t3_max_hours, 24);
        assert_eq!(c.t1_extended_days, 30);
        assert_eq!(c.max_segment_bytes, 256 * 1024 * 1024);
        assert_eq!(c.max_segment_duration_secs, 3600);
    }

    #[test]
    fn retention_config_serde_roundtrip() {
        let c = RetentionConfig::default();
        let json = serde_json::to_string(&c).unwrap();
        let back: RetentionConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.hot_hours, c.hot_hours);
        assert_eq!(back.warm_days, c.warm_days);
        assert_eq!(back.cold_days, c.cold_days);
    }

    #[test]
    fn retention_config_validate_zero_warm_days() {
        let c = RetentionConfig {
            warm_days: 0,
            ..Default::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn retention_config_validate_zero_cold_days() {
        let c = RetentionConfig {
            cold_days: 0,
            ..Default::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn retention_config_validate_zero_segment_bytes() {
        let c = RetentionConfig {
            max_segment_bytes: 0,
            ..Default::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn retention_config_validate_zero_segment_duration() {
        let c = RetentionConfig {
            max_segment_duration_secs: 0,
            ..Default::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn retention_config_validate_t1_extended_days_limit() {
        let invalid = RetentionConfig {
            t1_extended_days: 91,
            ..Default::default()
        };
        assert!(invalid.validate().is_err());
        let valid = RetentionConfig {
            t1_extended_days: 90,
            ..Default::default()
        };
        assert!(valid.validate().is_ok());
    }

    #[test]
    fn sensitivity_tier_debug_clone_copy_eq() {
        let a = SensitivityTier::T1Standard;
        let b = a; // Copy
        assert_eq!(a, b);
        let c = a;
        assert_eq!(a, c);
        assert_ne!(SensitivityTier::T1Standard, SensitivityTier::T2Sensitive);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn sensitivity_tier_ord_ordering() {
        assert!(SensitivityTier::T1Standard < SensitivityTier::T2Sensitive);
        assert!(SensitivityTier::T2Sensitive < SensitivityTier::T3Restricted);
    }

    #[test]
    fn sensitivity_tier_hash_in_set() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(SensitivityTier::T1Standard);
        set.insert(SensitivityTier::T3Restricted);
        set.insert(SensitivityTier::T1Standard); // dup
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn sensitivity_tier_serde_all_three() {
        let expected = [
            (SensitivityTier::T1Standard, "\"t1_standard\""),
            (SensitivityTier::T2Sensitive, "\"t2_sensitive\""),
            (SensitivityTier::T3Restricted, "\"t3_restricted\""),
        ];
        for (tier, json_str) in expected {
            let json = serde_json::to_string(&tier).unwrap();
            assert_eq!(json, json_str);
            let back: SensitivityTier = serde_json::from_str(&json).unwrap();
            assert_eq!(back, tier);
        }
    }

    #[test]
    fn sensitivity_tier_requires_accelerated_purge() {
        assert!(!SensitivityTier::T1Standard.requires_accelerated_purge());
        assert!(!SensitivityTier::T2Sensitive.requires_accelerated_purge());
        assert!(SensitivityTier::T3Restricted.requires_accelerated_purge());
    }

    #[test]
    fn segment_phase_debug_clone_copy_eq() {
        let a = SegmentPhase::Active;
        let b = a; // Copy
        assert_eq!(a, b);
        assert_ne!(SegmentPhase::Active, SegmentPhase::Sealed);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn segment_phase_ord_ordering() {
        assert!(SegmentPhase::Active < SegmentPhase::Sealed);
        assert!(SegmentPhase::Sealed < SegmentPhase::Archived);
        assert!(SegmentPhase::Archived < SegmentPhase::Purged);
    }

    #[test]
    fn segment_phase_hash_in_set() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        for p in [
            SegmentPhase::Active,
            SegmentPhase::Sealed,
            SegmentPhase::Archived,
            SegmentPhase::Purged,
        ] {
            set.insert(p);
        }
        assert_eq!(set.len(), 4);
    }

    #[test]
    fn segment_phase_serde_all_four() {
        let expected = [
            (SegmentPhase::Active, "\"active\""),
            (SegmentPhase::Sealed, "\"sealed\""),
            (SegmentPhase::Archived, "\"archived\""),
            (SegmentPhase::Purged, "\"purged\""),
        ];
        for (phase, json_str) in expected {
            let json = serde_json::to_string(&phase).unwrap();
            assert_eq!(json, json_str);
            let back: SegmentPhase = serde_json::from_str(&json).unwrap();
            assert_eq!(back, phase);
        }
    }

    #[test]
    fn segment_phase_is_writable() {
        assert!(SegmentPhase::Active.is_writable());
        assert!(!SegmentPhase::Sealed.is_writable());
        assert!(!SegmentPhase::Archived.is_writable());
        assert!(!SegmentPhase::Purged.is_writable());
    }

    #[test]
    fn segment_phase_is_queryable() {
        assert!(SegmentPhase::Active.is_queryable());
        assert!(SegmentPhase::Sealed.is_queryable());
        assert!(SegmentPhase::Archived.is_queryable());
        assert!(!SegmentPhase::Purged.is_queryable());
    }

    #[test]
    fn segment_phase_valid_transitions_all() {
        assert_eq!(
            SegmentPhase::Active.valid_transitions(),
            &[SegmentPhase::Sealed]
        );
        assert_eq!(
            SegmentPhase::Sealed.valid_transitions(),
            &[SegmentPhase::Archived]
        );
        assert_eq!(
            SegmentPhase::Archived.valid_transitions(),
            &[SegmentPhase::Purged]
        );
        assert!(SegmentPhase::Purged.valid_transitions().is_empty());
    }

    #[test]
    fn segment_phase_can_transition_to_invalid() {
        assert!(!SegmentPhase::Active.can_transition_to(SegmentPhase::Archived)); // skip
        assert!(!SegmentPhase::Sealed.can_transition_to(SegmentPhase::Active)); // backwards
        assert!(!SegmentPhase::Purged.can_transition_to(SegmentPhase::Active)); // from terminal
    }

    #[test]
    fn segment_meta_make_id_all_tiers() {
        assert_eq!(
            SegmentMeta::make_id(0, SensitivityTier::T1Standard, 1000),
            "0_t1_1000"
        );
        assert_eq!(
            SegmentMeta::make_id(5, SensitivityTier::T2Sensitive, 2000),
            "5_t2_2000"
        );
        assert_eq!(
            SegmentMeta::make_id(10, SensitivityTier::T3Restricted, 3000),
            "10_t3_3000"
        );
    }

    #[test]
    fn segment_meta_debug_clone_serde() {
        let m = make_test_segment("seg-1", SensitivityTier::T1Standard, 1000);
        let c = m.clone();
        assert_eq!(c.segment_id, "seg-1");
        let _ = format!("{:?}", m);
        let json = serde_json::to_string(&m).unwrap();
        let back: SegmentMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(back.segment_id, "seg-1");
        assert_eq!(back.sensitivity, SensitivityTier::T1Standard);
    }

    #[test]
    fn retention_sweep_result_default_empty() {
        let r = RetentionSweepResult::default();
        assert_eq!(r.sealed, [] as [std::string::String; 0]);
        assert_eq!(r.archived, [] as [std::string::String; 0]);
        assert_eq!(r.purge_candidates, [] as [std::string::String; 0]);
        assert_eq!(r.purged, [] as [std::string::String; 0]);
        assert_eq!(
            r.held,
            [] as [(std::string::String, std::string::String); 0]
        );
        let _ = format!("{:?}", r);
    }

    #[test]
    fn retention_sweep_result_serde_roundtrip() {
        let mut r = RetentionSweepResult::default();
        r.sealed.push("seg-1".into());
        r.purged.push("seg-2".into());
        let json = serde_json::to_string(&r).unwrap();
        let back: RetentionSweepResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.sealed, vec!["seg-1"]);
        assert_eq!(back.purged, vec!["seg-2"]);
    }

    #[test]
    fn retention_stats_debug_clone_serde() {
        let s = RetentionStats {
            active_count: 2,
            active_bytes: 1024,
            sealed_count: 1,
            sealed_bytes: 512,
            ..Default::default()
        };
        let c = s.clone();
        assert_eq!(c.live_count(), 3);
        assert_eq!(c.live_bytes(), 1536);
        let _ = format!("{:?}", s);
        let json = serde_json::to_string(&s).unwrap();
        let back: RetentionStats = serde_json::from_str(&json).unwrap();
        assert_eq!(back.active_count, 2);
    }

    #[test]
    fn retention_audit_type_serde_all_six() {
        let expected = [
            (RetentionAuditType::SegmentSealed, "\"segment_sealed\""),
            (RetentionAuditType::SegmentArchived, "\"segment_archived\""),
            (RetentionAuditType::SegmentPurged, "\"segment_purged\""),
            (
                RetentionAuditType::AcceleratedPurge,
                "\"accelerated_purge\"",
            ),
            (RetentionAuditType::ManualPurge, "\"manual_purge\""),
            (RetentionAuditType::PolicyOverride, "\"policy_override\""),
        ];
        for (variant, json_str) in expected {
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, json_str, "variant {:?}", variant);
            let back: RetentionAuditType = serde_json::from_str(&json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn retention_audit_event_debug_clone_serde() {
        let e = RetentionAuditEvent {
            audit_version: "v1".into(),
            event_type: RetentionAuditType::ManualPurge,
            segment_id: "seg-x".into(),
            ordinal_range: Some((0, 50)),
            sensitivity: SensitivityTier::T3Restricted,
            from_phase: Some(SegmentPhase::Archived),
            to_phase: SegmentPhase::Purged,
            timestamp_ms: 9000,
            justification: Some("security incident".into()),
        };
        let c = e.clone();
        assert_eq!(c.segment_id, "seg-x");
        let _ = format!("{:?}", e);
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("manual_purge"));
        assert!(json.contains("security incident"));
    }

    #[test]
    fn retention_error_display_invalid_transition() {
        let err = RetentionError::InvalidTransition {
            segment_id: "s1".into(),
            from: SegmentPhase::Active,
            to: SegmentPhase::Purged,
        };
        let msg = err.to_string();
        assert!(msg.contains("s1"));
        assert!(msg.contains("Active"));
        assert!(msg.contains("Purged"));
    }

    #[test]
    fn retention_error_display_not_found() {
        let err = RetentionError::NotFound("missing-seg".into());
        assert!(err.to_string().contains("missing-seg"));
    }

    #[test]
    fn retention_error_std_error() {
        let err = RetentionError::InvalidConfig("test".into());
        let _: &dyn std::error::Error = &err;
    }

    #[test]
    fn retention_manager_get_segment_mut() {
        let mut mgr = RetentionManager::with_defaults();
        mgr.add_segment(make_test_segment("s1", SensitivityTier::T1Standard, 1000));
        let seg = mgr.get_segment_mut("s1").unwrap();
        seg.size_bytes = 999;
        assert_eq!(mgr.get_segment("s1").unwrap().size_bytes, 999);
        assert!(mgr.get_segment_mut("nonexistent").is_none());
    }

    #[test]
    fn retention_manager_total_events() {
        let mut mgr = RetentionManager::with_defaults();
        let mut seg = make_test_segment("s1", SensitivityTier::T1Standard, 1000);
        seg.event_count = 100;
        mgr.add_segment(seg);
        let mut seg2 = make_test_segment("s2", SensitivityTier::T2Sensitive, 2000);
        seg2.event_count = 50;
        mgr.add_segment(seg2);
        assert_eq!(mgr.total_events(), 150);
    }

    #[test]
    fn retention_manager_config_accessor() {
        let mgr = RetentionManager::with_defaults();
        assert_eq!(mgr.config().hot_hours, 24);
    }

    #[test]
    fn retention_manager_segments_needing_roll() {
        let mut mgr = RetentionManager::with_defaults();
        let mut seg = make_test_segment("s1", SensitivityTier::T1Standard, 1000);
        seg.size_bytes = 256 * 1024 * 1024; // exactly at limit
        mgr.add_segment(seg);
        let needing = mgr.segments_needing_roll(1000);
        assert_eq!(needing.len(), 1);
    }
}
