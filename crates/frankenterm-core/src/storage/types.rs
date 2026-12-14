//! Storage row-shape types extracted from `storage.rs`
//! (br-ft-bbhwz / ft-dn2tu Phase 2.3).
//!
//! This is the destination for the bulk of `storage.rs`'s
//! pub-struct surface. The full move is large (~1,440 lines per
//! the bead's audit). This first slice ships a subset of pure
//! data types whose impls have no private-helper deps:
//! `Segment`, `CheckpointResult`, `DatabasePageStats` (+ impl),
//! `Gap`, `FtsSyncConfig` (+ Default).
//!
//! Each type is re-exported from `storage.rs` so external
//! callers see no API change.
//!
//! Cross-references:
//! - parent: ft-dn2tu storage.rs split
//! - prior: ft-6qkx1 (Phase 2 schema_ddl extraction at 412d277f2)
//! - sibling: ft-94ito (Phase 2.2 — migrations_types.rs)
//! - follow-up: cont-bead for the remaining ~25 types

use serde::{Deserialize, Serialize};

/// A captured segment of pane output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    /// Unique segment ID.
    pub id: i64,
    /// Pane this segment belongs to.
    pub pane_id: u64,
    /// Sequence number within the pane (monotonically increasing).
    pub seq: u64,
    /// The captured text content.
    pub content: String,
    /// Content length (cached).
    pub content_len: usize,
    /// Optional content hash for overlap detection.
    pub content_hash: Option<String>,
    /// Timestamp when captured (epoch ms).
    pub captured_at: i64,
}

/// Result of a WAL checkpoint operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointResult {
    /// Number of WAL frames checkpointed.
    pub wal_pages: i64,
    /// Whether `PRAGMA optimize` was also run.
    pub optimized: bool,
}

/// SQLite page-level space usage, used for vacuum decisions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabasePageStats {
    /// Total number of pages in the database file.
    pub page_count: i64,
    /// Number of free pages currently on the freelist.
    pub free_pages: i64,
}

impl DatabasePageStats {
    /// Ratio of free pages to total pages, bounded to `[0.0, 1.0]`.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn free_ratio(&self) -> f64 {
        if self.page_count <= 0 || self.free_pages <= 0 {
            return 0.0;
        }
        let bounded_free = self.free_pages.min(self.page_count);
        bounded_free as f64 / self.page_count as f64
    }
}

/// A gap event indicating discontinuous capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gap {
    /// Unique gap ID.
    pub id: i64,
    /// Pane where gap occurred.
    pub pane_id: u64,
    /// Sequence number before gap.
    ///
    /// ft-5yi36: `seq_before == seq_after` denotes a *leading gap* — content is
    /// missing immediately before `seq_after`, with nothing before it (the gap
    /// precedes the pane's first segment). Otherwise `seq_after > seq_before`
    /// and the missing content lies strictly between the two sequences.
    pub seq_before: u64,
    /// Sequence number after gap. See [`Self::seq_before`] for the leading-gap
    /// (`seq_before == seq_after`) encoding.
    pub seq_after: u64,
    /// Reason for gap.
    pub reason: String,
    /// Timestamp of gap detection (epoch ms).
    pub detected_at: i64,
}

/// Configuration for FTS sync batching.
#[derive(Debug, Clone)]
pub struct FtsSyncConfig {
    /// Maximum segments per batch.
    pub batch_size: usize,
    /// Maximum bytes per batch.
    pub max_batch_bytes: usize,
    /// Whether to commit progress after each batch.
    pub commit_progress: bool,
}

impl Default for FtsSyncConfig {
    fn default() -> Self {
        Self {
            batch_size: 100,
            max_batch_bytes: 1_048_576, // 1 MB
            commit_progress: true,
        }
    }
}

/// Lifecycle of the writer-owned deferred FTS worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FtsBackgroundState {
    #[default]
    Disabled,
    Starting,
    CatchingUp,
    CaughtUp,
    Paused,
    RebuildRequired,
    Stopped,
}

/// Bounded in-memory receipt for this writer, shared by all handle clones.
/// `caught_up` describes the last completed turn, not a promise about appends
/// that arrived afterwards. Timestamps are Unix milliseconds.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FtsBackgroundStatus {
    pub state: FtsBackgroundState,
    pub completed_turns: u64,
    pub rows_indexed: u64,
    pub bytes_indexed: u64,
    pub caught_up: bool,
    pub rebuild_required: bool,
    /// Inline authority is restored, but bounded incremental recovery remains.
    pub recovery_pending: bool,
    pub last_completed_at: Option<i64>,
    pub last_integrity_check_at: Option<i64>,
    pub last_error: Option<String>,
}

// ── ft-8bvg0 slice 2: search/index result types ─────────────────────

/// Result of an FTS search query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    /// Matching segment.
    pub segment: Segment,
    /// Snippet with highlighted terms (optional when snippets are disabled).
    pub snippet: Option<String>,
    /// Highlighted text with matching terms marked (optional).
    pub highlight: Option<String>,
    /// BM25 relevance score (lower is more relevant).
    pub score: f64,
}

/// Search hit paired with the output-stream epoch read alongside its text.
///
/// The epoch identifies capture lineage; redaction backfills may still change
/// the retained text. Existing search callers keep using SearchResult.
#[derive(Debug, Clone)]
pub struct CaptureSearchResult {
    /// Matching segment, snippet, and relevance score.
    pub result: SearchResult,
    /// Canonical database epoch selected in the same SQL statement.
    pub cursor_epoch: String,
    /// Immutable capture lifetime recorded alongside this segment.
    /// Absent for legacy segments without capture provenance.
    pub pane_uuid: Option<String>,
}

/// Semantic retrieval hit keyed by segment id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticSearchHit {
    /// Matching segment id.
    pub segment_id: i64,
    /// Similarity score in `[-1.0, 1.0]` (cosine).
    pub score: f64,
}

/// Hybrid retrieval hit with explainable ranking metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HybridSearchResult {
    /// Segment result payload.
    pub result: SearchResult,
    /// Similarity score from semantic retrieval, when available.
    #[serde(default)]
    pub semantic_score: Option<f64>,
    /// Lexical rank position (0-based), when available.
    #[serde(default)]
    pub lexical_rank: Option<usize>,
    /// Semantic rank position (0-based), when available.
    #[serde(default)]
    pub semantic_rank: Option<usize>,
    /// Lexical lane contribution to fusion score, if applicable.
    #[serde(default)]
    pub lexical_contribution: Option<f64>,
    /// Semantic lane contribution to fusion score, if applicable.
    #[serde(default)]
    pub semantic_contribution: Option<f64>,
    /// Fused rank position (0-based).
    pub fusion_rank: usize,
    /// Fused ranking score used for ordering.
    pub fusion_score: f64,
}

/// Bundle returned by storage-level hybrid search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HybridSearchBundle {
    /// Search mode used for fusion.
    pub mode: String,
    /// Mode requested by the caller.
    pub requested_mode: String,
    /// Why a lexical fallback occurred (if any).
    #[serde(default)]
    pub fallback_reason: Option<String>,
    /// RRF parameter used for fusion.
    pub rrf_k: u32,
    /// Lexical lane weight used by fusion.
    pub lexical_weight: f32,
    /// Semantic lane weight used by fusion.
    pub semantic_weight: f32,
    /// Fusion backend used for ranking.
    #[serde(default)]
    pub fusion_backend: String,
    /// Number of lexical candidates considered.
    pub lexical_candidates: usize,
    /// Number of semantic candidates considered.
    pub semantic_candidates: usize,
    /// Whether semantic lane results were served from cache.
    #[serde(default)]
    pub semantic_cache_hit: bool,
    /// Semantic lane latency in milliseconds for this query.
    #[serde(default)]
    pub semantic_latency_ms: u64,
    /// Number of semantic candidate rows scanned for this query.
    #[serde(default)]
    pub semantic_rows_scanned: usize,
    /// Semantic budget state for this query (`active`, `cache_hit`, `backoff`, etc.).
    #[serde(default)]
    pub semantic_budget_state: String,
    /// Active semantic backoff deadline (epoch ms) if budget controls
    /// paused semantic execution.
    #[serde(default)]
    pub semantic_backoff_until_ms: Option<i64>,
    /// Final ranked results.
    pub results: Vec<HybridSearchResult>,
}

/// Per-pane indexing statistics for observability.
///
/// Since FTS5 indexing is trigger-driven (same transaction as
/// `INSERT`), segments and FTS rows are always in sync under
/// normal operation. A mismatch indicates index corruption.
///
/// **FTS consistency granularity.** `output_segments_fts` is an
/// *external-content* FTS5 table (`content='output_segments'`). For such
/// tables there is no cheap way to count the FTS index's posting-list rows
/// independently of the content table — a non-`MATCH` scan re-enumerates the
/// content table's rowids, so a `COUNT(*)` over the FTS table always equals
/// `segment_count` even when the index is genuinely corrupt. The only
/// authoritative consistency signal is FTS5's `'integrity-check'`, which is
/// run once globally and applied across all panes in
/// `build_indexing_health_report`. Consequently `fts_consistent` and
/// `IndexingHealthReport::inconsistent_panes` are **global** (all-or-nothing)
/// verdicts, not independent per-pane comparisons; `fts_row_count` is the
/// expected count (`= segment_count` when the global integrity-check passes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneIndexingStats {
    /// Pane ID.
    pub pane_id: u64,
    /// Total segments stored for this pane.
    pub segment_count: u64,
    /// Total content bytes stored for this pane.
    pub total_bytes: u64,
    /// Highest sequence number for this pane.
    pub max_seq: Option<u64>,
    /// Timestamp of the most recent segment (epoch ms).
    pub last_segment_at: Option<i64>,
    /// Expected number of FTS rows for this pane (`= segment_count`). The FTS
    /// index of an external-content table cannot be counted independently, so
    /// this mirrors `segment_count`; trust `fts_consistent` (driven by the
    /// global `'integrity-check'`) for actual corruption detection.
    pub fts_row_count: u64,
    /// Whether the FTS index is consistent. Reflects the **global** FTS5
    /// `'integrity-check'` result applied in `build_indexing_health_report`,
    /// not an independent per-pane `fts_row_count == segment_count` comparison
    /// (which is impossible for an external-content FTS5 table — see the
    /// struct-level note).
    pub fts_consistent: bool,
}

/// Aggregate indexing health across all panes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexingHealthReport {
    /// Per-pane statistics.
    pub panes: Vec<PaneIndexingStats>,
    /// Total segments across all panes.
    pub total_segments: u64,
    /// Total bytes across all panes.
    pub total_bytes: u64,
    /// Total FTS rows across all panes (sum of the per-pane expected counts;
    /// see [`PaneIndexingStats::fts_row_count`]).
    pub total_fts_rows: u64,
    /// Number of panes with FTS inconsistency. Because the consistency signal
    /// is the **global** FTS5 `'integrity-check'`, this is all-or-nothing:
    /// `0` when the check passes, or the full pane count when it fails — it
    /// does not pinpoint individual corrupt panes.
    pub inconsistent_panes: u64,
    /// Overall health: all panes consistent and no errors.
    pub healthy: bool,
    /// Whether every retained segment has a posting row and no abandoned
    /// incremental recovery remains. Conservative dirty progress hints alone
    /// do not imply that an inline-maintained index is missing postings.
    #[serde(default)]
    pub caught_up: bool,
    /// Missing, stale, pending, or internally corrupt index authority.
    #[serde(default)]
    pub rebuild_required: bool,
    /// This handle's writer-owned maintenance receipt. A CLI handle does not
    /// represent another process's worker; watcher status exposes its own receipt.
    #[serde(default)]
    pub background_sync: FtsBackgroundStatus,
}

/// Statistics for a single embedder in the embeddings table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingStats {
    /// Embedder identifier.
    pub embedder_id: String,
    /// Vector dimension.
    pub dimension: i32,
    /// Number of embedded segments.
    pub count: i64,
    /// Earliest embedding timestamp (epoch seconds).
    pub earliest_at: i64,
    /// Latest embedding timestamp (epoch seconds).
    pub latest_at: i64,
}

/// FTS index state for incremental sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsIndexState {
    /// Index version (incremented on schema changes requiring rebuild).
    pub index_version: u32,
    /// Timestamp of last full rebuild (epoch ms).
    pub last_full_rebuild_at: Option<i64>,
    /// Created timestamp (epoch ms).
    pub created_at: i64,
    /// Updated timestamp (epoch ms).
    pub updated_at: i64,
}

/// Per-pane FTS indexing progress for batched rebuild.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsPaneProgress {
    /// Pane ID.
    pub pane_id: u64,
    /// Last indexed segment sequence number.
    pub last_indexed_seq: u64,
    /// Segments known indexed through this progress cursor, including existing
    /// postings traversed again after a retention rewind.
    pub indexed_count: u64,
    /// Timestamp of last indexing (epoch ms).
    pub last_indexed_at: i64,
}

/// Result of an incremental FTS sync operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsSyncResult {
    /// Number of segments indexed in this sync.
    pub segments_indexed: u64,
    /// Distinct panes brought fully up to their committed frontier by this invocation.
    pub panes_processed: u64,
    /// Whether this operation performed a full rebuild.
    pub full_rebuild: bool,
    /// No dirty panes remained when the final writer turn committed.
    pub caught_up: bool,
    /// An incremental invocation stopped at its finite work budget.
    pub budget_exhausted: bool,
    /// Missing, stale or corrupt authority requires an explicit atomic rebuild.
    pub rebuild_required: bool,
    /// Duration of sync in milliseconds.
    pub duration_ms: u64,
    /// Any errors encountered (non-fatal).
    pub warnings: Vec<String>,
}

/// Exact logical work receipt for a bounded incremental catch-up invocation.
///
/// Progress can examine already indexed rows after a retention rewind. Those
/// rows consume the work budget but never inflate `result.segments_indexed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsCatchUpResult {
    /// Completion state and count of newly committed postings.
    pub result: FtsSyncResult,
    /// Rows examined and covered by committed progress checkpoints.
    pub rows_examined: u64,
    /// Stored UTF-8 bytes in the checkpointed prefix, including existing
    /// postings. This is logical content accounting, not physical I/O: the
    /// row-bounded length lookahead used to choose the prefix is not included.
    pub bytes_examined: u64,
    /// Stored UTF-8 bytes inserted as new postings by this invocation.
    pub bytes_indexed: u64,
    /// Settled writer turns, including a no-work or rebuild-required response.
    pub writer_turns: u64,
}

// ── ft-8bvg0 slice 3: Section 3 finish (pane / event / session) ─────

/// Pane metadata and observation state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneRecord {
    /// Pane ID (from WezTerm).
    pub pane_id: u64,
    /// Stable pane UUID (persists across renames/moves).
    pub pane_uuid: Option<String>,
    /// Domain name.
    pub domain: String,
    /// Window ID.
    pub window_id: Option<u64>,
    /// Tab ID.
    pub tab_id: Option<u64>,
    /// Pane title.
    pub title: Option<String>,
    /// Current working directory.
    pub cwd: Option<String>,
    /// TTY name.
    pub tty_name: Option<String>,
    /// First seen timestamp (epoch ms).
    pub first_seen_at: i64,
    /// Last seen timestamp (epoch ms).
    pub last_seen_at: i64,
    /// Whether to observe this pane.
    pub observed: bool,
    /// Reason for ignoring (if not observed).
    pub ignore_reason: Option<String>,
    /// When observation decision was made (epoch ms).
    pub last_decision_at: Option<i64>,
}

/// A stored event (pattern detection).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredEvent {
    /// Event ID.
    pub id: i64,
    /// Pane ID.
    pub pane_id: u64,
    /// Rule ID.
    pub rule_id: String,
    /// Agent type.
    pub agent_type: String,
    /// Event type.
    pub event_type: String,
    /// Severity.
    pub severity: String,
    /// Confidence score.
    pub confidence: f64,
    /// Extracted data (JSON).
    pub extracted: Option<serde_json::Value>,
    /// Original matched text.
    pub matched_text: Option<String>,
    /// Source segment ID.
    pub segment_id: Option<i64>,
    /// Detection timestamp (epoch ms).
    pub detected_at: i64,
    /// Dedupe/identity key for repeated events.
    pub dedupe_key: Option<String>,
    /// When handled (epoch ms, `None` = unhandled).
    pub handled_at: Option<i64>,
    /// Workflow that handled this.
    pub handled_by_workflow_id: Option<String>,
    /// Handling status.
    pub handled_status: Option<String>,
}

/// Authoritative result of attempting to durably record an event.
///
/// A dedupe-key conflict returns the identity of the already-durable row with
/// `inserted == false`. Callers that fan newly persisted events out to live
/// consumers must use [`Self::inserted_event_id`] so a retry cannot masquerade
/// as a new event and retrigger workflows.
#[must_use = "event insertion outcomes must be checked before live publication"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventRecordOutcome {
    event_id: i64,
    inserted: bool,
}

impl EventRecordOutcome {
    pub(crate) const fn new(event_id: i64, inserted: bool) -> Self {
        Self { event_id, inserted }
    }

    /// Identity of the newly inserted row or the existing deduplicated row.
    #[must_use]
    pub const fn event_id(self) -> i64 {
        self.event_id
    }

    /// Whether this call inserted a new durable row.
    #[must_use]
    pub const fn was_inserted(self) -> bool {
        self.inserted
    }

    /// Return an event identity only when this call created the durable row.
    ///
    /// This is the safe handoff for live publication and newly-recorded
    /// metrics: an existing deduplicated row returns `None`.
    #[must_use]
    pub const fn inserted_event_id(self) -> Option<i64> {
        if self.inserted {
            Some(self.event_id)
        } else {
            None
        }
    }
}

/// Opaque ownership proof for one in-flight event delivery.
///
/// A lease does not mark the event handled. Callers must first write and flush
/// the event to their downstream transport, then pass this value back to the
/// storage layer to finalize delivery. If the caller dies before finalization,
/// another consumer may acquire the event after [`Self::expires_at_ms`]. The
/// deadline makes the lease stealable; it does not itself invalidate the token,
/// which remains valid until replaced, finalized, or released.
#[derive(Clone, PartialEq, Eq)]
pub struct EventDeliveryLease {
    event_id: i64,
    token: String,
    acquired_at_ms: i64,
    expires_at_ms: i64,
}

impl EventDeliveryLease {
    pub(crate) fn new(
        event_id: i64,
        token: String,
        acquired_at_ms: i64,
        expires_at_ms: i64,
    ) -> Self {
        Self {
            event_id,
            token,
            acquired_at_ms,
            expires_at_ms,
        }
    }

    /// Event protected by this lease.
    #[must_use]
    pub const fn event_id(&self) -> i64 {
        self.event_id
    }

    /// Epoch-millisecond time at which this lease was acquired.
    #[must_use]
    pub const fn acquired_at_ms(&self) -> i64 {
        self.acquired_at_ms
    }

    /// Epoch-millisecond time at which another consumer may steal this lease.
    /// The token remains valid after this time unless a steal actually occurs.
    #[must_use]
    pub const fn expires_at_ms(&self) -> i64 {
        self.expires_at_ms
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

impl std::fmt::Debug for EventDeliveryLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventDeliveryLease")
            .field("event_id", &self.event_id)
            .field("token", &"<redacted>")
            .field("acquired_at_ms", &self.acquired_at_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// Result of atomically trying to reserve an unhandled event for delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventDeliveryReservation {
    /// This caller owns the returned lease until it finalizes, releases, or a
    /// later reservation replaces its token after the soft expiry deadline.
    Acquired(EventDeliveryLease),
    /// Another token currently owns the unhandled event and becomes stealable
    /// at this epoch-ms deadline. It may remain the owner after the deadline
    /// until a reservation actually replaces it. The caller must retain its
    /// cursor and retry on a bounded polling cadence so an early release is
    /// observed promptly; the deadline says when stealing becomes eligible,
    /// not when retrying first becomes legal.
    LeasedUntil { expires_at_ms: i64 },
    /// The event was already handled or disappeared after the caller read it.
    /// It must not be emitted; a fresh durable query may safely move past it.
    AlreadyHandledOrMissing,
}

/// Stored annotations for an event (bd-1yk8).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EventAnnotations {
    /// Current triage state, if set.
    pub triage_state: Option<String>,
    /// When triage state last changed (epoch ms).
    pub triage_updated_at: Option<i64>,
    /// Who changed triage state last (optional).
    pub triage_updated_by: Option<String>,
    /// Free-form operator note (redacted at write time).
    pub note: Option<String>,
    /// When note was last updated (epoch ms).
    pub note_updated_at: Option<i64>,
    /// Who updated the note last (optional).
    pub note_updated_by: Option<String>,
    /// Labels attached to the event (sorted).
    pub labels: Vec<String>,
}

/// Persistent mute record for event identity keys.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMuteRecord {
    /// Identity key (hashed).
    pub identity_key: String,
    /// Scope of mute (workspace/global).
    pub scope: String,
    /// Creation timestamp (epoch ms).
    pub created_at: i64,
    /// Optional expiry timestamp (epoch ms).
    pub expires_at: Option<i64>,
    /// Optional actor identifier.
    pub created_by: Option<String>,
    /// Optional reason.
    pub reason: Option<String>,
}

/// Agent session record for tracking agent timeline and token usage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSessionRecord {
    /// Session ID (auto-assigned).
    pub id: i64,
    /// Pane ID.
    pub pane_id: u64,
    /// Agent type (codex, claude_code, gemini, unknown).
    pub agent_type: String,
    /// Agent's internal session ID if available.
    pub session_id: Option<String>,
    /// External correlation ID (e.g., cass session).
    pub external_id: Option<String>,
    /// External correlation metadata (JSON).
    pub external_meta: Option<serde_json::Value>,
    /// Session start timestamp (epoch ms).
    pub started_at: i64,
    /// Session end timestamp (epoch ms, `None` = active).
    pub ended_at: Option<i64>,
    /// End reason (completed, limit_reached, error, manual).
    pub end_reason: Option<String>,
    /// Total tokens used.
    pub total_tokens: Option<i64>,
    /// Input tokens.
    pub input_tokens: Option<i64>,
    /// Output tokens.
    pub output_tokens: Option<i64>,
    /// Cached tokens.
    pub cached_tokens: Option<i64>,
    /// Reasoning tokens (for models that expose this).
    pub reasoning_tokens: Option<i64>,
    /// Model name.
    pub model_name: Option<String>,
    /// Estimated cost in USD.
    pub estimated_cost_usd: Option<f64>,
}

impl AgentSessionRecord {
    /// Create a new session record for starting a session.
    /// Per ft-8bvg0 slice 3: depends on `super::now_ms` from
    /// storage.rs (which is `pub fn`, so the dep stays clean).
    #[must_use]
    pub fn new_start(pane_id: u64, agent_type: &str) -> Self {
        Self {
            id: 0, // Will be assigned by DB
            pane_id,
            agent_type: agent_type.to_string(),
            session_id: None,
            external_id: None,
            external_meta: None,
            started_at: super::now_ms(),
            ended_at: None,
            end_reason: None,
            total_tokens: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            reasoning_tokens: None,
            model_name: None,
            estimated_cost_usd: None,
        }
    }
}

// ── ft-8bvg0 slice 4: Timeline data model (Section 4 first half) ────

/// Type of correlation between events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CorrelationType {
    /// Usage limit event followed by new session (failover).
    Failover,
    /// One event triggers another in cascade.
    Cascade,
    /// Events close in time (within window).
    Temporal,
    /// Events from the same workflow run.
    WorkflowGroup,
    /// Events with same dedupe key pattern.
    DedupeGroup,
}

impl std::fmt::Display for CorrelationType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failover => write!(f, "failover"),
            Self::Cascade => write!(f, "cascade"),
            Self::Temporal => write!(f, "temporal"),
            Self::WorkflowGroup => write!(f, "workflow_group"),
            Self::DedupeGroup => write!(f, "dedupe_group"),
        }
    }
}

/// A correlation between multiple events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Correlation {
    /// Unique correlation ID.
    pub id: String,
    /// IDs of correlated events.
    pub event_ids: Vec<i64>,
    /// Type of correlation.
    pub correlation_type: CorrelationType,
    /// Confidence score (0.0–1.0).
    pub confidence: f64,
    /// Human-readable description.
    pub description: String,
}

/// Reference to a correlation (lightweight).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorrelationRef {
    /// Correlation ID.
    pub id: String,
    /// Correlation type.
    pub correlation_type: CorrelationType,
}

/// Pane information snapshot for timeline events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneInfo {
    /// Pane ID.
    pub pane_id: u64,
    /// Stable pane UUID.
    pub pane_uuid: Option<String>,
    /// Agent type detected in pane.
    pub agent_type: Option<String>,
    /// Domain (local, ssh, etc.).
    pub domain: String,
    /// Current working directory.
    pub cwd: Option<String>,
    /// Pane title.
    pub title: Option<String>,
}

/// Information about how an event was handled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandledInfo {
    /// When handled (epoch ms).
    pub handled_at: i64,
    /// Workflow that handled this.
    pub workflow_id: Option<String>,
    /// Handling status.
    pub status: String,
}

/// An event enriched with pane info and correlations for
/// timeline display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineEvent {
    /// Event ID.
    pub id: i64,
    /// Detection timestamp (epoch ms).
    pub timestamp: i64,
    /// Pane information.
    pub pane_info: PaneInfo,
    /// Rule that triggered this event.
    pub rule_id: String,
    /// Event type.
    pub event_type: String,
    /// Severity level.
    pub severity: String,
    /// Confidence score.
    pub confidence: f64,
    /// Handling information (if handled).
    pub handled: Option<HandledInfo>,
    /// References to correlations involving this event.
    pub correlations: Vec<CorrelationRef>,
    /// Brief summary for display.
    pub summary: Option<String>,
}

/// A timeline of events across panes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Timeline {
    /// Start of time range (epoch ms).
    pub start: i64,
    /// End of time range (epoch ms).
    pub end: i64,
    /// Events in chronological order.
    pub events: Vec<TimelineEvent>,
    /// All correlations referenced by events.
    pub correlations: Vec<Correlation>,
    /// Total event count (may be more than `events.len()` if paginated).
    pub total_count: u64,
    /// Whether there are more events beyond this page.
    pub has_more: bool,
}

/// Query parameters for timeline.
#[derive(Debug, Clone, Default)]
pub struct TimelineQuery {
    /// Start of time range (epoch ms, inclusive).
    pub start: Option<i64>,
    /// End of time range (epoch ms, inclusive).
    pub end: Option<i64>,
    /// Filter by pane IDs.
    pub pane_ids: Option<Vec<u64>>,
    /// Filter by severity levels.
    pub severities: Option<Vec<String>>,
    /// Filter by event types.
    pub event_types: Option<Vec<String>>,
    /// Filter by agent types.
    pub agent_types: Option<Vec<String>>,
    /// Only unhandled events.
    pub unhandled_only: bool,
    /// Include correlations.
    pub include_correlations: bool,
    /// Maximum events to return.
    pub limit: usize,
    /// Offset for pagination.
    pub offset: usize,
}

impl TimelineQuery {
    /// Create a new query with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limit: 100,
            include_correlations: true,
            ..Default::default()
        }
    }

    /// Set time range.
    #[must_use]
    pub fn with_range(mut self, start: i64, end: i64) -> Self {
        self.start = Some(start);
        self.end = Some(end);
        self
    }

    /// Filter by panes.
    #[must_use]
    pub fn with_panes(mut self, pane_ids: Vec<u64>) -> Self {
        self.pane_ids = Some(pane_ids);
        self
    }

    /// Filter by severities.
    #[must_use]
    pub fn with_severities(mut self, severities: Vec<String>) -> Self {
        self.severities = Some(severities);
        self
    }

    /// Only show unhandled events.
    #[must_use]
    pub fn unhandled_only(mut self) -> Self {
        self.unhandled_only = true;
        self
    }

    /// Set pagination.
    #[must_use]
    pub fn with_pagination(mut self, limit: usize, offset: usize) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

// ── ft-8bvg0 slice 5: workflow + audit + metrics records ────────────

/// Workflow execution record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRecord {
    /// Execution ID.
    pub id: String,
    /// Workflow name.
    pub workflow_name: String,
    /// Pane ID.
    pub pane_id: u64,
    /// Trigger event ID.
    pub trigger_event_id: Option<i64>,
    /// Current step index.
    pub current_step: usize,
    /// Status.
    pub status: String,
    /// Wait condition (JSON).
    pub wait_condition: Option<serde_json::Value>,
    /// Workflow context (JSON).
    pub context: Option<serde_json::Value>,
    /// Result (JSON).
    pub result: Option<serde_json::Value>,
    /// Error message.
    pub error: Option<String>,
    /// Started timestamp (epoch ms).
    pub started_at: i64,
    /// Updated timestamp (epoch ms).
    pub updated_at: i64,
    /// Completed timestamp (epoch ms).
    pub completed_at: Option<i64>,
}

/// Durable admission state for a workflow step. An interrupted in-flight
/// attempt has an unknown delivery outcome and must not be replayed blindly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowAttemptPhase {
    /// The next step has not been admitted yet.
    Ready,
    /// Admission committed before calling the step or performing its effect.
    InFlight,
    /// A retry and its delay committed before sleeping.
    RetryWaiting,
}

/// Authoritative execution budget, separate from advisory workflow step logs.
///
/// Schema v48 intentionally does not backfill this state for older executions:
/// their consumed attempts and elapsed monotonic time cannot be reconstructed
/// safely. New runner starts create this record before any step admission.
/// Missing, malformed, or interrupted in-flight state fails closed on resume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowExecutionBudget {
    /// Strict payload format version; no fields are defaulted on decode.
    pub schema_version: u32,
    /// Compare-and-set revision, also stored independently in the SQL row.
    pub revision: u64,
    /// Original execution timestamp, immutable across restarts.
    pub started_at_ms: i64,
    /// Original runner deadline policy; zero disables the total deadline.
    pub workflow_total_deadline_ms: u64,
    /// Fixed epoch deadline, never recomputed from a resumed invocation.
    pub deadline_at_ms: Option<i64>,
    /// Wall-clock high-water mark used to reject observed clock rollback.
    pub last_observed_at_ms: i64,
    /// Remaining allowance after both wall-clock and monotonic elapsed time.
    pub remaining_ms: Option<u64>,
    /// Authoritative resume cursor, independent of step-log ordering.
    pub current_step: usize,
    /// Consecutive retry ordinal already admitted for this step.
    pub retries: usize,
    /// Retry policy captured from the runner at original admission.
    pub max_retries_per_step: usize,
    /// Backoff policy captured from the runner at original admission.
    pub retry_backoff_multiplier: f64,
    /// Durable delivery state of the current attempt.
    pub phase: WorkflowAttemptPhase,
    /// Earliest epoch time at which the committed retry may execute.
    pub retry_not_before_ms: Option<i64>,
    /// Requested retry delay, retained for audit and replay inspection.
    pub retry_base_delay_ms: u64,
    /// Actual backoff delay, retained even when the total deadline is shorter.
    pub retry_effective_delay_ms: u64,
}

impl WorkflowExecutionBudget {
    /// Maximum supported finite workflow duration (24 hours).
    pub const MAX_TOTAL_DEADLINE_MS: u64 = 24 * 60 * 60 * 1000;

    /// Create a fresh budget from the original execution start and runner
    /// policy. Setup time consumes the same allowance as step execution.
    pub fn new(
        started_at_ms: i64,
        now_ms: i64,
        workflow_total_deadline_ms: u64,
        max_retries_per_step: usize,
        retry_backoff_multiplier: f64,
    ) -> Result<Self, &'static str> {
        if started_at_ms < 0 || now_ms < started_at_ms {
            return Err("workflow_budget_clock_rollback");
        }
        if workflow_total_deadline_ms > Self::MAX_TOTAL_DEADLINE_MS {
            return Err("workflow_budget_invalid_deadline");
        }
        let deadline_at_ms = if workflow_total_deadline_ms == 0 {
            None
        } else {
            Some(
                started_at_ms
                    .checked_add(
                        i64::try_from(workflow_total_deadline_ms)
                            .map_err(|_| "workflow_budget_invalid_deadline")?,
                    )
                    .ok_or("workflow_budget_invalid_deadline")?,
            )
        };
        let budget = Self {
            schema_version: 1,
            revision: 0,
            started_at_ms,
            workflow_total_deadline_ms,
            deadline_at_ms,
            last_observed_at_ms: now_ms,
            remaining_ms: deadline_at_ms
                .map(|deadline| u64::try_from(deadline.saturating_sub(now_ms).max(0)).unwrap_or(0)),
            current_step: 0,
            retries: 0,
            max_retries_per_step,
            retry_backoff_multiplier,
            phase: WorkflowAttemptPhase::Ready,
            retry_not_before_ms: None,
            retry_base_delay_ms: 0,
            retry_effective_delay_ms: 0,
        };
        budget.validate()?;
        Ok(budget)
    }

    /// Validate a complete persisted payload without repairing or defaulting
    /// missing authority. Errors are finite, content-free reason codes.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != 1
            || i64::try_from(self.revision).is_err()
            || i64::try_from(self.current_step).is_err()
            || i64::try_from(self.max_retries_per_step).is_err()
            || self.started_at_ms < 0
            || self.last_observed_at_ms < self.started_at_ms
            || self.retries > self.max_retries_per_step
            || !self.retry_backoff_multiplier.is_finite()
            || self.retry_backoff_multiplier < 1.0
        {
            return Err("workflow_budget_invalid_state");
        }
        if self.workflow_total_deadline_ms > Self::MAX_TOTAL_DEADLINE_MS {
            return Err("workflow_budget_invalid_deadline");
        }
        match (self.deadline_at_ms, self.remaining_ms) {
            (None, None) if self.workflow_total_deadline_ms == 0 => {}
            (Some(deadline), Some(remaining)) if self.workflow_total_deadline_ms > 0 => {
                let duration = i64::try_from(self.workflow_total_deadline_ms)
                    .map_err(|_| "workflow_budget_invalid_deadline")?;
                if self.started_at_ms.checked_add(duration) != Some(deadline)
                    || remaining > self.workflow_total_deadline_ms
                    || remaining
                        > u64::try_from(deadline.saturating_sub(self.last_observed_at_ms).max(0))
                            .unwrap_or(0)
                {
                    return Err("workflow_budget_invalid_deadline");
                }
            }
            _ => return Err("workflow_budget_invalid_deadline"),
        }
        if self.retries == 0 {
            if self.phase == WorkflowAttemptPhase::RetryWaiting
                || self.retry_not_before_ms.is_some()
                || self.retry_base_delay_ms != 0
                || self.retry_effective_delay_ms != 0
            {
                return Err("workflow_budget_invalid_retry");
            }
        } else if self.phase == WorkflowAttemptPhase::Ready
            || self
                .retry_not_before_ms
                .is_none_or(|at| at < self.started_at_ms)
            || self.retry_effective_delay_ms < self.retry_base_delay_ms
        {
            return Err("workflow_budget_invalid_retry");
        }
        Ok(())
    }

    /// Charge time since the last successful budget persistence. Monotonic
    /// time prevents an in-process clock adjustment from refunding allowance;
    /// the immutable epoch deadline also charges downtime across restart.
    /// An observed wall-clock rollback is refused rather than guessed around.
    pub fn observe_time(
        &mut self,
        now_ms: i64,
        elapsed_monotonic_ms: u64,
    ) -> Result<(), &'static str> {
        self.validate()?;
        if now_ms < self.last_observed_at_ms {
            return Err("workflow_budget_clock_rollback");
        }
        let wall_elapsed = u64::try_from(now_ms - self.last_observed_at_ms)
            .map_err(|_| "workflow_budget_clock_rollback")?;
        self.last_observed_at_ms = now_ms;
        if let (Some(remaining), Some(deadline)) = (self.remaining_ms, self.deadline_at_ms) {
            let until_deadline = u64::try_from(deadline.saturating_sub(now_ms).max(0)).unwrap_or(0);
            let remaining = remaining
                .saturating_sub(wall_elapsed.max(elapsed_monotonic_ms))
                .min(until_deadline);
            self.remaining_ms = Some(remaining);
            if remaining == 0 {
                return Err("workflow_budget_expired");
            }
        }
        Ok(())
    }

    /// Check immutable policy, non-refundable time and legal admission
    /// transitions before the writer commits a new revision.
    pub(crate) fn validate_successor(&self, next: &Self) -> Result<(), &'static str> {
        self.validate()?;
        next.validate()?;
        if self.revision.checked_add(1) != Some(next.revision)
            || self.started_at_ms != next.started_at_ms
            || self.workflow_total_deadline_ms != next.workflow_total_deadline_ms
            || self.deadline_at_ms != next.deadline_at_ms
            || self.max_retries_per_step != next.max_retries_per_step
            || self.retry_backoff_multiplier.to_bits() != next.retry_backoff_multiplier.to_bits()
            || next.last_observed_at_ms < self.last_observed_at_ms
            || next.remaining_ms > self.remaining_ms
        {
            return Err("workflow_budget_invalid_transition");
        }
        if let (Some(previous), Some(remaining)) = (self.remaining_ms, next.remaining_ms) {
            let wall_elapsed = u64::try_from(next.last_observed_at_ms - self.last_observed_at_ms)
                .map_err(|_| "workflow_budget_invalid_transition")?;
            if remaining > previous.saturating_sub(wall_elapsed) {
                return Err("workflow_budget_invalid_transition");
            }
        }
        let same_attempt = next.current_step == self.current_step && next.retries == self.retries;
        let valid = match (self.phase, next.phase) {
            (
                WorkflowAttemptPhase::Ready | WorkflowAttemptPhase::RetryWaiting,
                WorkflowAttemptPhase::InFlight,
            ) => same_attempt,
            (WorkflowAttemptPhase::Ready, WorkflowAttemptPhase::Ready)
            | (WorkflowAttemptPhase::InFlight, WorkflowAttemptPhase::InFlight)
            | (WorkflowAttemptPhase::RetryWaiting, WorkflowAttemptPhase::RetryWaiting) => {
                same_attempt
            }
            (WorkflowAttemptPhase::InFlight, WorkflowAttemptPhase::RetryWaiting) => {
                next.current_step == self.current_step
                    && self.retries.checked_add(1) == Some(next.retries)
            }
            (WorkflowAttemptPhase::InFlight, WorkflowAttemptPhase::Ready) => next.retries == 0,
            _ => false,
        };
        if !valid {
            return Err("workflow_budget_invalid_transition");
        }
        if self.phase == WorkflowAttemptPhase::RetryWaiting
            && next.phase == WorkflowAttemptPhase::InFlight
            && next
                .retry_not_before_ms
                .is_none_or(|at| next.last_observed_at_ms < at)
        {
            return Err("workflow_budget_retry_not_due");
        }
        if self.phase == WorkflowAttemptPhase::InFlight
            && next.phase == WorkflowAttemptPhase::RetryWaiting
        {
            let delay = i64::try_from(next.retry_effective_delay_ms)
                .map_err(|_| "workflow_budget_retry_delay_overflow")?;
            let not_before = next
                .last_observed_at_ms
                .checked_add(delay)
                .ok_or("workflow_budget_retry_delay_overflow")?;
            if next.retry_not_before_ms != Some(not_before) {
                return Err("workflow_budget_invalid_retry");
            }
        }
        if (self.phase == next.phase || self.phase == WorkflowAttemptPhase::RetryWaiting)
            && (self.retry_not_before_ms != next.retry_not_before_ms
                || self.retry_base_delay_ms != next.retry_base_delay_ms
                || self.retry_effective_delay_ms != next.retry_effective_delay_ms)
        {
            return Err("workflow_budget_invalid_transition");
        }
        Ok(())
    }
}

/// Workflow action plan record (canonical JSON + hash).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowActionPlanRecord {
    /// Workflow execution ID (foreign key).
    pub workflow_id: String,
    /// Content-addressed plan ID.
    pub plan_id: String,
    /// Plan hash (sha256 prefix).
    pub plan_hash: String,
    /// Canonical JSON representation of the plan.
    pub plan_json: String,
    /// Creation timestamp (epoch ms).
    pub created_at: i64,
}

/// Prepared action plan record (plan preview awaiting commit).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparedPlanRecord {
    /// Content-addressed plan ID.
    pub plan_id: String,
    /// Plan hash (sha256 prefix).
    pub plan_hash: String,
    /// Workspace scope for the plan.
    pub workspace_id: String,
    /// Action kind this plan represents (send_text, workflow_run, etc.).
    pub action_kind: String,
    /// Target pane ID (if applicable).
    pub pane_id: Option<u64>,
    /// Stable pane UUID (if known).
    pub pane_uuid: Option<String>,
    /// Action parameters (JSON, redacted as needed).
    pub params_json: Option<String>,
    /// Redacted plan JSON for preview.
    pub plan_json: String,
    /// Whether approval is required before commit.
    pub requires_approval: bool,
    /// Creation timestamp (epoch ms).
    pub created_at: i64,
    /// Expiration timestamp (epoch ms).
    pub expires_at: i64,
    /// When the plan was consumed (commit attempted).
    pub consumed_at: Option<i64>,
}

/// Maintenance log record for system events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceRecord {
    /// Maintenance record ID.
    pub id: i64,
    /// Event type (startup, shutdown, vacuum, retention_cleanup, error).
    pub event_type: String,
    /// Optional message.
    pub message: Option<String>,
    /// Optional JSON metadata.
    pub metadata: Option<String>,
    /// Timestamp (epoch ms).
    pub timestamp: i64,
}

/// Secret scan report record stored for incremental resumes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretScanReportRecord {
    /// Report ID.
    pub id: i64,
    /// Stable hash of the scan scope (filters).
    pub scope_hash: String,
    /// JSON representation of the scan scope.
    pub scope_json: String,
    /// Report schema version.
    pub report_version: i64,
    /// Last segment ID scanned (checkpoint).
    pub last_segment_id: Option<i64>,
    /// Full report payload (JSON).
    pub report_json: String,
    /// Timestamp when the report was created (epoch ms).
    pub created_at: i64,
}

/// Type of usage metric being recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricType {
    /// Tokens consumed by an API call.
    TokenUsage,
    /// Cost in USD.
    ApiCost,
    /// API call count.
    ApiCall,
    /// Rate limit event.
    RateLimitHit,
    /// Workflow execution cost.
    WorkflowCost,
    /// Session duration in seconds.
    SessionDuration,
}

impl MetricType {
    /// Convert to the SQL-stored string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            MetricType::TokenUsage => "token_usage",
            MetricType::ApiCost => "api_cost",
            MetricType::ApiCall => "api_call",
            MetricType::RateLimitHit => "rate_limit_hit",
            MetricType::WorkflowCost => "workflow_cost",
            MetricType::SessionDuration => "session_duration",
        }
    }
}

impl std::str::FromStr for MetricType {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "token_usage" => Ok(MetricType::TokenUsage),
            "api_cost" => Ok(MetricType::ApiCost),
            "api_call" => Ok(MetricType::ApiCall),
            "rate_limit_hit" => Ok(MetricType::RateLimitHit),
            "workflow_cost" => Ok(MetricType::WorkflowCost),
            "session_duration" => Ok(MetricType::SessionDuration),
            _ => Err(format!("Unknown metric type: {s}")),
        }
    }
}

impl std::fmt::Display for MetricType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A usage metric record for analytics tracking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageMetricRecord {
    /// Record ID (0 for new records).
    pub id: i64,
    /// When the metric was recorded (epoch ms).
    pub timestamp: i64,
    /// Type of metric.
    pub metric_type: MetricType,
    /// Optional pane ID (None for global metrics).
    pub pane_id: Option<u64>,
    /// Optional agent type (codex, claude_code, gemini).
    pub agent_type: Option<String>,
    /// Optional account reference.
    pub account_id: Option<String>,
    /// Optional workflow execution reference.
    pub workflow_id: Option<String>,
    /// For countable metrics.
    pub count: Option<i64>,
    /// For costs (USD).
    pub amount: Option<f64>,
    /// For token counts.
    pub tokens: Option<i64>,
    /// Optional JSON metadata.
    pub metadata: Option<String>,
    /// When the record was created (epoch ms).
    pub created_at: i64,
}

/// Durable rate/usage-limit window keyed by pane and account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWindowRecord {
    /// Record ID (0 for new records).
    pub id: i64,
    /// Pane where the limit was detected.
    pub pane_id: u64,
    /// Service/provider namespace for the account key.
    pub service: String,
    /// Stable account key. Uses `unknown` when the detector lacks account context.
    pub account_id: String,
    /// Row ID in `accounts` when the account was resolved from the existing table.
    pub account_db_id: Option<i64>,
    /// True when `account_db_id` points at a known account row.
    pub account_known: bool,
    /// Agent type that emitted the limit event.
    pub agent_type: Option<String>,
    /// Rule that fired.
    pub rule_id: String,
    /// Event type that fired.
    pub event_type: String,
    /// First detected time for this pane/account window.
    pub limited_at: i64,
    /// Parsed reset deadline, if available.
    pub reset_at: Option<i64>,
    /// How `reset_at` was derived: `absolute`, `retry_after`, or `unknown_ttl`.
    pub reset_source: String,
    /// Original reset/retry-after text from the detector.
    pub reset_text: Option<String>,
    /// Conservative TTL applied when reset text is missing or unparseable.
    pub conservative_ttl_ms: i64,
    /// Most recent detection time for this pane/account window.
    pub last_seen_at: i64,
    /// Number of detections folded into this idempotent row.
    pub seen_count: i64,
    /// Optional JSON metadata.
    pub metadata: Option<String>,
    /// Row creation time.
    pub created_at: i64,
    /// Row update time.
    pub updated_at: i64,
}

impl LimitWindowRecord {
    /// Effective reset deadline (epoch ms): the parsed [`Self::reset_at`] when
    /// known, otherwise the conservative deadline
    /// `last_seen_at + conservative_ttl_ms`. Saturating so a corrupt TTL can
    /// never overflow.
    #[must_use]
    pub fn effective_reset_at_ms(&self) -> i64 {
        self.reset_at
            .unwrap_or_else(|| self.last_seen_at.saturating_add(self.conservative_ttl_ms))
    }

    /// True when the window is still limiting at `now_ms` (its effective reset
    /// deadline is in the future).
    #[must_use]
    pub fn is_active(&self, now_ms: i64) -> bool {
        self.effective_reset_at_ms() > now_ms
    }

    /// True unless the reset deadline was a conservative fallback derived from
    /// an unparseable/missing reset (`reset_source == "unknown_ttl"`).
    #[must_use]
    pub fn reset_known(&self) -> bool {
        self.reset_source != "unknown_ttl"
    }
}

/// Aggregated daily summary row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyMetricSummary {
    /// Day as epoch ms (midnight UTC).
    pub day_ts: i64,
    /// Agent type (None for mixed).
    pub agent_type: Option<String>,
    /// Total tokens across all metrics for the day.
    pub total_tokens: i64,
    /// Total cost in USD.
    pub total_cost: f64,
    /// Number of metric events.
    pub event_count: i64,
}

/// Per-agent metric breakdown.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMetricBreakdown {
    /// Agent type.
    pub agent_type: String,
    /// Total tokens consumed.
    pub total_tokens: i64,
    /// Total cost in USD.
    pub total_cost: f64,
    /// Average tokens per event.
    pub avg_tokens_per_event: f64,
}

/// Query filter for usage metrics.
#[derive(Debug, Clone, Default)]
pub struct MetricQuery {
    /// Filter by metric type.
    pub metric_type: Option<MetricType>,
    /// Filter by agent type.
    pub agent_type: Option<String>,
    /// Filter by account ID.
    pub account_id: Option<String>,
    /// Filter since timestamp (epoch ms).
    pub since: Option<i64>,
    /// Filter until timestamp (epoch ms).
    pub until: Option<i64>,
    /// Maximum results.
    pub limit: Option<usize>,
}

// ── ft-8bvg0 slice 6: notification + saved search + bookmark +
//                     approval token + pane reservation ─────────────

/// Status of a notification delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationStatus {
    /// Notification created, delivery not yet attempted.
    Pending,
    /// Successfully delivered.
    Sent,
    /// Delivery failed.
    Failed,
    /// Delivery was throttled / rate-limited.
    Throttled,
    /// Delivery was admitted, but its terminal outcome is not confirmed.
    /// This is never permission to retry the external effect.
    Indeterminate,
}

impl NotificationStatus {
    /// Convert to the SQL-stored string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            NotificationStatus::Pending => "pending",
            NotificationStatus::Sent => "sent",
            NotificationStatus::Failed => "failed",
            NotificationStatus::Throttled => "throttled",
            NotificationStatus::Indeterminate => "indeterminate",
        }
    }
}

impl std::str::FromStr for NotificationStatus {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "pending" => Ok(NotificationStatus::Pending),
            "sent" => Ok(NotificationStatus::Sent),
            "failed" => Ok(NotificationStatus::Failed),
            "throttled" => Ok(NotificationStatus::Throttled),
            "indeterminate" => Ok(NotificationStatus::Indeterminate),
            _ => Err(format!("Unknown notification status: {s}")),
        }
    }
}

impl std::fmt::Display for NotificationStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Durable progress for one immutable notification destination and policy.
///
/// The route key is a SHA-256 digest of the configured delivery route. A new
/// identity starts at the current event high-water mark; reopening the same
/// identity preserves its committed cursor even if history has been purged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationDeliveryCursor {
    /// Digest of the exact destination and notification policy.
    pub route_key: String,
    /// Last durably inspected event and its retention epoch.
    pub cursor: crate::event_stream::DurableStreamCursor,
    /// Compare-and-set revision; never inferred from advisory history.
    pub revision: u64,
}

/// Proof returned only after a new external-effect admission commits.
///
/// An existing ledger row, a cursor read, or a lost writer acknowledgement
/// cannot recreate this value. Its private token is used only for settlement.
pub struct NotificationDeliveryClaim {
    pub(super) route_key: String,
    pub(super) cursor_epoch: String,
    pub(super) event_id: i64,
    pub(super) attempt_token: String,
    pub(super) history_id: i64,
}

impl NotificationDeliveryClaim {
    /// Advisory history identity for reporting, never for replay admission.
    #[must_use]
    pub fn history_id(&self) -> i64 {
        self.history_id
    }
}

impl std::fmt::Debug for NotificationDeliveryClaim {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NotificationDeliveryClaim")
            .field("route_key", &self.route_key)
            .field("event_id", &self.event_id)
            .field("history_id", &self.history_id)
            .finish_non_exhaustive()
    }
}

/// One committed scan advance. Only a present, newly issued claim permits a
/// transport call; an advance without a claim deliberately filtered the row.
#[derive(Debug)]
pub struct NotificationDeliveryAdmission {
    /// Cursor committed in the same transaction as the optional claim.
    pub cursor: NotificationDeliveryCursor,
    /// Present only for a newly committed external-effect admission.
    pub claim: Option<NotificationDeliveryClaim>,
}

/// A notification history record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationHistoryRecord {
    /// Record ID (0 for new records).
    pub id: i64,
    /// When the notification was created (epoch ms).
    pub timestamp: i64,
    /// Optional event ID that triggered the notification.
    pub event_id: Option<i64>,
    /// Delivery channel (webhook, desktop, slack, etc.).
    pub channel: String,
    /// Notification title.
    pub title: String,
    /// Notification body.
    pub body: String,
    /// Severity level (info, warning, error, critical).
    pub severity: String,
    /// Delivery status.
    pub status: NotificationStatus,
    /// Error message if delivery failed.
    pub error_message: Option<String>,
    /// When notification was acknowledged (epoch ms).
    pub acknowledged_at: Option<i64>,
    /// Who acknowledged the notification.
    pub acknowledged_by: Option<String>,
    /// Action taken in response.
    pub action_taken: Option<String>,
    /// Number of retry attempts.
    pub retry_count: i64,
    /// Optional JSON metadata.
    pub metadata: Option<String>,
    /// When the record was created (epoch ms).
    pub created_at: i64,
}

/// Query filter for notification history.
#[derive(Debug, Clone, Default)]
pub struct NotificationHistoryQuery {
    /// Filter since timestamp (epoch ms).
    pub since: Option<i64>,
    /// Filter until timestamp (epoch ms).
    pub until: Option<i64>,
    /// Filter by channel.
    pub channel: Option<String>,
    /// Filter by status.
    pub status: Option<NotificationStatus>,
    /// Filter by event ID.
    pub event_id: Option<i64>,
    /// Maximum results (default 100).
    pub limit: Option<usize>,
}

/// Saved search record for reusable queries and scheduling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSearchRecord {
    /// Stable saved search identifier.
    pub id: String,
    /// Human-friendly name (unique).
    pub name: String,
    /// FTS query string.
    pub query: String,
    /// Optional scope to a pane.
    pub pane_id: Option<u64>,
    /// Maximum number of results.
    pub limit: i64,
    /// Since window mode (`last_run` or `fixed`).
    pub since_mode: String,
    /// Fixed since timestamp (epoch ms) when `since_mode="fixed"`.
    pub since_ms: Option<i64>,
    /// Optional schedule interval (ms). `None` means manual-only.
    pub schedule_interval_ms: Option<i64>,
    /// Whether the search is enabled for scheduling.
    pub enabled: bool,
    /// Start of the last successful run (epoch ms), used as the next search window.
    pub last_run_at: Option<i64>,
    /// Result count for the last successful run.
    pub last_result_count: Option<i64>,
    /// Last run error (if any).
    pub last_error: Option<String>,
    /// Created timestamp (epoch ms).
    pub created_at: i64,
    /// Updated timestamp (epoch ms).
    pub updated_at: i64,
}

/// A pane bookmark record binding an alias (and optional tags) to a pane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneBookmarkRecord {
    pub id: i64,
    pub pane_id: u64,
    pub alias: String,
    pub tags: Option<Vec<String>>,
    pub description: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Default since-mode: `last_run`.
pub const SAVED_SEARCH_SINCE_MODE_LAST_RUN: &str = "last_run";
/// Fixed since-mode uses the stored `since_ms` value.
pub const SAVED_SEARCH_SINCE_MODE_FIXED: &str = "fixed";
/// Canonical value mirrored from `TuningConfig::SearchTuning`.
pub const SAVED_SEARCH_DEFAULT_LIMIT: i64 =
    crate::tuning_config::SearchTuning::DEFAULT_SAVED_SEARCH_LIMIT as i64;

impl SavedSearchRecord {
    /// Build a new saved search record with defaults. Per
    /// ft-8bvg0 slice 6: `super::now_ms` keeps the cross-module
    /// dep clean; `rand::random` for the random suffix.
    #[must_use]
    pub fn new(
        name: String,
        query: String,
        pane_id: Option<u64>,
        limit: i64,
        since_mode: String,
        since_ms: Option<i64>,
    ) -> Self {
        let now = super::now_ms();
        let random: u32 = rand::random();
        let id = format!("ss-{now}-{random:08x}");
        Self {
            id,
            name,
            query,
            pane_id,
            limit,
            since_mode,
            since_ms,
            schedule_interval_ms: None,
            enabled: false,
            last_run_at: None,
            last_result_count: None,
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/// Approval token record for allow-once approvals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalTokenRecord {
    /// Token record ID.
    pub id: i64,
    /// Hash of allow-once code (sha256).
    pub code_hash: String,
    /// Created timestamp (epoch ms).
    pub created_at: i64,
    /// Expiration timestamp (epoch ms).
    pub expires_at: i64,
    /// When token was consumed (epoch ms).
    pub used_at: Option<i64>,
    /// Workspace identifier.
    pub workspace_id: String,
    /// Action kind.
    pub action_kind: String,
    /// Target pane ID (if applicable).
    pub pane_id: Option<u64>,
    /// Normalized action fingerprint.
    pub action_fingerprint: String,
    /// Optional plan hash binding (sha256 of bound `ActionPlan`).
    pub plan_hash: Option<String>,
    /// Optional plan schema version.
    pub plan_version: Option<i32>,
    /// Optional human-readable risk summary.
    pub risk_summary: Option<String>,
}

impl ApprovalTokenRecord {
    /// Returns true if the token is unused and unexpired.
    #[must_use]
    pub fn is_active(&self, now_ms: i64) -> bool {
        self.used_at.is_none() && self.expires_at >= now_ms
    }
}

/// A pane reservation representing an exclusive workflow lock on
/// a pane.
///
/// Only one active reservation per pane is allowed.
/// Reservations expire automatically after their TTL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneReservation {
    /// Unique reservation ID.
    pub id: i64,
    /// Pane this reservation applies to.
    pub pane_id: u64,
    /// Kind of owner (e.g. `workflow`, `agent`, `manual`).
    pub owner_kind: String,
    /// Owner identifier (e.g. workflow ID or agent name).
    pub owner_id: String,
    /// Human-readable reason for the reservation.
    pub reason: Option<String>,
    /// When the reservation was created (epoch ms).
    pub created_at: i64,
    /// When the reservation expires (epoch ms).
    pub expires_at: i64,
    /// When the reservation was released (epoch ms), `None` if
    /// still active.
    pub released_at: Option<i64>,
    /// Current status: `active` or `released`.
    pub status: String,
}

impl PaneReservation {
    /// Returns true if the reservation is still active and unexpired.
    #[must_use]
    pub fn is_active(&self, now_ms: i64) -> bool {
        self.status == "active" && self.released_at.is_none() && self.expires_at > now_ms
    }
}

/// Configuration for pane reservation behavior.
#[derive(Debug, Clone)]
pub struct PaneReservationConfig {
    /// Default TTL in milliseconds (5 minutes).
    pub default_ttl_ms: i64,
    /// Maximum allowed TTL in milliseconds (1 hour).
    pub max_ttl_ms: i64,
    /// Release this execution's workflow-owned pane reservation only when its
    /// successful completion is committed. Failed or interrupted work retains it.
    pub auto_release_on_complete: bool,
}

impl Default for PaneReservationConfig {
    fn default() -> Self {
        Self::from(&crate::config::ReservationConfig::default())
    }
}

impl From<&crate::config::ReservationConfig> for PaneReservationConfig {
    fn from(config: &crate::config::ReservationConfig) -> Self {
        // Preserve invalid/overflowed inputs as an invalid policy, so opening
        // storage fails before any database or parent directory is created.
        let milliseconds = |seconds: u64| {
            i64::try_from(seconds)
                .ok()
                .and_then(|seconds| seconds.checked_mul(1000))
                .unwrap_or(0)
        };
        Self {
            default_ttl_ms: milliseconds(config.default_ttl_secs),
            max_ttl_ms: milliseconds(config.max_ttl_secs),
            auto_release_on_complete: config.auto_release_on_complete,
        }
    }
}

impl PaneReservationConfig {
    /// Validate the policy before storage admits reservation mutations.
    pub fn validate(&self) -> crate::Result<()> {
        if self.default_ttl_ms < 1000 || self.max_ttl_ms < self.default_ttl_ms {
            return Err(crate::error::ConfigError::ValidationError(
                "safety.reservations requires 1000 <= default_ttl_ms <= max_ttl_ms; TTLs must fit in signed milliseconds"
                    .to_string(),
            )
            .into());
        }
        Ok(())
    }

    /// Clamp a requested TTL to the allowed range.
    ///
    /// Returns the clamped TTL in milliseconds. The minimum is
    /// 1000 ms (1 second).
    #[must_use]
    pub fn clamp_ttl(&self, requested_ttl_ms: i64) -> i64 {
        // Storage rejects invalid policies. Keep this public helper total for
        // callers inspecting an as-yet unvalidated configuration as well.
        requested_ttl_ms.clamp(1000, self.max_ttl_ms.max(1000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_budget_roundtrip_rejects_missing_unknown_and_invalid_authority() {
        let budget = WorkflowExecutionBudget::new(1_000, 1_100, 10_000, 3, 2.0).unwrap();
        let encoded = serde_json::to_value(&budget).unwrap();
        let decoded: WorkflowExecutionBudget = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded, budget);
        assert_eq!(decoded.remaining_ms, Some(9_900));
        let mut missing = encoded.clone();
        missing.as_object_mut().unwrap().remove("retries");
        assert!(serde_json::from_value::<WorkflowExecutionBudget>(missing).is_err());
        let mut unknown = encoded;
        unknown["future_budget_override"] = serde_json::json!(true);
        assert!(serde_json::from_value::<WorkflowExecutionBudget>(unknown).is_err());
        for multiplier in [f64::NAN, f64::INFINITY, 0.5] {
            assert!(WorkflowExecutionBudget::new(1_000, 1_000, 10_000, 3, multiplier).is_err());
        }
        assert!(WorkflowExecutionBudget::new(i64::MAX, i64::MAX, 1, 3, 2.0).is_err());
        assert!(WorkflowExecutionBudget::new(1_000, 999, 10_000, 3, 2.0).is_err());
    }

    #[test]
    fn workflow_budget_restart_charges_downtime_without_refunding_monotonic_time() {
        let mut budget = WorkflowExecutionBudget::new(1_000, 1_000, 1_000, 3, 2.0).unwrap();
        budget.observe_time(1_100, 250).unwrap();
        assert_eq!(budget.remaining_ms, Some(750));
        for now in [1_200, 1_300, 1_400] {
            budget = serde_json::from_str(&serde_json::to_string(&budget).unwrap()).unwrap();
            budget.observe_time(now, 0).unwrap();
            assert_eq!(budget.deadline_at_ms, Some(2_000));
        }
        assert_eq!(budget.remaining_ms, Some(450));
        assert_eq!(
            budget.observe_time(1_399, 0),
            Err("workflow_budget_clock_rollback")
        );
        assert_eq!(budget.remaining_ms, Some(450));
        assert_eq!(
            budget.observe_time(2_100, 0),
            Err("workflow_budget_expired")
        );
        assert_eq!(budget.remaining_ms, Some(0));
    }

    #[test]
    fn workflow_budget_saturates_elapsed_and_preserves_explicit_disabled_deadline() {
        let mut bounded = WorkflowExecutionBudget::new(10, 10, 100, 0, 1.0).unwrap();
        assert_eq!(
            bounded.observe_time(10, u64::MAX),
            Err("workflow_budget_expired")
        );
        assert_eq!(bounded.remaining_ms, Some(0));
        let mut disabled = WorkflowExecutionBudget::new(10, 10, 0, 0, 1.0).unwrap();
        disabled.observe_time(i64::MAX, u64::MAX).unwrap();
        assert_eq!(disabled.remaining_ms, None);
        assert_eq!(disabled.deadline_at_ms, None);
        assert_eq!(
            disabled.observe_time(10, 0),
            Err("workflow_budget_clock_rollback")
        );
    }

    #[test]
    fn workflow_budget_admission_preserves_retry_and_delay_across_crash_boundaries() {
        let original = WorkflowExecutionBudget::new(1_000, 1_000, 10_000, 1, 2.0).unwrap();
        let mut admitted = original.clone();
        admitted.revision += 1;
        admitted.phase = WorkflowAttemptPhase::InFlight;
        original.validate_successor(&admitted).unwrap();

        // A committed admission survives a crash before the step result. It
        // cannot become a fresh Ready attempt by hydration or a new start.
        let restored: WorkflowExecutionBudget =
            serde_json::from_str(&serde_json::to_string(&admitted).unwrap()).unwrap();
        assert_eq!(restored.phase, WorkflowAttemptPhase::InFlight);
        let mut waiting = restored.clone();
        waiting.revision += 1;
        waiting.phase = WorkflowAttemptPhase::RetryWaiting;
        waiting.retries = 1;
        waiting.retry_base_delay_ms = 500;
        waiting.retry_effective_delay_ms = 500;
        waiting.retry_not_before_ms = Some(1_500);
        restored.validate_successor(&waiting).unwrap();

        // Restart before or after sleeping preserves the same ordinal and
        // not-before authority; admission before the persisted delay fails.
        let mut retry = waiting.clone();
        retry.revision += 1;
        retry.phase = WorkflowAttemptPhase::InFlight;
        retry.observe_time(1_499, 0).unwrap();
        assert_eq!(
            waiting.validate_successor(&retry),
            Err("workflow_budget_retry_not_due")
        );
        retry.observe_time(1_500, 0).unwrap();
        waiting.validate_successor(&retry).unwrap();
        assert_eq!(retry.retries, 1);
        let mut exhausted = retry.clone();
        exhausted.revision += 1;
        exhausted.phase = WorkflowAttemptPhase::RetryWaiting;
        exhausted.retries = 2;
        assert!(retry.validate_successor(&exhausted).is_err());
    }

    #[test]
    fn workflow_budget_successor_refuses_policy_time_and_delay_refunds() {
        let initial = WorkflowExecutionBudget::new(1_000, 1_000, 10_000, 3, 2.0).unwrap();
        let mut admitted = initial.clone();
        admitted.revision = 1;
        admitted.phase = WorkflowAttemptPhase::InFlight;
        initial.validate_successor(&admitted).unwrap();
        let mut next = admitted.clone();
        next.revision += 1;
        next.max_retries_per_step += 1;
        assert!(admitted.validate_successor(&next).is_err());
        next = admitted.clone();
        next.revision += 1;
        next.observe_time(1_200, 500).unwrap();
        admitted.validate_successor(&next).unwrap();
        let mut refunded = next.clone();
        refunded.revision += 1;
        refunded.last_observed_at_ms += 100;
        assert!(
            refunded.validate().is_ok(),
            "original deadline alone misses the refund"
        );
        assert!(next.validate_successor(&refunded).is_err());
        let mut early = admitted.clone();
        early.revision += 1;
        early.phase = WorkflowAttemptPhase::RetryWaiting;
        early.retries = 1;
        early.retry_base_delay_ms = 500;
        early.retry_effective_delay_ms = 500;
        early.retry_not_before_ms = Some(1_000);
        assert_eq!(
            admitted.validate_successor(&early),
            Err("workflow_budget_invalid_retry")
        );
        early.retry_effective_delay_ms = u64::MAX;
        early.retry_not_before_ms = Some(i64::MAX);
        assert_eq!(
            admitted.validate_successor(&early),
            Err("workflow_budget_retry_delay_overflow")
        );
    }

    /// br-ft-bbhwz: free_ratio handles edge cases — empty db,
    /// freelist > total pages, both zero. Pinned at the type
    /// extraction boundary so the impl semantics survive any
    /// future refactor.
    #[test]
    fn database_page_stats_free_ratio_clamps_and_handles_zero() {
        // Both zero → 0.0.
        assert!(
            DatabasePageStats {
                page_count: 0,
                free_pages: 0
            }
            .free_ratio()
            .abs()
                <= f64::EPSILON,
        );
        // Negative inputs (shouldn't happen in practice but
        // SQLite returns i64) → 0.0.
        assert!(
            DatabasePageStats {
                page_count: -1,
                free_pages: 50
            }
            .free_ratio()
            .abs()
                <= f64::EPSILON,
        );
        // free > total → bounded to total → 1.0.
        assert!(
            (DatabasePageStats {
                page_count: 100,
                free_pages: 200
            }
            .free_ratio()
                - 1.0)
                .abs()
                <= f64::EPSILON,
        );
        // Normal case → exact ratio.
        let r = DatabasePageStats {
            page_count: 1000,
            free_pages: 250,
        }
        .free_ratio();
        assert!((r - 0.25).abs() < 1e-9);
    }

    /// br-ft-bbhwz: FtsSyncConfig::default values are stable.
    /// Operators tuning batch sizes downstream rely on the
    /// 100-segment / 1-MB / commit_progress=true defaults.
    #[test]
    fn fts_sync_config_default_is_stable() {
        let cfg = FtsSyncConfig::default();
        assert_eq!(cfg.batch_size, 100);
        assert_eq!(cfg.max_batch_bytes, 1_048_576);
        assert!(cfg.commit_progress);
    }

    /// br-ft-bbhwz: Segment serde round-trip preserves every
    /// field byte-for-byte. The wire format downstream callers
    /// depend on cannot drift across the extraction boundary.
    #[test]
    fn segment_serde_roundtrip() {
        let s = Segment {
            id: 42,
            pane_id: 7,
            seq: 1234,
            content: "hello".to_string(),
            content_len: 5,
            content_hash: Some("abc123".to_string()),
            captured_at: 1_700_000_000_000,
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: Segment = serde_json::from_str(&json).unwrap();
        assert_eq!(s.id, back.id);
        assert_eq!(s.pane_id, back.pane_id);
        assert_eq!(s.seq, back.seq);
        assert_eq!(s.content, back.content);
        assert_eq!(s.content_len, back.content_len);
        assert_eq!(s.content_hash, back.content_hash);
        assert_eq!(s.captured_at, back.captured_at);
    }

    /// br-ft-bbhwz: Gap serde round-trip — same contract.
    #[test]
    fn gap_serde_roundtrip() {
        let g = Gap {
            id: 1,
            pane_id: 7,
            seq_before: 100,
            seq_after: 110,
            reason: "daemon restart".to_string(),
            detected_at: 1_700_000_000_000,
        };
        let json = serde_json::to_string(&g).unwrap();
        let back: Gap = serde_json::from_str(&json).unwrap();
        assert_eq!(g.id, back.id);
        assert_eq!(g.pane_id, back.pane_id);
        assert_eq!(g.seq_before, back.seq_before);
        assert_eq!(g.seq_after, back.seq_after);
        assert_eq!(g.reason, back.reason);
        assert_eq!(g.detected_at, back.detected_at);
    }
}
