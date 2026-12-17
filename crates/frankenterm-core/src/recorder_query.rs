//! Authorization-aware query executor for flight recorder data.
//!
//! Bead: wa-0dlq
//!
//! Implements the intended "inner loop" read path for recorder data: every
//! query goes through authorization check → execution → redaction → audit.
//!
//! # Wiring status (ft-ja9i1 / GH #171)
//!
//! Supported production recorder reads and exports route through the
//! authoritative [`AuthorizedRecorderService`] policy boundary in this module,
//! backed by the workspace's selected storage reader
//! (`recorder_storage::AppendLogEventReader` or
//! `recorder_storage::RusqliteEventReader`) and a durable policy/audit store
//! (`DurablePolicyStore`, persisting `grants.json` and hash-chained
//! `audit.jsonl` under `.ft/recorder-policy/`):
//!
//! - **CLI:** `ft record query`, `ft record export-events`,
//!   `ft record export-casr`, `ft record grant`, `ft record revoke`, and
//!   `ft record audit-verify`.
//! - **Robot mode:** `ft robot recorder query|export|grant|revoke|audit`.
//! - **MCP:** `wa.recorder_query` (read-only query surface; bulk recorder
//!   export is intentionally not exposed over MCP).
//!
//! Unsupported backends (such as `frankensqlite`) and unsupported export
//! formats/surfaces remain explicitly disabled and fail closed without leaking
//! unredacted content or writing partial output files. The in-memory
//! [`RecorderQueryExecutor`] remains available for unit/property tests and
//! embedded callers that supply their own reader and audit log.
//!
//! # Access Control Flow
//!
//! ```text
//! Actor + Query ──→ authorize ──→ execute ──→ redact ──→ audit ──→ Response
//!                      │                        │           │
//!                   Deny/Elevate            Strip T3     Hash chain
//! ```
//!
//! # Redaction
//!
//! Results are post-filtered based on the actor's effective access tier:
//! - A0: Only metadata (event IDs, timestamps, pane IDs) — no text
//! - A1: Redacted text only (events with `redaction != None`)
//! - A2: Full text for T1/T2 events; redacted view for T3
//! - A3: All text including unredacted T3
//! - A4: Same as A3 (admin has full access)

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

// =============================================================================
// br-ft-gbv7s: InMemoryEventStore Mutex poison-recovery observability counter
// =============================================================================
//
// Pre-fix the 9 production lock-sites on `InMemoryEventStore.events`
// already used `unwrap_or_else(PoisonError::into_inner)` —
// fail-soft recovery from poison was correct, but invisible.
// Operators had no signal when the in-memory event store degraded.
//
// Same defect class as ft-ky7nf (concurrent_map silent-recovery
// observability). Different file, same fix shape: counter +
// function-reference helper.
static RECORDER_QUERY_LOCK_POISONED_COUNT: AtomicU64 = AtomicU64::new(0);

/// Read the current count of recovered InMemoryEventStore
/// Mutex-poison events. Non-zero values mean a prior thread
/// panicked while holding the store's events lock; the store
/// continued (fail-soft) after recovering.
#[must_use]
pub fn recorder_query_lock_poisoned_count() -> u64 {
    RECORDER_QUERY_LOCK_POISONED_COUNT.load(Ordering::Relaxed)
}

/// Test-only reset of the counter so tests don't observe
/// cross-test pollution.
#[cfg(test)]
pub fn reset_recorder_query_lock_poisoned_count_for_test() {
    RECORDER_QUERY_LOCK_POISONED_COUNT.store(0, Ordering::Relaxed);
}

/// Recover a poisoned Mutex guard via
/// [`std::sync::PoisonError::into_inner`] and bump the
/// `RECORDER_QUERY_LOCK_POISONED_COUNT` observability counter on
/// recovery. [ft-gbv7s]
fn record_poison_and_recover<T>(poison: std::sync::PoisonError<T>) -> T {
    RECORDER_QUERY_LOCK_POISONED_COUNT.fetch_add(1, Ordering::Relaxed);
    poison.into_inner()
}

use crate::cx::Cx;
use crate::lock::write_file_atomic;
use crate::recorder_audit::{
    AccessTier, ActorIdentity, AuditEventBuilder, AuditEventType, AuditLog, AuditLogConfig,
    AuditScope, AuthzDecision, ChainVerification, GENESIS_HASH, RecorderAuditEntry,
};
use crate::recorder_retention::SensitivityTier;
use crate::recorder_storage::{
    AppendLogEventReader, AppendLogReadLimits, EventCursorError, RecorderBackendKind,
    RecorderBackendSelection, RecorderEventReader as StorageRecorderEventReader,
    RusqliteEventReader, select_recorder_backend,
};
use crate::recording::{
    RecorderEvent, RecorderEventPayload, RecorderEventSource, RecorderRedactionLevel,
};
use crate::redactor::Redactor;

// =============================================================================
// Query request
// =============================================================================

/// A structured query against the flight recorder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecorderQueryRequest {
    /// Time range filter: only events with `occurred_at_ms` in [start, end].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_range: Option<TimeRange>,
    /// Filter by pane IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pane_ids: Vec<u64>,
    /// Filter by event sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<RecorderEventSource>,
    /// Free-text search (substring match against event text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_pattern: Option<String>,
    /// Maximum number of results to return.
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Offset for pagination (skip first N matching events).
    #[serde(default)]
    pub offset: usize,
    /// Whether to include the full text content in results.
    /// When false, only metadata is returned (faster, lower privilege).
    #[serde(default = "default_true")]
    pub include_text: bool,
    /// Minimum sensitivity tier to include (default: include all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_sensitivity: Option<SensitivityTier>,
    /// Maximum sensitivity tier to include (default: include all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sensitivity: Option<SensitivityTier>,
}

fn default_limit() -> usize {
    100
}
fn default_true() -> bool {
    true
}

/// Char-boundary-safe truncation of an audited query string. Returns the
/// redacted-truncated form when the query exceeds 50 characters, else `None`
/// (the caller leaves a short query unchanged). Truncating by chars — not
/// bytes — avoids the `&q[..50]` panic when byte index 50 lands inside a
/// multi-byte UTF-8 sequence (ft-c8z2q).
fn redact_audit_query(q: &str) -> Option<String> {
    if q.chars().count() > 50 {
        let truncated: String = q.chars().take(50).collect();
        Some(format!("{truncated}...[redacted]"))
    } else {
        None
    }
}

impl Default for RecorderQueryRequest {
    fn default() -> Self {
        Self {
            time_range: None,
            pane_ids: Vec::new(),
            sources: Vec::new(),
            text_pattern: None,
            limit: default_limit(),
            offset: 0,
            include_text: true,
            min_sensitivity: None,
            max_sensitivity: None,
        }
    }
}

impl RecorderQueryRequest {
    /// Create a query for events in a time range.
    #[must_use]
    pub fn in_range(start_ms: u64, end_ms: u64) -> Self {
        Self {
            time_range: Some(TimeRange { start_ms, end_ms }),
            ..Default::default()
        }
    }

    /// Create a query for events on specific panes.
    #[must_use]
    pub fn for_panes(pane_ids: Vec<u64>) -> Self {
        Self {
            pane_ids,
            ..Default::default()
        }
    }

    /// Create a text search query.
    #[must_use]
    pub fn text_search(pattern: impl Into<String>) -> Self {
        Self {
            text_pattern: Some(pattern.into()),
            ..Default::default()
        }
    }

    /// Add a time range filter.
    #[must_use]
    pub fn with_time_range(mut self, start_ms: u64, end_ms: u64) -> Self {
        self.time_range = Some(TimeRange { start_ms, end_ms });
        self
    }

    /// Add pane ID filters.
    #[must_use]
    pub fn with_panes(mut self, pane_ids: Vec<u64>) -> Self {
        self.pane_ids = pane_ids;
        self
    }

    /// Set result limit.
    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Set offset for pagination.
    #[must_use]
    pub fn with_offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    /// Set whether to include text content.
    #[must_use]
    pub fn with_text(mut self, include: bool) -> Self {
        self.include_text = include;
        self
    }

    /// Determine the minimum access tier required for this query.
    #[must_use]
    pub fn required_tier(&self) -> AccessTier {
        if !self.include_text {
            // Metadata-only queries need A0.
            AccessTier::A0PublicMetadata
        } else if self.pane_ids.len() > 1 || self.text_pattern.is_some() {
            // Cross-pane correlation or text search needs A2.
            AccessTier::A2FullQuery
        } else {
            // Sensitivity filters do not request raw access by themselves; raw vs.
            // redacted content is decided later from the actor's effective tier.
            // Single-pane redacted queries therefore remain A1.
            AccessTier::A1RedactedQuery
        }
    }
}

/// Time range for query filtering.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TimeRange {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl TimeRange {
    /// Check if a timestamp falls within this range (inclusive).
    #[must_use]
    pub fn contains(&self, timestamp_ms: u64) -> bool {
        timestamp_ms >= self.start_ms && timestamp_ms <= self.end_ms
    }
}

// =============================================================================
// Query response
// =============================================================================

/// A single event in the query response (potentially redacted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResultEvent {
    /// Original event ID.
    pub event_id: String,
    /// Pane ID.
    pub pane_id: u64,
    /// Event source subsystem.
    pub source: RecorderEventSource,
    /// When the event occurred (ms since epoch).
    pub occurred_at_ms: u64,
    /// Sequence number for ordering.
    pub sequence: u64,
    /// Session ID (if available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Text content (may be redacted, masked, or omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Whether the text was redacted in this response.
    pub redacted: bool,
    /// Sensitivity tier of the underlying data.
    pub sensitivity: SensitivityTier,
    /// Kind of event payload.
    pub event_kind: QueryEventKind,
}

/// Classification of the event payload for the query result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryEventKind {
    IngressText,
    EgressOutput,
    ControlMarker,
    LifecycleMarker,
}

/// Response from a recorder query execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecorderQueryResponse {
    /// Matching events (post-redaction).
    pub events: Vec<QueryResultEvent>,
    /// Total number of matching events (before limit/offset).
    pub total_count: usize,
    /// Whether more results exist beyond the returned page.
    pub has_more: bool,
    /// The effective access tier used for this query.
    pub effective_tier: AccessTier,
    /// Whether any results were redacted.
    pub redaction_applied: bool,
    /// Execution statistics.
    pub stats: QueryStats,
}

/// Execution statistics for a query.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryStats {
    /// Number of events scanned (before filtering).
    pub events_scanned: usize,
    /// Number of events matching filters (before redaction).
    pub events_matched: usize,
    /// Number of events redacted (text removed or masked).
    pub events_redacted: usize,
    /// Number of events excluded due to access tier.
    pub events_excluded: usize,
    /// Wall-clock query duration.
    #[serde(skip)]
    pub duration: Duration,
}

// =============================================================================
// Query plan (explain)
// =============================================================================

/// Pre-execution query plan showing what a query will access.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryPlan {
    /// Access tier required for this query.
    pub required_tier: AccessTier,
    /// Actor's current tier.
    pub actor_tier: AccessTier,
    /// Whether the query can proceed.
    pub can_execute: bool,
    /// Whether elevation is needed and possible.
    pub elevation_needed: bool,
    /// Estimated number of events that will be scanned.
    pub estimated_scan_count: usize,
    /// Sensitivity tiers that will be accessed.
    pub sensitivity_tiers_accessed: Vec<SensitivityTier>,
    /// Human-readable explanation.
    pub explanation: String,
}

// =============================================================================
// Elevation grants
// =============================================================================

/// A temporary access tier elevation for an actor.
#[derive(Debug, Clone)]
pub struct ElevationGrant {
    /// Actor who was granted elevation.
    pub actor: ActorIdentity,
    /// Elevated tier.
    pub tier: AccessTier,
    /// Justification for elevation.
    pub justification: String,
    /// When the grant was issued (ms since epoch).
    pub granted_at_ms: u64,
    /// Grant TTL in milliseconds.
    pub ttl_ms: u64,
}

impl ElevationGrant {
    /// Check if this grant is still valid at the given timestamp.
    #[must_use]
    pub fn is_valid_at(&self, now_ms: u64) -> bool {
        now_ms < self.granted_at_ms.saturating_add(self.ttl_ms)
    }
}

// =============================================================================
// Query errors
// =============================================================================

/// Errors that can occur during query execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryError {
    /// Access denied: actor does not have sufficient tier.
    AccessDenied {
        actor_tier: AccessTier,
        required_tier: AccessTier,
    },
    /// Elevation is available but requires justification.
    ElevationRequired {
        required_tier: AccessTier,
        current_tier: AccessTier,
    },
    /// Access denied: requested panes exceed the principal's allowed pane scope.
    ScopeDenied {
        requested_panes: Vec<u64>,
        allowed_panes: Vec<u64>,
    },
    /// Recorder storage is disabled or configured to an unsupported backend.
    StorageDisabled(String),
    /// Authorization, elevation-grant, redaction, or audit policy dependency is unavailable.
    PolicyUnavailable(String),
    /// The selected live storage reader failed while reading events.
    ReaderFailed(String),
    /// Requested export surface or format is explicitly disabled.
    ExportSurfaceDisabled { surface: String, reason: String },
    /// Invalid query parameters.
    InvalidRequest(String),
    /// Internal error during query execution.
    Internal(String),
}

impl QueryError {
    /// Stable, machine-readable error code distinguishing every failure class.
    #[must_use]
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::AccessDenied { .. } => "recorder.access_denied",
            Self::ElevationRequired { .. } => "recorder.elevation_required",
            Self::ScopeDenied { .. } => "recorder.scope_denied",
            Self::StorageDisabled(_) => "recorder.storage_disabled",
            Self::PolicyUnavailable(_) => "recorder.policy_unavailable",
            Self::ReaderFailed(_) => "recorder.reader_failed",
            Self::ExportSurfaceDisabled { .. } => "recorder.export_surface_disabled",
            Self::InvalidRequest(_) => "recorder.invalid_request",
            Self::Internal(_) => "recorder.internal",
        }
    }

    /// Content-free diagnostic safe for CLI, Robot, and MCP surfaces (never
    /// includes recorded pane payload text).
    #[must_use]
    pub fn content_free_message(&self) -> String {
        match self {
            Self::AccessDenied {
                actor_tier,
                required_tier,
            } => format!(
                "access denied: actor tier {actor_tier} insufficient for required tier {required_tier}"
            ),
            Self::ElevationRequired {
                required_tier,
                current_tier,
            } => format!(
                "elevation required: current tier {current_tier} < required tier {required_tier}"
            ),
            Self::ScopeDenied {
                requested_panes,
                allowed_panes,
            } => format!(
                "pane scope denied: requested {requested_panes:?} outside allowed {allowed_panes:?}"
            ),
            Self::StorageDisabled(reason) => format!("recorder storage disabled: {reason}"),
            Self::PolicyUnavailable(reason) => format!("recorder policy unavailable: {reason}"),
            Self::ReaderFailed(reason) => format!("recorder reader failed: {reason}"),
            Self::ExportSurfaceDisabled { surface, reason } => {
                format!("recorder export surface '{surface}' is disabled: {reason}")
            }
            Self::InvalidRequest(reason) => format!("invalid recorder request: {reason}"),
            Self::Internal(reason) => format!("internal recorder query error: {reason}"),
        }
    }
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccessDenied {
                actor_tier,
                required_tier,
            } => write!(
                f,
                "access denied: actor tier {} insufficient for required tier {}",
                actor_tier, required_tier
            ),
            Self::ElevationRequired {
                required_tier,
                current_tier,
            } => write!(
                f,
                "elevation required: current tier {} < required tier {} (provide justification)",
                current_tier, required_tier
            ),
            Self::ScopeDenied {
                requested_panes,
                allowed_panes,
            } => write!(
                f,
                "pane scope denied: requested {:?} outside allowed {:?}",
                requested_panes, allowed_panes
            ),
            Self::StorageDisabled(msg) => write!(f, "recorder storage disabled: {}", msg),
            Self::PolicyUnavailable(msg) => write!(f, "recorder policy unavailable: {}", msg),
            Self::ReaderFailed(msg) => write!(f, "recorder reader failed: {}", msg),
            Self::ExportSurfaceDisabled { surface, reason } => {
                write!(f, "export surface '{}' disabled: {}", surface, reason)
            }
            Self::InvalidRequest(msg) => write!(f, "invalid query: {}", msg),
            Self::Internal(msg) => write!(f, "internal query error: {}", msg),
        }
    }
}

impl std::error::Error for QueryError {}

// =============================================================================
// In-memory event store (for the executor)
// =============================================================================

/// Trait for reading recorder events. Decouples the query executor from
/// the specific storage backend.
pub trait RecorderEventReader: Send + Sync {
    /// Read events matching the given filter criteria.
    /// Returns events sorted by (occurred_at_ms, sequence).
    fn read_events(&self, filter: &EventFilter) -> Vec<RecorderEvent>;

    /// Count events matching the filter without loading them.
    fn count_events(&self, filter: &EventFilter) -> usize;

    /// Fallible event read that distinguishes storage/reader failures from an
    /// authorized empty result.
    fn try_read_events(&self, filter: &EventFilter) -> Result<Vec<RecorderEvent>, QueryError> {
        Ok(self.read_events(filter))
    }

    /// Fallible count query that distinguishes storage/reader failures from zero matches.
    fn try_count_events(&self, filter: &EventFilter) -> Result<usize, QueryError> {
        Ok(self.count_events(filter))
    }
}

/// Filter criteria for reading events from storage.
#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    pub time_range: Option<TimeRange>,
    pub pane_ids: Vec<u64>,
    pub sources: Vec<RecorderEventSource>,
    pub text_pattern: Option<String>,
}

/// Simple in-memory event store implementing `RecorderEventReader`.
/// Useful for testing and small workloads.
pub struct InMemoryEventStore {
    events: Mutex<Vec<RecorderEvent>>,
}

impl InMemoryEventStore {
    /// Create a new empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    /// Add events to the store.
    pub fn insert(&self, events: impl IntoIterator<Item = RecorderEvent>) {
        let mut store = self.events.lock().unwrap_or_else(record_poison_and_recover);
        store.extend(events);
        store.sort_by_key(|e| (e.occurred_at_ms, e.sequence));
    }

    /// Number of events in the store.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events
            .lock()
            .unwrap_or_else(record_poison_and_recover)
            .len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events
            .lock()
            .unwrap_or_else(record_poison_and_recover)
            .is_empty()
    }
}

impl Default for InMemoryEventStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RecorderEventReader for InMemoryEventStore {
    fn read_events(&self, filter: &EventFilter) -> Vec<RecorderEvent> {
        let store = self.events.lock().unwrap_or_else(record_poison_and_recover);
        store
            .iter()
            .filter(|e| {
                if let Some(ref tr) = filter.time_range {
                    if !tr.contains(e.occurred_at_ms) {
                        return false;
                    }
                }
                if !filter.pane_ids.is_empty() && !filter.pane_ids.contains(&e.pane_id) {
                    return false;
                }
                if !filter.sources.is_empty() && !filter.sources.contains(&e.source) {
                    return false;
                }
                if let Some(ref pattern) = filter.text_pattern {
                    if let Some(text) = extract_text(&e.payload) {
                        if !text.contains(pattern.as_str()) {
                            return false;
                        }
                    } else {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect()
    }

    fn count_events(&self, filter: &EventFilter) -> usize {
        self.read_events(filter).len()
    }
}

// =============================================================================
// Query executor
// =============================================================================

/// Authorization-aware query executor for recorder data.
///
/// Wraps a `RecorderEventReader` with access control, redaction, and audit
/// logging. All query interfaces should route through this executor.
pub struct RecorderQueryExecutor<R: RecorderEventReader> {
    reader: R,
    audit_log: AuditLog,
    elevation_grants: Mutex<Vec<ElevationGrant>>,
}

impl<R: RecorderEventReader> RecorderQueryExecutor<R> {
    /// Create a new executor with the given event reader and audit log.
    pub fn new(reader: R, audit_log: AuditLog) -> Self {
        Self {
            reader,
            audit_log,
            elevation_grants: Mutex::new(Vec::new()),
        }
    }

    /// Execute a query as the given actor.
    ///
    /// Performs: authorize → execute → redact → audit → return.
    ///
    /// Production CLI, Robot, and MCP surfaces route through
    /// [`AuthorizedRecorderService`], which pairs this tier/redaction model with
    /// durable elevation grants, pane scoping, live selected storage readers,
    /// and a durable hash-chained audit log.
    pub fn execute(
        &self,
        actor: &ActorIdentity,
        request: &RecorderQueryRequest,
        now_ms: u64,
    ) -> Result<RecorderQueryResponse, QueryError> {
        let start = std::time::Instant::now();

        // 1. Determine effective tier (base + elevation).
        let effective_tier = self.effective_tier(actor, now_ms);
        let required_tier = request.required_tier();

        // 2. Authorization check.
        // We use the effective tier (base + elevation grants), so we check directly
        // rather than using check_authorization() which only knows base tiers.
        let decision = if effective_tier.satisfies(required_tier) {
            AuthzDecision::Allow
        } else {
            // Check if the actor could elevate via check_authorization's rules.
            crate::recorder_audit::check_authorization(actor.kind, required_tier)
        };

        match decision {
            AuthzDecision::Allow => {}
            AuthzDecision::Deny => {
                // Audit the denied attempt.
                self.audit_query(
                    actor,
                    request,
                    AuthzDecision::Deny,
                    effective_tier,
                    now_ms,
                    None,
                );
                return Err(QueryError::AccessDenied {
                    actor_tier: effective_tier,
                    required_tier,
                });
            }
            AuthzDecision::Elevate => {
                // Audit the elevation-required attempt.
                self.audit_query(
                    actor,
                    request,
                    AuthzDecision::Elevate,
                    effective_tier,
                    now_ms,
                    None,
                );
                return Err(QueryError::ElevationRequired {
                    required_tier,
                    current_tier: effective_tier,
                });
            }
        }

        // 3. Build filter and execute (fallible so reader failures are distinct from empty).
        let filter = EventFilter {
            time_range: request.time_range,
            pane_ids: request.pane_ids.clone(),
            sources: request.sources.clone(),
            text_pattern: request.text_pattern.clone(),
        };

        let raw_events = self.reader.try_read_events(&filter)?;
        let total_scanned = raw_events.len();

        // 4. Apply sensitivity filter.
        let filtered: Vec<_> = raw_events
            .into_iter()
            .filter(|event| {
                sensitivity_tier_matches_range(
                    classify_event_sensitivity(event),
                    request.min_sensitivity,
                    request.max_sensitivity,
                )
            })
            .collect();

        let total_matched = filtered.len();

        // 5. Apply pagination.
        let page: Vec<_> = filtered
            .into_iter()
            .skip(request.offset)
            .take(request.limit)
            .collect();
        let has_more = request.offset.saturating_add(page.len()) < total_matched;

        // 6. Redact and convert to response events.
        let mut events_redacted = 0;
        let mut events_excluded = 0;
        let mut result_events = Vec::with_capacity(page.len());

        for event in &page {
            let sensitivity = classify_event_sensitivity(event);
            let (text, was_redacted) =
                redact_for_tier(event, effective_tier, request.include_text, sensitivity);

            if was_redacted {
                events_redacted += 1;
            }

            // A0 tier can only see metadata — text is always stripped.
            if effective_tier == AccessTier::A0PublicMetadata && text.is_some() {
                events_excluded += 1;
                continue;
            }

            result_events.push(QueryResultEvent {
                event_id: event.event_id.clone(),
                pane_id: event.pane_id,
                source: event.source,
                occurred_at_ms: event.occurred_at_ms,
                sequence: event.sequence,
                session_id: event.session_id.clone(),
                text,
                redacted: was_redacted,
                sensitivity,
                event_kind: classify_event_kind(&event.payload),
            });
        }

        let duration = start.elapsed();
        let redaction_applied = events_redacted > 0;

        let stats = QueryStats {
            events_scanned: total_scanned,
            events_matched: total_matched,
            events_redacted,
            events_excluded,
            duration,
        };

        let response = RecorderQueryResponse {
            events: result_events,
            total_count: total_matched,
            has_more,
            effective_tier,
            redaction_applied,
            stats,
        };

        // 7. Audit the successful query.
        self.audit_query(
            actor,
            request,
            AuthzDecision::Allow,
            effective_tier,
            now_ms,
            Some(total_matched as u64),
        );

        Ok(response)
    }

    /// Generate a query plan without executing.
    pub fn explain(
        &self,
        actor: &ActorIdentity,
        request: &RecorderQueryRequest,
        now_ms: u64,
    ) -> QueryPlan {
        let effective_tier = self.effective_tier(actor, now_ms);
        let required_tier = request.required_tier();
        let decision = if effective_tier.satisfies(required_tier) {
            AuthzDecision::Allow
        } else {
            crate::recorder_audit::check_authorization(actor.kind, required_tier)
        };

        let can_execute = decision == AuthzDecision::Allow;
        let elevation_needed = decision == AuthzDecision::Elevate;

        let filter = EventFilter {
            time_range: request.time_range,
            pane_ids: request.pane_ids.clone(),
            sources: request.sources.clone(),
            text_pattern: request.text_pattern.clone(),
        };
        let estimated_scan_count = self.reader.count_events(&filter);

        let tiers_accessed = [
            SensitivityTier::T1Standard,
            SensitivityTier::T2Sensitive,
            SensitivityTier::T3Restricted,
        ]
        .into_iter()
        .filter(|tier| {
            sensitivity_tier_matches_range(*tier, request.min_sensitivity, request.max_sensitivity)
        })
        .collect();

        let explanation = if can_execute {
            format!(
                "Query authorized at tier {}. Estimated {} events to scan.",
                effective_tier, estimated_scan_count
            )
        } else if elevation_needed {
            format!(
                "Elevation needed: {} → {}. Provide justification to proceed.",
                effective_tier, required_tier
            )
        } else {
            format!(
                "Access denied: tier {} < required {}. Actor kind {:?} cannot be elevated to this tier.",
                effective_tier, required_tier, actor.kind
            )
        };

        QueryPlan {
            required_tier,
            actor_tier: effective_tier,
            can_execute,
            elevation_needed,
            estimated_scan_count,
            sensitivity_tiers_accessed: tiers_accessed,
            explanation,
        }
    }

    /// Grant a temporary access tier elevation to an actor.
    pub fn grant_elevation(
        &self,
        actor: ActorIdentity,
        tier: AccessTier,
        justification: String,
        now_ms: u64,
        ttl_ms: u64,
    ) {
        // Audit the elevation grant.
        self.audit_log.append(
            AuditEventBuilder::new(AuditEventType::AccessApprovalGranted, actor.clone(), now_ms)
                .with_decision(AuthzDecision::Allow)
                .with_justification(justification.clone()),
        );

        let mut grants = self
            .elevation_grants
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        // Remove any existing grant for this actor.
        grants.retain(|g| g.actor != actor);
        grants.push(ElevationGrant {
            actor,
            tier,
            justification,
            granted_at_ms: now_ms,
            ttl_ms,
        });
    }

    /// Revoke elevation for an actor.
    pub fn revoke_elevation(&self, actor: &ActorIdentity, now_ms: u64) {
        let mut grants = self
            .elevation_grants
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        let had_grant = grants.iter().any(|g| &g.actor == actor);
        grants.retain(|g| &g.actor != actor);

        if had_grant {
            self.audit_log.append(
                AuditEventBuilder::new(
                    AuditEventType::AccessApprovalExpired,
                    actor.clone(),
                    now_ms,
                )
                .with_decision(AuthzDecision::Allow),
            );
        }
    }

    /// Clean up expired elevation grants.
    ///
    /// In production, [`AuthorizedRecorderService`] sweeps expired grants from
    /// [`DurablePolicyStore`] on every request, page, export, and explicit
    /// `expire_grants` invocation so expired grants can never survive across
    /// requests or restarts.
    pub fn expire_grants(&self, now_ms: u64) -> usize {
        let mut grants = self
            .elevation_grants
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        let before = grants.len();
        let expired: Vec<_> = grants
            .iter()
            .filter(|g| !g.is_valid_at(now_ms))
            .map(|g| g.actor.clone())
            .collect();

        for actor in &expired {
            self.audit_log.append(
                AuditEventBuilder::new(
                    AuditEventType::AccessApprovalExpired,
                    actor.clone(),
                    now_ms,
                )
                .with_decision(AuthzDecision::Allow),
            );
        }

        grants.retain(|g| g.is_valid_at(now_ms));
        before - grants.len()
    }

    /// Get the number of active elevation grants.
    #[must_use]
    pub fn active_grants(&self) -> usize {
        self.elevation_grants
            .lock()
            .unwrap_or_else(record_poison_and_recover)
            .len()
    }

    /// Access the audit log.
    #[must_use]
    pub fn audit_log(&self) -> &AuditLog {
        &self.audit_log
    }

    /// Compute the effective tier for an actor, considering elevation grants.
    fn effective_tier(&self, actor: &ActorIdentity, now_ms: u64) -> AccessTier {
        let base = AccessTier::default_for_actor(actor.kind);

        let grants = self
            .elevation_grants
            .lock()
            .unwrap_or_else(record_poison_and_recover);
        if let Some(grant) = grants
            .iter()
            .find(|g| g.actor == *actor && g.is_valid_at(now_ms))
        {
            if grant.tier > base {
                return grant.tier;
            }
        }

        base
    }

    /// Audit a query (both successful and denied).
    fn audit_query(
        &self,
        actor: &ActorIdentity,
        request: &RecorderQueryRequest,
        decision: AuthzDecision,
        effective_tier: AccessTier,
        now_ms: u64,
        result_count: Option<u64>,
    ) {
        let event_type = if effective_tier >= AccessTier::A3PrivilegedRaw {
            AuditEventType::RecorderQueryPrivileged
        } else {
            AuditEventType::RecorderQuery
        };

        let mut scope = AuditScope {
            pane_ids: request.pane_ids.clone(),
            time_range: request.time_range.map(|tr| (tr.start_ms, tr.end_ms)),
            query: request.text_pattern.clone(),
            segment_ids: Vec::new(),
            result_count,
        };

        // Redact the query text in audit if it might contain sensitive content.
        if effective_tier < AccessTier::A3PrivilegedRaw {
            if let Some(ref q) = scope.query {
                if let Some(redacted) = redact_audit_query(q) {
                    scope.query = Some(redacted);
                }
            }
        }

        self.audit_log.append(
            AuditEventBuilder::new(event_type, actor.clone(), now_ms)
                .with_decision(decision)
                .with_scope(scope),
        );
    }
}

// =============================================================================
// Helpers
// =============================================================================

/// Extract text content from a recorder event payload.
fn extract_text(payload: &RecorderEventPayload) -> Option<&str> {
    match payload {
        RecorderEventPayload::IngressText { text, .. } => Some(text.as_str()),
        RecorderEventPayload::EgressOutput { text, .. } => Some(text.as_str()),
        RecorderEventPayload::ControlMarker { .. }
        | RecorderEventPayload::LifecycleMarker { .. } => None,
    }
}

/// Classify the sensitivity tier of a recorder event.
fn classify_event_sensitivity(event: &RecorderEvent) -> SensitivityTier {
    match &event.payload {
        RecorderEventPayload::IngressText { redaction, .. }
        | RecorderEventPayload::EgressOutput { redaction, .. } => match redaction {
            RecorderRedactionLevel::None => SensitivityTier::T1Standard,
            RecorderRedactionLevel::Partial => SensitivityTier::T2Sensitive,
            RecorderRedactionLevel::Full => SensitivityTier::T3Restricted,
        },
        RecorderEventPayload::ControlMarker { .. }
        | RecorderEventPayload::LifecycleMarker { .. } => SensitivityTier::T1Standard,
    }
}

/// Classify the event kind from its payload.
fn classify_event_kind(payload: &RecorderEventPayload) -> QueryEventKind {
    match payload {
        RecorderEventPayload::IngressText { .. } => QueryEventKind::IngressText,
        RecorderEventPayload::EgressOutput { .. } => QueryEventKind::EgressOutput,
        RecorderEventPayload::ControlMarker { .. } => QueryEventKind::ControlMarker,
        RecorderEventPayload::LifecycleMarker { .. } => QueryEventKind::LifecycleMarker,
    }
}

fn sensitivity_tier_matches_range(
    tier: SensitivityTier,
    min_sensitivity: Option<SensitivityTier>,
    max_sensitivity: Option<SensitivityTier>,
) -> bool {
    if let Some(min) = min_sensitivity {
        if tier < min {
            return false;
        }
    }
    if let Some(max) = max_sensitivity {
        if tier > max {
            return false;
        }
    }
    true
}

/// Redact event text based on the actor's effective access tier and the event's
/// sensitivity tier. Returns (text, was_redacted).
fn redact_for_tier(
    event: &RecorderEvent,
    actor_tier: AccessTier,
    include_text: bool,
    sensitivity: SensitivityTier,
) -> (Option<String>, bool) {
    if !include_text {
        // Metadata-only mode: no text regardless of tier.
        return (None, false);
    }

    let text = extract_text(&event.payload);
    let Some(original) = text else {
        // Non-text events: no redaction needed.
        return (None, false);
    };

    match actor_tier {
        AccessTier::A0PublicMetadata => {
            // A0: Never return text.
            (None, true)
        }
        AccessTier::A1RedactedQuery => {
            // A1: Only redacted text. T1 (unredacted non-sensitive) is OK.
            // T2/T3 text is masked.
            match sensitivity {
                SensitivityTier::T1Standard => (Some(original.to_string()), false),
                SensitivityTier::T2Sensitive | SensitivityTier::T3Restricted => {
                    (Some(mask_text(original)), true)
                }
            }
        }
        AccessTier::A2FullQuery => {
            // A2: T1/T2 visible; T3 masked.
            match sensitivity {
                SensitivityTier::T1Standard | SensitivityTier::T2Sensitive => {
                    (Some(original.to_string()), false)
                }
                SensitivityTier::T3Restricted => (Some(mask_text(original)), true),
            }
        }
        AccessTier::A3PrivilegedRaw | AccessTier::A4Admin => {
            // A3/A4: Full access to all text.
            (Some(original.to_string()), false)
        }
    }
}

/// Mask sensitive text content.
fn mask_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let char_count = chars.len();
    if char_count <= 8 {
        "*".repeat(char_count)
    } else {
        // Show first 2 and last 2 characters, mask the rest.
        let first: String = chars[..2].iter().collect();
        let last: String = chars[char_count - 2..].iter().collect();
        format!("{}{}{}", first, "*".repeat(char_count - 4), last)
    }
}

/// Aggregate query statistics across multiple queries.
#[derive(Debug, Clone, Default)]
pub struct QueryStatsAggregator {
    /// Per-actor query counts.
    pub by_actor: HashMap<String, u64>,
    /// Per-event-kind result counts.
    pub by_kind: HashMap<QueryEventKind, u64>,
    /// Total queries executed.
    pub total_queries: u64,
    /// Total events returned.
    pub total_results: u64,
    /// Total events redacted.
    pub total_redacted: u64,
    /// Total queries denied.
    pub total_denied: u64,
}

impl QueryStatsAggregator {
    /// Create a new aggregator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a successful query.
    pub fn record_success(&mut self, actor: &ActorIdentity, response: &RecorderQueryResponse) {
        let counter = self.by_actor.entry(actor.identity.clone()).or_insert(0);
        *counter += 1;

        for event in &response.events {
            let kind_count = self.by_kind.entry(event.event_kind).or_insert(0);
            *kind_count += 1;
        }

        self.total_queries += 1;
        self.total_results += response.events.len() as u64;
        self.total_redacted += response.stats.events_redacted as u64;
    }

    /// Record a denied query.
    pub fn record_denied(&mut self, actor: &ActorIdentity) {
        let counter = self.by_actor.entry(actor.identity.clone()).or_insert(0);
        *counter += 1;
        self.total_queries += 1;
        self.total_denied += 1;
    }
}

// =============================================================================
// Authoritative live storage reader bridge & durable policy boundary (#171)
// =============================================================================

/// Schema version for durable elevation grant persistence.
pub const RECORDER_GRANTS_SCHEMA_VERSION: &str = "ft.recorder.grants.v1";

/// Default upper bound on events scanned per live recorder query.
pub const DEFAULT_LIVE_MAX_SCAN_EVENTS: usize = 100_000;

/// Maximum number of `released_event_ids` embedded inline in one audit entry;
/// `release_digest_sha256` always binds the complete set of released records.
const MAX_INLINE_AUDIT_RELEASE_IDS: usize = 512;

/// Maximum size for `grants.json` before failing closed as policy-unavailable.
const MAX_POLICY_GRANTS_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum size for `audit.jsonl` read during chain verification/resume.
const MAX_POLICY_AUDIT_BYTES: u64 = 64 * 1024 * 1024;

/// Sanitize a storage cursor error into a content-free reason so recorded pane
/// payloads never leak into CLI, Robot, or MCP error diagnostics.
fn sanitize_cursor_error(err: &EventCursorError) -> String {
    match err {
        EventCursorError::Io(_) => "storage_io_error".to_string(),
        EventCursorError::Corrupt { offset, .. } => format!(
            "corrupt_record_at_segment_{}_byte_{}_ordinal_{}",
            offset.segment_id, offset.byte_offset, offset.ordinal
        ),
        EventCursorError::Unavailable(code) => {
            if code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                && !code.is_empty()
                && code.len() <= 96
            {
                code.clone()
            } else {
                "storage_source_unavailable".to_string()
            }
        }
    }
}

/// Bridges a real production [`crate::recorder_storage::RecorderEventReader`]
/// (`AppendLogEventReader` or `RusqliteEventReader`) into the query executor's
/// [`RecorderEventReader`] trait with fallible, content-free error propagation.
pub struct StorageBackedEventReader {
    inner: Box<dyn StorageRecorderEventReader>,
    max_scan_events: usize,
    batch_size: usize,
}

impl StorageBackedEventReader {
    /// Wrap a concrete production storage reader with bounded scan limits.
    #[must_use]
    pub fn new(inner: Box<dyn StorageRecorderEventReader>) -> Self {
        Self {
            inner,
            max_scan_events: DEFAULT_LIVE_MAX_SCAN_EVENTS,
            batch_size: 256,
        }
    }

    /// Override the maximum number of records scanned before failing closed.
    #[must_use]
    pub fn with_max_scan_events(mut self, max_scan_events: usize) -> Self {
        self.max_scan_events = max_scan_events.max(1);
        self
    }

    fn scan_filtered(&self, filter: &EventFilter) -> Result<Vec<RecorderEvent>, QueryError> {
        let head = self
            .inner
            .head_offset()
            .map_err(|err| QueryError::ReaderFailed(sanitize_cursor_error(&err)))?;
        if head.ordinal == 0 {
            return Ok(Vec::new());
        }

        let mut cursor = self
            .inner
            .open_cursor_from_start()
            .map_err(|err| QueryError::ReaderFailed(sanitize_cursor_error(&err)))?;
        let mut scanned: usize = 0;
        let mut matched = Vec::new();

        loop {
            let batch = cursor
                .next_batch(self.batch_size)
                .map_err(|err| QueryError::ReaderFailed(sanitize_cursor_error(&err)))?;
            if batch.is_empty() {
                break;
            }
            for rec in batch {
                scanned = scanned.saturating_add(1);
                if scanned > self.max_scan_events {
                    return Err(QueryError::ReaderFailed("scan_limit_exceeded".to_string()));
                }
                let e = rec.event;
                if let Some(ref tr) = filter.time_range {
                    if !tr.contains(e.occurred_at_ms) {
                        continue;
                    }
                }
                if !filter.pane_ids.is_empty() && !filter.pane_ids.contains(&e.pane_id) {
                    continue;
                }
                if !filter.sources.is_empty() && !filter.sources.contains(&e.source) {
                    continue;
                }
                if let Some(ref pattern) = filter.text_pattern {
                    if let Some(text) = extract_text(&e.payload) {
                        if !text.contains(pattern.as_str()) {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                matched.push(e);
            }
        }

        matched.sort_by(|a, b| {
            (a.occurred_at_ms, a.sequence, a.event_id.as_str()).cmp(&(
                b.occurred_at_ms,
                b.sequence,
                b.event_id.as_str(),
            ))
        });
        Ok(matched)
    }
}

impl RecorderEventReader for StorageBackedEventReader {
    fn read_events(&self, filter: &EventFilter) -> Vec<RecorderEvent> {
        self.scan_filtered(filter).unwrap_or_default()
    }

    fn count_events(&self, filter: &EventFilter) -> usize {
        self.scan_filtered(filter).map_or(0, |events| events.len())
    }

    fn try_read_events(&self, filter: &EventFilter) -> Result<Vec<RecorderEvent>, QueryError> {
        self.scan_filtered(filter)
    }

    fn try_count_events(&self, filter: &EventFilter) -> Result<usize, QueryError> {
        Ok(self.scan_filtered(filter)?.len())
    }
}

/// Open the workspace's selected production recorder reader without mutating or
/// repairing writer-owned files.
///
/// Distinctly reports `StorageDisabled` when recorder storage is disabled or an
/// unsupported backend (such as `frankensqlite`) is configured, and
/// `ReaderFailed` (with content-free diagnostics) when the selected store is
/// missing, unreadable, or corrupt.
pub fn open_selected_recorder_reader(
    backend: RecorderBackendKind,
    recorder_dir: &Path,
    limits: AppendLogReadLimits,
    storage_enabled: bool,
    max_scan_events: usize,
) -> Result<StorageBackedEventReader, QueryError> {
    if !storage_enabled {
        return Err(QueryError::StorageDisabled(
            "recorder storage is disabled by configuration".to_string(),
        ));
    }
    let selected = select_recorder_backend(backend)
        .map_err(|_| QueryError::StorageDisabled(format!("unsupported_backend:{backend}")))?;
    let cx = Cx::for_request();
    let reader: Box<dyn StorageRecorderEventReader> = match selected {
        RecorderBackendSelection::AppendLog => {
            let log_path = recorder_dir.join("events.log");
            let r = AppendLogEventReader::open_with_cx(&cx, &log_path, limits)
                .map_err(|err| QueryError::ReaderFailed(sanitize_cursor_error(&err)))?;
            Box::new(r)
        }
        RecorderBackendSelection::Rusqlite => {
            let db_path = recorder_dir.join("events.sqlite3");
            let r = RusqliteEventReader::open_bounded_with_cx(
                &cx,
                db_path,
                limits.max_record_payload_bytes,
            )
            .map_err(|err| QueryError::ReaderFailed(sanitize_cursor_error(&err)))?;
            Box::new(r)
        }
        #[cfg(feature = "frankensqlite-recorder")]
        RecorderBackendSelection::FrankenSqlite => {
            let db_path = recorder_dir.join("events.fsqlite3");
            let r = crate::recorder_storage::FrankenSqliteEventReader::open_bounded_with_cx(
                &cx,
                db_path,
                limits.max_record_payload_bytes,
            )
            .map_err(|err| QueryError::ReaderFailed(sanitize_cursor_error(&err)))?;
            Box::new(r)
        }
    };
    Ok(StorageBackedEventReader::new(reader).with_max_scan_events(max_scan_events))
}

fn default_surface_label() -> String {
    "cli".to_string()
}

fn default_allow_elevation() -> bool {
    true
}

/// Requesting principal and explicit pane/tier scope carried across every
/// supported recorder read and export frontend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalScope {
    /// Requesting actor identity (kind + stable identifier).
    pub actor: ActorIdentity,
    /// Optional explicit base access tier override (e.g., `Some(AccessTier::A0PublicMetadata)`
    /// for a metadata-only principal). When `None`, defaults to
    /// `AccessTier::default_for_actor(actor.kind)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_tier: Option<AccessTier>,
    /// Allowed pane IDs for this principal.
    /// - `None`: unrestricted across workspace panes.
    /// - `Some(panes)`: principal may only read/export events from panes in `panes`
    ///   (`Some(vec![])` denies all panes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_pane_ids: Option<Vec<u64>>,
    /// Whether this principal is allowed to use persisted elevation grants.
    #[serde(default = "default_allow_elevation")]
    pub allow_elevation: bool,
    /// Originating frontend surface recorded in the audit log (`"cli"`, `"robot"`, `"mcp"`, `"export"`).
    #[serde(default = "default_surface_label")]
    pub surface: String,
}

impl PrincipalScope {
    /// Create a principal scope with default tier for the actor kind and
    /// unrestricted panes.
    #[must_use]
    pub fn new(actor: ActorIdentity, surface: impl Into<String>) -> Self {
        Self {
            actor,
            base_tier: None,
            allowed_pane_ids: None,
            allow_elevation: true,
            surface: surface.into(),
        }
    }

    /// Restrict this principal to a specific base access tier.
    #[must_use]
    pub fn with_base_tier(mut self, tier: AccessTier) -> Self {
        self.base_tier = Some(tier);
        self
    }

    /// Create a strict metadata-only principal (`A0`, elevation disabled unless explicitly re-enabled).
    #[must_use]
    pub fn metadata_only(actor: ActorIdentity, surface: impl Into<String>) -> Self {
        Self {
            actor,
            base_tier: Some(AccessTier::A0PublicMetadata),
            allowed_pane_ids: None,
            allow_elevation: false,
            surface: surface.into(),
        }
    }

    /// Restrict this principal to the given set of allowed pane IDs.
    #[must_use]
    pub fn with_allowed_panes(mut self, pane_ids: Vec<u64>) -> Self {
        self.allowed_pane_ids = Some(pane_ids);
        self
    }

    /// Control whether this principal may elevate via persisted grants.
    #[must_use]
    pub fn with_allow_elevation(mut self, allow: bool) -> Self {
        self.allow_elevation = allow;
        self
    }

    /// Base tier before any persisted elevation grant is applied.
    #[must_use]
    pub fn base_tier(&self) -> AccessTier {
        self.base_tier
            .unwrap_or_else(|| AccessTier::default_for_actor(self.actor.kind))
    }
}

/// Persisted elevation grant stored durably in `<policy_dir>/grants.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedElevationGrant {
    pub actor: ActorIdentity,
    pub tier: AccessTier,
    pub justification: String,
    pub granted_at_ms: u64,
    pub ttl_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_pane_ids: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<u64>,
}

impl PersistedElevationGrant {
    /// True iff this grant has not been revoked and has not expired at `now_ms`.
    #[must_use]
    pub fn is_active_at(&self, now_ms: u64) -> bool {
        self.revoked_at_ms.is_none() && now_ms < self.granted_at_ms.saturating_add(self.ttl_ms)
    }

    /// True iff this grant was not explicitly revoked and has passed its TTL at `now_ms`.
    #[must_use]
    pub fn is_expired_at(&self, now_ms: u64) -> bool {
        self.revoked_at_ms.is_none() && now_ms >= self.granted_at_ms.saturating_add(self.ttl_ms)
    }

    /// Whether this grant covers every requested pane (unscoped grants cover all panes).
    #[must_use]
    pub fn covers_panes(&self, requested_panes: &[u64]) -> bool {
        match &self.allowed_pane_ids {
            None => true,
            Some(allowed) => {
                !requested_panes.is_empty()
                    && requested_panes.iter().all(|pane| allowed.contains(pane))
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedGrantsFile {
    schema_version: String,
    #[serde(default)]
    grants: Vec<PersistedElevationGrant>,
}

impl Default for PersistedGrantsFile {
    fn default() -> Self {
        Self {
            schema_version: RECORDER_GRANTS_SCHEMA_VERSION.to_string(),
            grants: Vec::new(),
        }
    }
}

/// Summary report returned by durable audit hash-chain verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditChainReport {
    pub audit_path: String,
    pub total_entries: u64,
    pub chain_intact: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_break_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_ordinals: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_hash: Option<String>,
}

/// Durable policy and hash-chained audit store persisting `grants.json` and
/// `audit.jsonl` under `<policy_dir>`.
///
/// Re-reads and validates disk state on every request so mid-pagination
/// revocations, clock advances past grant expiry, and process restarts are
/// enforced immediately. Fails closed with `QueryError::PolicyUnavailable` if
/// either file or directory is inaccessible, corrupted, tampered, or unwritable.
#[derive(Debug, Clone)]
pub struct DurablePolicyStore {
    policy_dir: PathBuf,
    audit_config: AuditLogConfig,
}

impl DurablePolicyStore {
    /// Create a durable policy store rooted at `policy_dir`.
    #[must_use]
    pub fn new(policy_dir: PathBuf) -> Self {
        Self {
            policy_dir,
            audit_config: AuditLogConfig::default(),
        }
    }

    /// Override audit log configuration (policy version, hash chain flag).
    #[must_use]
    pub fn with_audit_config(mut self, audit_config: AuditLogConfig) -> Self {
        self.audit_config = audit_config;
        self
    }

    /// Path to the durable grants file.
    #[must_use]
    pub fn grants_path(&self) -> PathBuf {
        self.policy_dir.join("grants.json")
    }

    /// Path to the durable hash-chained audit log file.
    #[must_use]
    pub fn audit_path(&self) -> PathBuf {
        self.policy_dir.join("audit.jsonl")
    }

    fn ensure_policy_dir(&self) -> Result<(), QueryError> {
        if let Ok(meta) = std::fs::symlink_metadata(&self.policy_dir) {
            if !meta.is_dir() {
                return Err(QueryError::PolicyUnavailable(
                    "policy_dir_not_a_directory".to_string(),
                ));
            }
        } else {
            std::fs::create_dir_all(&self.policy_dir).map_err(|_| {
                QueryError::PolicyUnavailable("policy_dir_create_failed".to_string())
            })?;
        }
        Ok(())
    }

    fn load_grants_file(&self) -> Result<PersistedGrantsFile, QueryError> {
        self.ensure_policy_dir()?;
        let path = self.grants_path();
        match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PersistedGrantsFile::default());
            }
            Err(_) => {
                return Err(QueryError::PolicyUnavailable(
                    "grants_metadata_unreadable".to_string(),
                ));
            }
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(QueryError::PolicyUnavailable(
                        "grants_path_not_regular_file".to_string(),
                    ));
                }
                if meta.len() > MAX_POLICY_GRANTS_BYTES {
                    return Err(QueryError::PolicyUnavailable(
                        "grants_file_exceeds_size_limit".to_string(),
                    ));
                }
            }
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|_| QueryError::PolicyUnavailable("grants_file_read_failed".to_string()))?;
        let parsed: PersistedGrantsFile = serde_json::from_str(&raw)
            .map_err(|_| QueryError::PolicyUnavailable("grants_file_corrupt_json".to_string()))?;
        if parsed.schema_version != RECORDER_GRANTS_SCHEMA_VERSION {
            return Err(QueryError::PolicyUnavailable(
                "grants_file_unsupported_schema".to_string(),
            ));
        }
        Ok(parsed)
    }

    fn save_grants_file(&self, file: &PersistedGrantsFile) -> Result<(), QueryError> {
        self.ensure_policy_dir()?;
        let bytes = serde_json::to_vec_pretty(file)
            .map_err(|_| QueryError::PolicyUnavailable("grants_serialize_failed".to_string()))?;
        write_file_atomic(&self.grants_path(), &bytes)
            .map_err(|_| QueryError::PolicyUnavailable("grants_persist_failed".to_string()))?;
        Ok(())
    }

    /// Load and verify all durable audit entries from `audit.jsonl`.
    pub fn read_audit_entries(&self) -> Result<Vec<RecorderAuditEntry>, QueryError> {
        self.ensure_policy_dir()?;
        let path = self.audit_path();
        match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(_) => {
                return Err(QueryError::PolicyUnavailable(
                    "audit_metadata_unreadable".to_string(),
                ));
            }
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(QueryError::PolicyUnavailable(
                        "audit_path_not_regular_file".to_string(),
                    ));
                }
                if meta.len() > MAX_POLICY_AUDIT_BYTES {
                    return Err(QueryError::PolicyUnavailable(
                        "audit_file_exceeds_size_limit".to_string(),
                    ));
                }
            }
        }
        let raw = std::fs::read_to_string(&path)
            .map_err(|_| QueryError::PolicyUnavailable("audit_file_read_failed".to_string()))?;
        let mut entries = Vec::new();
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let entry: RecorderAuditEntry = serde_json::from_str(line).map_err(|_| {
                QueryError::PolicyUnavailable("audit_file_corrupt_entry".to_string())
            })?;
            entries.push(entry);
        }
        if !entries.is_empty() {
            let verification = AuditLog::verify_chain(&entries, GENESIS_HASH);
            if !verification.chain_intact {
                return Err(QueryError::PolicyUnavailable(
                    "audit_hash_chain_broken".to_string(),
                ));
            }
        }
        Ok(entries)
    }

    /// Verify the durable audit chain on disk without mutating it.
    pub fn verify_audit_chain(&self) -> Result<AuditChainReport, QueryError> {
        self.ensure_policy_dir()?;
        let path = self.audit_path();
        let entries = match std::fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => {
                return Err(QueryError::PolicyUnavailable(
                    "audit_metadata_unreadable".to_string(),
                ));
            }
            Ok(meta) => {
                if !meta.is_file() {
                    return Err(QueryError::PolicyUnavailable(
                        "audit_path_not_regular_file".to_string(),
                    ));
                }
                let raw = std::fs::read_to_string(&path).map_err(|_| {
                    QueryError::PolicyUnavailable("audit_file_read_failed".to_string())
                })?;
                let mut parsed = Vec::new();
                for line in raw.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let entry: RecorderAuditEntry = serde_json::from_str(line).map_err(|_| {
                        QueryError::PolicyUnavailable("audit_file_corrupt_entry".to_string())
                    })?;
                    parsed.push(entry);
                }
                parsed
            }
        };
        let verification: ChainVerification = AuditLog::verify_chain(&entries, GENESIS_HASH);
        Ok(AuditChainReport {
            audit_path: path.display().to_string(),
            total_entries: verification.total_entries,
            chain_intact: verification.chain_intact,
            first_break_at: verification.first_break_at,
            missing_ordinals: verification.missing_ordinals,
            last_hash: entries.last().map(RecorderAuditEntry::hash),
        })
    }

    /// Append one hash-chained audit entry durably (`sync_all`) to `audit.jsonl`.
    pub fn append_audit_entry(
        &self,
        builder: AuditEventBuilder,
    ) -> Result<RecorderAuditEntry, QueryError> {
        let existing = self.read_audit_entries()?;
        let (next_ordinal, last_hash) = match existing.last() {
            Some(last) => (last.ordinal.saturating_add(1), last.hash()),
            None => (0, GENESIS_HASH.to_string()),
        };
        let log = AuditLog::resume(self.audit_config.clone(), next_ordinal, last_hash);
        let entry = log.append(builder);
        let mut line = serde_json::to_string(&entry)
            .map_err(|_| QueryError::PolicyUnavailable("audit_serialize_failed".to_string()))?;
        line.push('\n');

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.audit_path())
            .map_err(|_| QueryError::PolicyUnavailable("audit_file_open_failed".to_string()))?;
        file.write_all(line.as_bytes())
            .map_err(|_| QueryError::PolicyUnavailable("audit_file_write_failed".to_string()))?;
        file.sync_all()
            .map_err(|_| QueryError::PolicyUnavailable("audit_file_sync_failed".to_string()))?;
        Ok(entry)
    }

    /// Sweep any expired grants at `now_ms`, persisting the updated `grants.json`
    /// and recording `AccessApprovalExpired` in `audit.jsonl`.
    pub fn expire_grants(&self, now_ms: u64) -> Result<usize, QueryError> {
        let mut file = self.load_grants_file()?;
        let expired: Vec<PersistedElevationGrant> = file
            .grants
            .iter()
            .filter(|g| g.is_expired_at(now_ms))
            .cloned()
            .collect();
        if expired.is_empty() {
            // Still verify audit log accessibility so policy failures never hide.
            let _ = self.read_audit_entries()?;
            return Ok(0);
        }

        for grant in &expired {
            self.append_audit_entry(
                AuditEventBuilder::new(
                    AuditEventType::AccessApprovalExpired,
                    grant.actor.clone(),
                    now_ms,
                )
                .with_decision(AuthzDecision::Allow)
                .with_details(serde_json::json!({
                    "reason": "ttl_expired",
                    "granted_at_ms": grant.granted_at_ms,
                    "ttl_ms": grant.ttl_ms,
                    "tier": grant.tier.to_string(),
                })),
            )?;
        }

        file.grants.retain(|g| !g.is_expired_at(now_ms));
        self.save_grants_file(&file)?;
        Ok(expired.len())
    }

    /// Persist a new elevation grant for `actor` (replacing any prior grant for
    /// the same actor) and audit the grant durably.
    pub fn grant_elevation(
        &self,
        actor: ActorIdentity,
        tier: AccessTier,
        justification: String,
        allowed_pane_ids: Option<Vec<u64>>,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<PersistedElevationGrant, QueryError> {
        if justification.trim().is_empty() {
            return Err(QueryError::InvalidRequest(
                "elevation grant requires a non-empty justification".to_string(),
            ));
        }
        if ttl_ms == 0 {
            return Err(QueryError::InvalidRequest(
                "elevation grant ttl_ms must be positive".to_string(),
            ));
        }
        let mut file = self.load_grants_file()?;
        let grant = PersistedElevationGrant {
            actor: actor.clone(),
            tier,
            justification: justification.clone(),
            granted_at_ms: now_ms,
            ttl_ms,
            allowed_pane_ids: allowed_pane_ids.clone(),
            revoked_at_ms: None,
        };
        self.append_audit_entry(
            AuditEventBuilder::new(AuditEventType::AccessApprovalGranted, actor.clone(), now_ms)
                .with_decision(AuthzDecision::Allow)
                .with_justification(justification)
                .with_details(serde_json::json!({
                    "tier": tier.to_string(),
                    "ttl_ms": ttl_ms,
                    "allowed_pane_ids": allowed_pane_ids,
                })),
        )?;
        file.grants.retain(|g| g.actor != actor);
        file.grants.push(grant.clone());
        self.save_grants_file(&file)?;
        Ok(grant)
    }

    /// Revoke any active elevation grant for `actor` durably and audit the revocation.
    pub fn revoke_elevation(&self, actor: &ActorIdentity, now_ms: u64) -> Result<bool, QueryError> {
        let mut file = self.load_grants_file()?;
        let mut revoked = false;
        for grant in &mut file.grants {
            if &grant.actor == actor && grant.revoked_at_ms.is_none() {
                grant.revoked_at_ms = Some(now_ms);
                revoked = true;
            }
        }
        if revoked {
            self.append_audit_entry(
                AuditEventBuilder::new(
                    AuditEventType::AccessApprovalExpired,
                    actor.clone(),
                    now_ms,
                )
                .with_decision(AuthzDecision::Allow)
                .with_details(serde_json::json!({
                    "reason": "revoked",
                })),
            )?;
            self.save_grants_file(&file)?;
        } else {
            let _ = self.read_audit_entries()?;
        }
        Ok(revoked)
    }

    /// Find the currently active (unexpired, unrevoked) elevation grant for `actor` at `now_ms`.
    pub fn active_grant_for(
        &self,
        actor: &ActorIdentity,
        now_ms: u64,
    ) -> Result<Option<PersistedElevationGrant>, QueryError> {
        let _ = self.expire_grants(now_ms)?;
        let file = self.load_grants_file()?;
        Ok(file
            .grants
            .into_iter()
            .find(|g| g.actor == *actor && g.is_active_at(now_ms)))
    }
}

/// Configuration for [`AuthorizedRecorderService`].
#[derive(Debug, Clone)]
pub struct AuthorizedRecorderConfig {
    /// Selected recorder backend (`AppendLog`, `Rusqlite`, or disabled `FrankenSqlite`).
    pub backend: RecorderBackendKind,
    /// Directory containing recorder storage files (`events.log` / `events.sqlite3`).
    pub recorder_dir: PathBuf,
    /// Directory containing durable policy files (`grants.json`, `audit.jsonl`).
    pub policy_dir: PathBuf,
    /// Whether recorder storage reads are enabled (false -> `QueryError::StorageDisabled`).
    pub storage_enabled: bool,
    /// Whether the policy subsystem is available (false -> `QueryError::PolicyUnavailable`).
    pub policy_available: bool,
    /// Snapshot read limits for opening live readers.
    pub read_limits: AppendLogReadLimits,
    /// Maximum events scanned per query.
    pub max_scan_events: usize,
    /// Additional custom redaction regex patterns applied alongside built-in secret patterns.
    pub extra_redaction_patterns: Vec<String>,
}

impl AuthorizedRecorderConfig {
    /// Create a default configuration rooted at `<ft_dir>/recorder-log` and
    /// `<ft_dir>/recorder-policy` for the given selected backend.
    #[must_use]
    pub fn from_ft_dir(ft_dir: &Path, backend: RecorderBackendKind) -> Self {
        Self {
            backend,
            recorder_dir: ft_dir.join("recorder-log"),
            policy_dir: ft_dir.join("recorder-policy"),
            storage_enabled: true,
            policy_available: true,
            read_limits: AppendLogReadLimits::retained_recorder(),
            max_scan_events: DEFAULT_LIVE_MAX_SCAN_EVENTS,
            extra_redaction_patterns: Vec::new(),
        }
    }
}

/// Verified authorization context returned when authorizing an external release
/// (such as structured export or CASR export) through [`AuthorizedRecorderService`].
#[derive(Debug, Clone)]
pub struct AuthorizedAccessContext {
    pub effective_tier: AccessTier,
    pub effective_pane_ids: Vec<u64>,
    pub backend: RecorderBackendKind,
}

/// Compute a deterministic SHA-256 digest binding an audit entry to the exact
/// records released in a query or export page.
#[must_use]
pub fn compute_release_digest(events: &[QueryResultEvent]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ft.recorder.release.v1\0");
    hasher.update((events.len() as u64).to_le_bytes());
    for ev in events {
        hasher.update((ev.event_id.len() as u64).to_le_bytes());
        hasher.update(ev.event_id.as_bytes());
        hasher.update(ev.pane_id.to_le_bytes());
        hasher.update(ev.sequence.to_le_bytes());
        hasher.update(ev.occurred_at_ms.to_le_bytes());
        hasher.update([u8::from(ev.redacted), u8::from(ev.text.is_some())]);
        hasher.update(format!("{:?}", ev.sensitivity).as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

fn can_actor_elevate_to(actor_kind: crate::policy::ActorKind, required: AccessTier) -> bool {
    use crate::policy::ActorKind;
    match actor_kind {
        ActorKind::Human => true,
        ActorKind::Workflow => required <= AccessTier::A3PrivilegedRaw,
        ActorKind::Robot | ActorKind::Mcp => required <= AccessTier::A2FullQuery,
    }
}

/// Single authoritative policy boundary for all supported live recorder reads
/// and exports across CLI, Robot mode, and MCP surfaces.
///
/// Enforces:
/// 1. Policy dependency health (fail closed with `PolicyUnavailable`).
/// 2. Durable elevation grant reload, expiry sweep, and revocation enforcement
///    on every request/page (including across restarts).
/// 3. Principal tier + allowed pane scope enforcement.
/// 4. Storage enabled/backend selection check (`StorageDisabled`) distinct from
///    reader failure (`ReaderFailed`) and legitimate empty ranges (`Ok(empty)`).
/// 5. Tier + pattern redaction bound directly to released records.
/// 6. Durable hash-chained audit persistence BEFORE releasing any records.
pub struct AuthorizedRecorderService {
    config: AuthorizedRecorderConfig,
    policy_store: DurablePolicyStore,
}

impl AuthorizedRecorderService {
    /// Construct the authoritative recorder service for the given configuration.
    #[must_use]
    pub fn new(config: AuthorizedRecorderConfig) -> Self {
        let policy_store = DurablePolicyStore::new(config.policy_dir.clone());
        Self {
            config,
            policy_store,
        }
    }

    /// Access the underlying configuration.
    #[must_use]
    pub fn config(&self) -> &AuthorizedRecorderConfig {
        &self.config
    }

    /// Access the durable policy/audit store.
    #[must_use]
    pub fn policy_store(&self) -> &DurablePolicyStore {
        &self.policy_store
    }

    fn build_redactor(&self) -> Result<Redactor, QueryError> {
        if self.config.extra_redaction_patterns.is_empty() {
            return Ok(Redactor::new());
        }
        Redactor::with_custom_patterns_and_placeholder(&self.config.extra_redaction_patterns, None)
            .map_err(|_| QueryError::PolicyUnavailable("redactor_pattern_compile_failed".into()))
    }

    fn check_policy_available(&self) -> Result<(), QueryError> {
        if !self.config.policy_available {
            return Err(QueryError::PolicyUnavailable(
                "policy_dependency_disabled_or_unavailable".to_string(),
            ));
        }
        Ok(())
    }

    /// Resolve effective pane filter and enforce `principal.allowed_pane_ids`.
    fn resolve_pane_scope(
        principal: &PrincipalScope,
        requested_panes: &[u64],
    ) -> Result<Vec<u64>, QueryError> {
        let Some(allowed) = &principal.allowed_pane_ids else {
            return Ok(requested_panes.to_vec());
        };
        if allowed.is_empty() {
            return Err(QueryError::ScopeDenied {
                requested_panes: requested_panes.to_vec(),
                allowed_panes: Vec::new(),
            });
        }
        if requested_panes.is_empty() {
            return Ok(allowed.clone());
        }
        let unauthorized: Vec<u64> = requested_panes
            .iter()
            .copied()
            .filter(|pane| !allowed.contains(pane))
            .collect();
        if !unauthorized.is_empty() {
            return Err(QueryError::ScopeDenied {
                requested_panes: unauthorized,
                allowed_panes: allowed.clone(),
            });
        }
        Ok(requested_panes.to_vec())
    }

    /// Authorize a read or export request against current durable policy state,
    /// auditing denials, scope violations, and elevation requirements durably.
    pub fn authorize_request(
        &self,
        principal: &PrincipalScope,
        requested_panes: &[u64],
        required_tier: AccessTier,
        time_range: Option<TimeRange>,
        query_label: Option<&str>,
        event_type: AuditEventType,
        now_ms: u64,
    ) -> Result<AuthorizedAccessContext, QueryError> {
        self.check_policy_available()?;

        // Reload durable grants, sweep expirations, and verify audit chain integrity
        // on EVERY request so mid-pagination revocations/expiries and restarts apply immediately.
        let active_grant = self
            .policy_store
            .active_grant_for(&principal.actor, now_ms)?;

        // Enforce allowed pane scope first.
        let effective_pane_ids = match Self::resolve_pane_scope(principal, requested_panes) {
            Ok(panes) => panes,
            Err(err @ QueryError::ScopeDenied { .. }) => {
                self.policy_store.append_audit_entry(
                    AuditEventBuilder::new(event_type, principal.actor.clone(), now_ms)
                        .with_decision(AuthzDecision::Deny)
                        .with_scope(AuditScope {
                            pane_ids: requested_panes.to_vec(),
                            time_range: time_range.map(|tr| (tr.start_ms, tr.end_ms)),
                            query: query_label.map(str::to_string),
                            segment_ids: Vec::new(),
                            result_count: Some(0),
                        })
                        .with_details(serde_json::json!({
                            "surface": principal.surface,
                            "outcome": "scope_denied",
                            "error_code": err.error_code(),
                            "allowed_pane_ids": principal.allowed_pane_ids,
                        })),
                )?;
                return Err(err);
            }
            Err(other) => return Err(other),
        };

        // If pane-scope resolution expanded a wildcard text read to multiple
        // panes, enforce the cross-pane A2 tier requirement too.
        let required_tier =
            if required_tier >= AccessTier::A1RedactedQuery && effective_pane_ids.len() > 1 {
                required_tier.max(AccessTier::A2FullQuery)
            } else {
                required_tier
            };

        // Compute effective tier at `now_ms`, honoring both principal base_tier
        // and any active, unexpired, unrevoked grant whose pane scope covers the request.
        let base_tier = principal.base_tier();
        let grant_tier = if principal.allow_elevation {
            active_grant
                .as_ref()
                .filter(|g| {
                    if effective_pane_ids.is_empty() {
                        g.allowed_pane_ids.is_none()
                    } else {
                        g.covers_panes(&effective_pane_ids)
                    }
                })
                .map(|g| g.tier)
        } else {
            None
        };
        let effective_tier = grant_tier.map_or(base_tier, |gt| gt.max(base_tier));

        if !effective_tier.satisfies(required_tier) {
            let can_elevate = principal.allow_elevation
                && can_actor_elevate_to(principal.actor.kind, required_tier);
            if can_elevate {
                self.policy_store.append_audit_entry(
                    AuditEventBuilder::new(event_type, principal.actor.clone(), now_ms)
                        .with_decision(AuthzDecision::Elevate)
                        .with_scope(AuditScope {
                            pane_ids: effective_pane_ids,
                            time_range: time_range.map(|tr| (tr.start_ms, tr.end_ms)),
                            query: query_label.map(str::to_string),
                            segment_ids: Vec::new(),
                            result_count: Some(0),
                        })
                        .with_details(serde_json::json!({
                            "surface": principal.surface,
                            "outcome": "elevation_required",
                            "effective_tier": effective_tier.to_string(),
                            "required_tier": required_tier.to_string(),
                            "allowed_pane_ids": principal.allowed_pane_ids,
                        })),
                )?;
                return Err(QueryError::ElevationRequired {
                    required_tier,
                    current_tier: effective_tier,
                });
            }
            self.policy_store.append_audit_entry(
                AuditEventBuilder::new(event_type, principal.actor.clone(), now_ms)
                    .with_decision(AuthzDecision::Deny)
                    .with_scope(AuditScope {
                        pane_ids: effective_pane_ids,
                        time_range: time_range.map(|tr| (tr.start_ms, tr.end_ms)),
                        query: query_label.map(str::to_string),
                        segment_ids: Vec::new(),
                        result_count: Some(0),
                    })
                    .with_details(serde_json::json!({
                        "surface": principal.surface,
                        "outcome": "access_denied",
                        "effective_tier": effective_tier.to_string(),
                        "required_tier": required_tier.to_string(),
                        "allowed_pane_ids": principal.allowed_pane_ids,
                    })),
            )?;
            return Err(QueryError::AccessDenied {
                actor_tier: effective_tier,
                required_tier,
            });
        }

        Ok(AuthorizedAccessContext {
            effective_tier,
            effective_pane_ids,
            backend: self.config.backend,
        })
    }

    /// Execute an authorized live query backed by the workspace's selected
    /// storage reader (`AppendLogEventReader` or `RusqliteEventReader`).
    pub fn query(
        &self,
        principal: &PrincipalScope,
        request: &RecorderQueryRequest,
        now_ms: u64,
    ) -> Result<RecorderQueryResponse, QueryError> {
        let start = std::time::Instant::now();
        if let Some(tr) = request.time_range {
            if tr.start_ms > tr.end_ms {
                return Err(QueryError::InvalidRequest(
                    "time_range start_ms must not exceed end_ms".to_string(),
                ));
            }
        }
        self.check_policy_available()?;
        let redactor = self.build_redactor()?;

        let required_tier = request.required_tier();
        let audit_event_type = if required_tier >= AccessTier::A3PrivilegedRaw {
            AuditEventType::RecorderQueryPrivileged
        } else {
            AuditEventType::RecorderQuery
        };
        let sanitized_query_label = request
            .text_pattern
            .as_deref()
            .map(|q| redact_audit_query(q).unwrap_or_else(|| q.to_string()));

        let auth = self.authorize_request(
            principal,
            &request.pane_ids,
            required_tier,
            request.time_range,
            sanitized_query_label.as_deref(),
            audit_event_type,
            now_ms,
        )?;

        // Open the actual selected reader AFTER policy authorization so disabled
        // storage and reader failures are reported distinctly and audited without
        // ever returning raw content.
        let reader = match open_selected_recorder_reader(
            self.config.backend,
            &self.config.recorder_dir,
            self.config.read_limits,
            self.config.storage_enabled,
            self.config.max_scan_events,
        ) {
            Ok(reader) => reader,
            Err(err) => {
                let outcome = match &err {
                    QueryError::StorageDisabled(_) => "storage_disabled",
                    QueryError::ReaderFailed(_) => "reader_failed",
                    _ => "failed",
                };
                self.policy_store.append_audit_entry(
                    AuditEventBuilder::new(audit_event_type, principal.actor.clone(), now_ms)
                        .with_decision(AuthzDecision::Allow)
                        .with_scope(AuditScope {
                            pane_ids: auth.effective_pane_ids,
                            time_range: request.time_range.map(|tr| (tr.start_ms, tr.end_ms)),
                            query: sanitized_query_label,
                            segment_ids: Vec::new(),
                            result_count: Some(0),
                        })
                        .with_details(serde_json::json!({
                            "surface": principal.surface,
                            "outcome": outcome,
                            "error_code": err.error_code(),
                            "effective_tier": auth.effective_tier.to_string(),
                        })),
                )?;
                return Err(err);
            }
        };

        let filter = EventFilter {
            time_range: request.time_range,
            pane_ids: auth.effective_pane_ids.clone(),
            sources: request.sources.clone(),
            text_pattern: request.text_pattern.clone(),
        };

        let raw_events = match reader.try_read_events(&filter) {
            Ok(events) => events,
            Err(err) => {
                self.policy_store.append_audit_entry(
                    AuditEventBuilder::new(audit_event_type, principal.actor.clone(), now_ms)
                        .with_decision(AuthzDecision::Allow)
                        .with_scope(AuditScope {
                            pane_ids: auth.effective_pane_ids,
                            time_range: request.time_range.map(|tr| (tr.start_ms, tr.end_ms)),
                            query: sanitized_query_label,
                            segment_ids: Vec::new(),
                            result_count: Some(0),
                        })
                        .with_details(serde_json::json!({
                            "surface": principal.surface,
                            "outcome": "reader_failed",
                            "error_code": err.error_code(),
                            "effective_tier": auth.effective_tier.to_string(),
                        })),
                )?;
                return Err(err);
            }
        };
        let total_scanned = raw_events.len();

        let filtered: Vec<_> = raw_events
            .into_iter()
            .filter(|event| {
                sensitivity_tier_matches_range(
                    classify_event_sensitivity(event),
                    request.min_sensitivity,
                    request.max_sensitivity,
                )
            })
            .collect();
        let total_matched = filtered.len();

        let page: Vec<_> = filtered
            .into_iter()
            .skip(request.offset)
            .take(request.limit)
            .collect();
        let has_more = request.offset.saturating_add(page.len()) < total_matched;

        let mut events_redacted = 0usize;
        let mut events_excluded = 0usize;
        let mut result_events = Vec::with_capacity(page.len());

        for event in &page {
            let sensitivity = classify_event_sensitivity(event);
            let (mut text, mut was_redacted) = redact_for_tier(
                event,
                auth.effective_tier,
                request.include_text,
                sensitivity,
            );

            // Apply pattern redactor on top of tier redaction for all non-raw tiers.
            if auth.effective_tier < AccessTier::A3PrivilegedRaw {
                if let Some(ref current_text) = text {
                    let scrubbed = redactor.redact(current_text);
                    if scrubbed != *current_text {
                        text = Some(scrubbed);
                        was_redacted = true;
                    }
                }
            }

            if was_redacted {
                events_redacted += 1;
            }
            if auth.effective_tier == AccessTier::A0PublicMetadata && text.is_some() {
                events_excluded += 1;
                continue;
            }

            result_events.push(QueryResultEvent {
                event_id: event.event_id.clone(),
                pane_id: event.pane_id,
                source: event.source,
                occurred_at_ms: event.occurred_at_ms,
                sequence: event.sequence,
                session_id: event.session_id.clone(),
                text,
                redacted: was_redacted,
                sensitivity,
                event_kind: classify_event_kind(&event.payload),
            });
        }

        let release_digest = compute_release_digest(&result_events);
        let released_ids: Vec<String> = result_events
            .iter()
            .take(MAX_INLINE_AUDIT_RELEASE_IDS)
            .map(|e| e.event_id.clone())
            .collect();
        let released_ids_truncated = result_events.len() > MAX_INLINE_AUDIT_RELEASE_IDS;
        let redaction_applied = events_redacted > 0;
        let final_event_type = if auth.effective_tier >= AccessTier::A3PrivilegedRaw {
            AuditEventType::RecorderQueryPrivileged
        } else {
            AuditEventType::RecorderQuery
        };

        // Persist the release-bound audit entry BEFORE returning any data.
        // If audit persistence fails, fail closed with PolicyUnavailable and release zero records.
        self.policy_store.append_audit_entry(
            AuditEventBuilder::new(final_event_type, principal.actor.clone(), now_ms)
                .with_decision(AuthzDecision::Allow)
                .with_scope(AuditScope {
                    pane_ids: auth.effective_pane_ids,
                    time_range: request.time_range.map(|tr| (tr.start_ms, tr.end_ms)),
                    query: sanitized_query_label,
                    segment_ids: Vec::new(),
                    result_count: Some(result_events.len() as u64),
                })
                .with_details(serde_json::json!({
                    "surface": principal.surface,
                    "outcome": "allowed",
                    "backend": self.config.backend.to_string(),
                    "effective_tier": auth.effective_tier.to_string(),
                    "required_tier": required_tier.to_string(),
                    "include_text": request.include_text,
                    "offset": request.offset,
                    "limit": request.limit,
                    "total_matched": total_matched,
                    "released_count": result_events.len(),
                    "redacted_count": events_redacted,
                    "redaction_applied": redaction_applied,
                    "released_event_ids": released_ids,
                    "released_event_ids_truncated": released_ids_truncated,
                    "release_digest_sha256": release_digest,
                    "allowed_pane_ids": principal.allowed_pane_ids,
                })),
        )?;

        Ok(RecorderQueryResponse {
            events: result_events,
            total_count: total_matched,
            has_more,
            effective_tier: auth.effective_tier,
            redaction_applied,
            stats: QueryStats {
                events_scanned: total_scanned,
                events_matched: total_matched,
                events_redacted,
                events_excluded,
                duration: start.elapsed(),
            },
        })
    }

    /// Persist a durable elevation grant (survives restarts and takes effect immediately).
    pub fn grant_elevation(
        &self,
        actor: ActorIdentity,
        tier: AccessTier,
        justification: String,
        allowed_pane_ids: Option<Vec<u64>>,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<PersistedElevationGrant, QueryError> {
        self.check_policy_available()?;
        self.policy_store.grant_elevation(
            actor,
            tier,
            justification,
            allowed_pane_ids,
            now_ms,
            ttl_ms,
        )
    }

    /// Revoke any active elevation grant durably (takes effect on the next page/export and across restarts).
    pub fn revoke_elevation(&self, actor: &ActorIdentity, now_ms: u64) -> Result<bool, QueryError> {
        self.check_policy_available()?;
        self.policy_store.revoke_elevation(actor, now_ms)
    }

    /// Sweep expired grants from the durable policy store.
    pub fn expire_grants(&self, now_ms: u64) -> Result<usize, QueryError> {
        self.check_policy_available()?;
        self.policy_store.expire_grants(now_ms)
    }

    /// Verify the durable audit hash chain on disk.
    pub fn verify_audit_chain(&self) -> Result<AuditChainReport, QueryError> {
        self.check_policy_available()?;
        self.policy_store.verify_audit_chain()
    }

    /// Read all verified durable audit entries from disk.
    pub fn read_audit_entries(&self) -> Result<Vec<RecorderAuditEntry>, QueryError> {
        self.check_policy_available()?;
        self.policy_store.read_audit_entries()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::ActorKind;
    use crate::recorder_audit::AuditLogConfig;
    use crate::recording::{
        RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEventCausality, RecorderEventPayload,
        RecorderEventSource, RecorderIngressKind, RecorderRedactionLevel, RecorderSegmentKind,
        RecorderTextEncoding,
    };

    #[test]
    fn redact_audit_query_is_char_boundary_safe(/* ft-c8z2q */) {
        // Multibyte char straddling byte 50: 49 ASCII + 'é' (2 bytes, bytes
        // 49-50) + filler to exceed 50 chars. Old `&q[..50]` panicked because
        // byte 50 was mid-`é`.
        let q = format!("{}é{}", "a".repeat(49), "b".repeat(10));
        assert!(q.len() > 50, "must exceed 50 bytes to hit the old slice");
        assert!(
            !q.is_char_boundary(50),
            "byte 50 must be mid-char for repro"
        );
        let redacted = redact_audit_query(&q).expect("query >50 chars is truncated");
        assert!(redacted.ends_with("...[redacted]"));
        // 50 chars kept (49 'a' + the 'é'), then the marker — no panic.
        assert_eq!(redacted, format!("{}é...[redacted]", "a".repeat(49)));
        // Short queries and exactly-50-char queries are left unredacted.
        assert_eq!(redact_audit_query("short"), None);
        assert_eq!(redact_audit_query(&"x".repeat(50)), None);
        // Pure multibyte beyond 50 chars truncates cleanly without panic.
        let emoji = "🚀".repeat(60);
        assert!(
            redact_audit_query(&emoji)
                .unwrap()
                .ends_with("...[redacted]")
        );
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn make_event(
        pane_id: u64,
        seq: u64,
        ts_ms: u64,
        text: &str,
        redaction: RecorderRedactionLevel,
    ) -> RecorderEvent {
        RecorderEvent {
            schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
            event_id: format!("evt-{}-{}", pane_id, seq),
            pane_id,
            session_id: Some("sess-1".into()),
            workflow_id: None,
            correlation_id: None,
            source: RecorderEventSource::WeztermMux,
            occurred_at_ms: ts_ms,
            recorded_at_ms: ts_ms + 1,
            sequence: seq,
            causality: RecorderEventCausality {
                parent_event_id: None,
                trigger_event_id: None,
                root_event_id: None,
            },
            payload: RecorderEventPayload::IngressText {
                text: text.to_string(),
                encoding: RecorderTextEncoding::Utf8,
                redaction,
                ingress_kind: RecorderIngressKind::SendText,
            },
        }
    }

    fn make_egress_event(
        pane_id: u64,
        seq: u64,
        ts_ms: u64,
        text: &str,
        redaction: RecorderRedactionLevel,
    ) -> RecorderEvent {
        RecorderEvent {
            schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
            event_id: format!("evt-{}-{}", pane_id, seq),
            pane_id,
            session_id: None,
            workflow_id: None,
            correlation_id: None,
            source: RecorderEventSource::WeztermMux,
            occurred_at_ms: ts_ms,
            recorded_at_ms: ts_ms + 1,
            sequence: seq,
            causality: RecorderEventCausality {
                parent_event_id: None,
                trigger_event_id: None,
                root_event_id: None,
            },
            payload: RecorderEventPayload::EgressOutput {
                text: text.to_string(),
                encoding: RecorderTextEncoding::Utf8,
                redaction,
                segment_kind: RecorderSegmentKind::Delta,
                is_gap: false,
            },
        }
    }

    fn make_lifecycle_event(pane_id: u64, seq: u64, ts_ms: u64) -> RecorderEvent {
        RecorderEvent {
            schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
            event_id: format!("evt-{}-{}", pane_id, seq),
            pane_id,
            session_id: None,
            workflow_id: None,
            correlation_id: None,
            source: RecorderEventSource::WeztermMux,
            occurred_at_ms: ts_ms,
            recorded_at_ms: ts_ms + 1,
            sequence: seq,
            causality: RecorderEventCausality {
                parent_event_id: None,
                trigger_event_id: None,
                root_event_id: None,
            },
            payload: RecorderEventPayload::LifecycleMarker {
                lifecycle_phase: crate::recording::RecorderLifecyclePhase::PaneOpened,
                reason: Some("test".into()),
                details: serde_json::Value::Null,
            },
        }
    }

    fn human_actor() -> ActorIdentity {
        ActorIdentity::new(ActorKind::Human, "user-1")
    }

    fn robot_actor() -> ActorIdentity {
        ActorIdentity::new(ActorKind::Robot, "agent-42")
    }

    fn workflow_actor() -> ActorIdentity {
        ActorIdentity::new(ActorKind::Workflow, "wf-restore")
    }

    fn test_store(events: Vec<RecorderEvent>) -> InMemoryEventStore {
        let store = InMemoryEventStore::new();
        store.insert(events);
        store
    }

    fn test_executor(events: Vec<RecorderEvent>) -> RecorderQueryExecutor<InMemoryEventStore> {
        RecorderQueryExecutor::new(test_store(events), AuditLog::new(AuditLogConfig::default()))
    }

    fn now() -> u64 {
        1700000000000
    }

    // -----------------------------------------------------------------------
    // Query request tests
    // -----------------------------------------------------------------------

    #[test]
    fn query_request_defaults() {
        let req = RecorderQueryRequest::default();
        assert_eq!(req.limit, 100);
        assert!(req.include_text);
        assert_eq!(req.pane_ids, [] as [u64; 0]);
        assert!(req.time_range.is_none());
    }

    #[test]
    fn query_required_tier_metadata_only() {
        let req = RecorderQueryRequest::default().with_text(false);
        assert_eq!(req.required_tier(), AccessTier::A0PublicMetadata);
    }

    #[test]
    fn query_required_tier_single_pane() {
        let req = RecorderQueryRequest::for_panes(vec![1]);
        assert_eq!(req.required_tier(), AccessTier::A1RedactedQuery);
    }

    #[test]
    fn query_required_tier_cross_pane() {
        let req = RecorderQueryRequest::for_panes(vec![1, 2]);
        assert_eq!(req.required_tier(), AccessTier::A2FullQuery);
    }

    #[test]
    fn query_required_tier_text_search() {
        let req = RecorderQueryRequest::text_search("error");
        assert_eq!(req.required_tier(), AccessTier::A2FullQuery);
    }

    #[test]
    fn query_required_tier_t3_filter_respects_query_shape() {
        let mut req = RecorderQueryRequest::for_panes(vec![1]);
        req.min_sensitivity = Some(SensitivityTier::T3Restricted);
        req.max_sensitivity = Some(SensitivityTier::T3Restricted);
        assert_eq!(req.required_tier(), AccessTier::A1RedactedQuery);

        let mut search_req = RecorderQueryRequest::text_search("secret");
        search_req.min_sensitivity = Some(SensitivityTier::T3Restricted);
        search_req.max_sensitivity = Some(SensitivityTier::T3Restricted);
        assert_eq!(search_req.required_tier(), AccessTier::A2FullQuery);
    }

    // -----------------------------------------------------------------------
    // Time range tests
    // -----------------------------------------------------------------------

    #[test]
    fn time_range_contains() {
        let tr = TimeRange {
            start_ms: 100,
            end_ms: 200,
        };
        assert!(tr.contains(100));
        assert!(tr.contains(150));
        assert!(tr.contains(200));
        assert!(!tr.contains(99));
        assert!(!tr.contains(201));
    }

    // -----------------------------------------------------------------------
    // In-memory store tests
    // -----------------------------------------------------------------------

    #[test]
    fn in_memory_store_insert_and_read() {
        let store = InMemoryEventStore::new();
        assert!(store.is_empty());

        store.insert(vec![
            make_event(1, 0, 100, "hello", RecorderRedactionLevel::None),
            make_event(1, 1, 200, "world", RecorderRedactionLevel::None),
        ]);

        assert_eq!(store.len(), 2);

        let all = store.read_events(&EventFilter::default());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].occurred_at_ms, 100);
        assert_eq!(all[1].occurred_at_ms, 200);
    }

    #[test]
    fn store_filters_by_pane() {
        let store = test_store(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(2, 1, 200, "b", RecorderRedactionLevel::None),
            make_event(1, 2, 300, "c", RecorderRedactionLevel::None),
        ]);

        let filter = EventFilter {
            pane_ids: vec![1],
            ..Default::default()
        };
        let results = store.read_events(&filter);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|e| e.pane_id == 1));
    }

    #[test]
    fn store_filters_by_time_range() {
        let store = test_store(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(1, 1, 200, "b", RecorderRedactionLevel::None),
            make_event(1, 2, 300, "c", RecorderRedactionLevel::None),
        ]);

        let filter = EventFilter {
            time_range: Some(TimeRange {
                start_ms: 150,
                end_ms: 250,
            }),
            ..Default::default()
        };
        let results = store.read_events(&filter);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].occurred_at_ms, 200);
    }

    #[test]
    fn store_filters_by_text_pattern() {
        let store = test_store(vec![
            make_event(
                1,
                0,
                100,
                "error: file not found",
                RecorderRedactionLevel::None,
            ),
            make_event(1, 1, 200, "success: done", RecorderRedactionLevel::None),
            make_event(1, 2, 300, "error: timeout", RecorderRedactionLevel::None),
        ]);

        let filter = EventFilter {
            text_pattern: Some("error".to_string()),
            ..Default::default()
        };
        let results = store.read_events(&filter);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn store_filters_by_source() {
        let mut evt = make_event(1, 0, 100, "a", RecorderRedactionLevel::None);
        evt.source = RecorderEventSource::RobotMode;

        let store = test_store(vec![
            evt,
            make_event(1, 1, 200, "b", RecorderRedactionLevel::None),
        ]);

        let filter = EventFilter {
            sources: vec![RecorderEventSource::RobotMode],
            ..Default::default()
        };
        let results = store.read_events(&filter);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, RecorderEventSource::RobotMode);
    }

    // -----------------------------------------------------------------------
    // Executor: basic query
    // -----------------------------------------------------------------------

    #[test]
    fn execute_basic_query_human() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "hello world", RecorderRedactionLevel::None),
            make_event(1, 1, 200, "goodbye", RecorderRedactionLevel::None),
        ]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        assert_eq!(resp.events.len(), 2);
        assert_eq!(resp.total_count, 2);
        assert!(!resp.has_more);
        assert_eq!(resp.effective_tier, AccessTier::A2FullQuery);
    }

    #[test]
    fn execute_pagination() {
        let events: Vec<_> = (0..10)
            .map(|i| {
                make_event(
                    1,
                    i,
                    100 + i * 10,
                    &format!("event-{}", i),
                    RecorderRedactionLevel::None,
                )
            })
            .collect();

        let exec = test_executor(events);
        let req = RecorderQueryRequest::for_panes(vec![1])
            .with_limit(3)
            .with_offset(0);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        assert_eq!(resp.events.len(), 3);
        assert_eq!(resp.total_count, 10);
        assert!(resp.has_more);

        // Page 2.
        let req2 = RecorderQueryRequest::for_panes(vec![1])
            .with_limit(3)
            .with_offset(3);
        let resp2 = exec.execute(&human_actor(), &req2, now()).unwrap();
        assert_eq!(resp2.events.len(), 3);
        assert!(resp2.has_more);

        // Last page.
        let req3 = RecorderQueryRequest::for_panes(vec![1])
            .with_limit(3)
            .with_offset(9);
        let resp3 = exec.execute(&human_actor(), &req3, now()).unwrap();
        assert_eq!(resp3.events.len(), 1);
        assert!(!resp3.has_more);
    }

    #[test]
    fn execute_time_range_filter() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(1, 1, 200, "b", RecorderRedactionLevel::None),
            make_event(1, 2, 300, "c", RecorderRedactionLevel::None),
        ]);

        let req = RecorderQueryRequest::in_range(150, 250);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert_eq!(resp.events.len(), 1);
        assert_eq!(resp.events[0].event_id, "evt-1-1");
    }

    #[test]
    fn execute_text_search() {
        let exec = test_executor(vec![
            make_event(
                1,
                0,
                100,
                "compile error: missing semi",
                RecorderRedactionLevel::None,
            ),
            make_event(1, 1, 200, "all tests pass", RecorderRedactionLevel::None),
            make_event(
                1,
                2,
                300,
                "error: timeout expired",
                RecorderRedactionLevel::None,
            ),
        ]);

        let req = RecorderQueryRequest::text_search("error");
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert_eq!(resp.events.len(), 2);
    }

    // -----------------------------------------------------------------------
    // Executor: access control
    // -----------------------------------------------------------------------

    #[test]
    fn robot_denied_cross_pane_query() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(2, 1, 200, "b", RecorderRedactionLevel::None),
        ]);

        // Robot has A1 by default; cross-pane needs A2.
        let req = RecorderQueryRequest::for_panes(vec![1, 2]);
        let result = exec.execute(&robot_actor(), &req, now());

        assert!(result.is_err());
        match result.unwrap_err() {
            QueryError::ElevationRequired { .. } => {}
            other => panic!("expected ElevationRequired, got {:?}", other),
        }
    }

    #[test]
    fn robot_allowed_metadata_only() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello",
            RecorderRedactionLevel::None,
        )]);

        // A0 metadata query — robot should be allowed.
        let req = RecorderQueryRequest::default().with_text(false);
        let resp = exec.execute(&robot_actor(), &req, now()).unwrap();
        assert_eq!(resp.effective_tier, AccessTier::A1RedactedQuery);
        // Text should be None since include_text=false.
        assert!(resp.events[0].text.is_none());
    }

    #[test]
    fn robot_single_pane_allowed() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello world",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&robot_actor(), &req, now()).unwrap();
        assert_eq!(resp.events.len(), 1);
        assert_eq!(resp.effective_tier, AccessTier::A1RedactedQuery);
    }

    #[test]
    fn denied_query_generates_audit_entry() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "a",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1, 2]);
        let _ = exec.execute(&robot_actor(), &req, now());

        let entries = exec.audit_log().entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].decision, AuthzDecision::Elevate);
    }

    #[test]
    fn successful_query_generates_audit_entry() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let _ = exec.execute(&human_actor(), &req, now());

        let entries = exec.audit_log().entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].decision, AuthzDecision::Allow);
        assert_eq!(entries[0].event_type, AuditEventType::RecorderQuery);
    }

    // -----------------------------------------------------------------------
    // Executor: redaction
    // -----------------------------------------------------------------------

    #[test]
    fn robot_sees_t1_text_but_t2_masked() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "normal output", RecorderRedactionLevel::None),
            make_event(
                1,
                1,
                200,
                "secret: API_KEY=abc123def",
                RecorderRedactionLevel::Partial,
            ),
        ]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&robot_actor(), &req, now()).unwrap();

        // T1 (unredacted None): visible to A1.
        assert_eq!(resp.events[0].text.as_deref(), Some("normal output"));
        assert!(!resp.events[0].redacted);

        // T2 (Partial redaction): masked for A1.
        assert_ne!(
            resp.events[1].text.as_deref(),
            Some("secret: API_KEY=abc123def")
        );
        assert!(resp.events[1].redacted);
    }

    #[test]
    fn human_sees_t2_text_unmasked() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "sensitive data here",
            RecorderRedactionLevel::Partial,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        // Human has A2: can see T2 data.
        assert_eq!(resp.events[0].text.as_deref(), Some("sensitive data here"));
        assert!(!resp.events[0].redacted);
    }

    #[test]
    fn metadata_only_strips_text() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::default().with_text(false);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        assert!(resp.events[0].text.is_none());
        assert!(!resp.events[0].redacted);
    }

    // -----------------------------------------------------------------------
    // Executor: elevation
    // -----------------------------------------------------------------------

    #[test]
    fn elevation_grants_higher_tier() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(2, 1, 200, "b", RecorderRedactionLevel::None),
        ]);

        let actor = robot_actor();

        // Initially denied cross-pane.
        let req = RecorderQueryRequest::for_panes(vec![1, 2]);
        assert!(exec.execute(&actor, &req, now()).is_err());

        // Grant elevation.
        exec.grant_elevation(
            actor.clone(),
            AccessTier::A2FullQuery,
            "incident investigation".to_string(),
            now(),
            60_000, // 60s TTL
        );

        // Now allowed.
        let resp = exec.execute(&actor, &req, now()).unwrap();
        assert_eq!(resp.events.len(), 2);
        assert_eq!(resp.effective_tier, AccessTier::A2FullQuery);
    }

    #[test]
    fn elevation_expires() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(2, 1, 200, "b", RecorderRedactionLevel::None),
        ]);

        let actor = robot_actor();
        exec.grant_elevation(
            actor.clone(),
            AccessTier::A2FullQuery,
            "temp".to_string(),
            now(),
            10_000, // 10s TTL
        );

        // Works within TTL.
        let req = RecorderQueryRequest::for_panes(vec![1, 2]);
        assert!(exec.execute(&actor, &req, now() + 5_000).is_ok());

        // Fails after TTL.
        assert!(exec.execute(&actor, &req, now() + 15_000).is_err());
    }

    #[test]
    fn elevation_revocation() {
        let exec = test_executor(vec![]);
        let actor = robot_actor();

        exec.grant_elevation(
            actor.clone(),
            AccessTier::A3PrivilegedRaw,
            "debug".to_string(),
            now(),
            300_000,
        );
        assert_eq!(exec.active_grants(), 1);

        exec.revoke_elevation(&actor, now());
        assert_eq!(exec.active_grants(), 0);

        // Audit log should show both grant and revoke.
        let entries = exec.audit_log().entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event_type, AuditEventType::AccessApprovalGranted);
        assert_eq!(entries[1].event_type, AuditEventType::AccessApprovalExpired);
    }

    #[test]
    fn expire_grants_cleans_up() {
        let exec = test_executor(vec![]);

        exec.grant_elevation(
            robot_actor(),
            AccessTier::A2FullQuery,
            "r1".to_string(),
            now(),
            1_000,
        );
        exec.grant_elevation(
            workflow_actor(),
            AccessTier::A3PrivilegedRaw,
            "w1".to_string(),
            now(),
            100_000,
        );

        assert_eq!(exec.active_grants(), 2);

        // Expire after 5s — robot's 1s TTL should be gone.
        let expired = exec.expire_grants(now() + 5_000);
        assert_eq!(expired, 1);
        assert_eq!(exec.active_grants(), 1);
    }

    // -----------------------------------------------------------------------
    // Executor: explain / query plan
    // -----------------------------------------------------------------------

    #[test]
    fn explain_human_simple_query() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "a",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let plan = exec.explain(&human_actor(), &req, now());

        assert!(plan.can_execute);
        assert!(!plan.elevation_needed);
        assert_eq!(plan.required_tier, AccessTier::A1RedactedQuery);
        assert_eq!(plan.estimated_scan_count, 1);
    }

    #[test]
    fn explain_robot_denied() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "a",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::text_search("a"); // needs A2
        let plan = exec.explain(&robot_actor(), &req, now());

        assert!(!plan.can_execute);
        assert!(plan.elevation_needed);
    }

    #[test]
    fn explain_respects_min_sensitivity_bounds() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "secret",
            RecorderRedactionLevel::Full,
        )]);

        let mut req = RecorderQueryRequest::for_panes(vec![1]);
        req.min_sensitivity = Some(SensitivityTier::T3Restricted);

        let plan = exec.explain(&human_actor(), &req, now());
        assert_eq!(
            plan.sensitivity_tiers_accessed,
            vec![SensitivityTier::T3Restricted]
        );
    }

    // -----------------------------------------------------------------------
    // Sensitivity filtering
    // -----------------------------------------------------------------------

    #[test]
    fn filter_by_max_sensitivity() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "public", RecorderRedactionLevel::None), // T1
            make_event(1, 1, 200, "redacted", RecorderRedactionLevel::Partial), // T2
        ]);

        let mut req = RecorderQueryRequest::for_panes(vec![1]);
        req.max_sensitivity = Some(SensitivityTier::T1Standard);

        let resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert_eq!(resp.events.len(), 1);
        assert_eq!(resp.events[0].sensitivity, SensitivityTier::T1Standard);
    }

    #[test]
    fn filter_by_min_sensitivity() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "public", RecorderRedactionLevel::None), // T1
            make_event(1, 1, 200, "redacted", RecorderRedactionLevel::Partial), // T2
        ]);

        let mut req = RecorderQueryRequest::for_panes(vec![1]);
        req.min_sensitivity = Some(SensitivityTier::T2Sensitive);

        let resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert_eq!(resp.events.len(), 1);
        assert_eq!(resp.events[0].sensitivity, SensitivityTier::T2Sensitive);
    }

    #[test]
    fn t3_filter_uses_redaction_instead_of_privileged_requirement() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "super secret content",
            RecorderRedactionLevel::Full,
        )]);

        let mut req = RecorderQueryRequest::for_panes(vec![1]);
        req.min_sensitivity = Some(SensitivityTier::T3Restricted);
        req.max_sensitivity = Some(SensitivityTier::T3Restricted);

        let resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert_eq!(resp.effective_tier, AccessTier::A2FullQuery);
        assert_eq!(resp.events.len(), 1);
        assert_eq!(resp.events[0].sensitivity, SensitivityTier::T3Restricted);
        assert!(resp.events[0].redacted);
        assert_ne!(resp.events[0].text.as_deref(), Some("super secret content"));
    }

    // -----------------------------------------------------------------------
    // Event kind classification
    // -----------------------------------------------------------------------

    #[test]
    fn event_kind_classification() {
        assert_eq!(
            classify_event_kind(&RecorderEventPayload::IngressText {
                text: "x".into(),
                encoding: RecorderTextEncoding::Utf8,
                redaction: RecorderRedactionLevel::None,
                ingress_kind: RecorderIngressKind::SendText,
            }),
            QueryEventKind::IngressText
        );

        assert_eq!(
            classify_event_kind(&RecorderEventPayload::EgressOutput {
                text: "x".into(),
                encoding: RecorderTextEncoding::Utf8,
                redaction: RecorderRedactionLevel::None,
                segment_kind: RecorderSegmentKind::Delta,
                is_gap: false,
            }),
            QueryEventKind::EgressOutput
        );
    }

    // -----------------------------------------------------------------------
    // Masking
    // -----------------------------------------------------------------------

    #[test]
    fn mask_text_short() {
        assert_eq!(mask_text("ab"), "**");
        assert_eq!(mask_text("abc"), "***");
        assert_eq!(mask_text("12345678"), "********");
    }

    #[test]
    fn mask_text_long() {
        let masked = mask_text("API_KEY=secret123");
        assert!(masked.starts_with("AP"));
        assert!(masked.ends_with("23"));
        assert!(masked.contains("*"));
        assert_eq!(masked.len(), 17); // same length as original
    }

    #[test]
    fn mask_text_empty() {
        assert_eq!(mask_text(""), "");
    }

    // -----------------------------------------------------------------------
    // Mixed event types
    // -----------------------------------------------------------------------

    #[test]
    fn query_includes_lifecycle_events() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "hello", RecorderRedactionLevel::None),
            make_lifecycle_event(1, 1, 200),
            make_egress_event(1, 2, 300, "output", RecorderRedactionLevel::None),
        ]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        assert_eq!(resp.events.len(), 3);
        assert_eq!(resp.events[0].event_kind, QueryEventKind::IngressText);
        assert_eq!(resp.events[1].event_kind, QueryEventKind::LifecycleMarker);
        assert_eq!(resp.events[2].event_kind, QueryEventKind::EgressOutput);

        // Lifecycle events have T1 sensitivity.
        assert_eq!(resp.events[1].sensitivity, SensitivityTier::T1Standard);
    }

    #[test]
    fn text_search_skips_non_text_events() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "hello world", RecorderRedactionLevel::None),
            make_lifecycle_event(1, 1, 200),
        ]);

        let req = RecorderQueryRequest::text_search("hello");
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        // Only the text event matches.
        assert_eq!(resp.events.len(), 1);
        assert_eq!(resp.events[0].event_kind, QueryEventKind::IngressText);
    }

    // -----------------------------------------------------------------------
    // Stats aggregator
    // -----------------------------------------------------------------------

    #[test]
    fn stats_aggregator_tracks_queries() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello",
            RecorderRedactionLevel::None,
        )]);

        let mut agg = QueryStatsAggregator::new();
        let actor = human_actor();
        let req = RecorderQueryRequest::for_panes(vec![1]);

        let resp = exec.execute(&actor, &req, now()).unwrap();
        agg.record_success(&actor, &resp);

        assert_eq!(agg.total_queries, 1);
        assert_eq!(agg.total_results, 1);
        assert_eq!(*agg.by_actor.get("user-1").unwrap(), 1);
    }

    #[test]
    fn stats_aggregator_tracks_denied() {
        let mut agg = QueryStatsAggregator::new();
        let actor = robot_actor();
        agg.record_denied(&actor);

        assert_eq!(agg.total_queries, 1);
        assert_eq!(agg.total_denied, 1);
    }

    // -----------------------------------------------------------------------
    // Privileged query auditing
    // -----------------------------------------------------------------------

    #[test]
    fn privileged_query_type_in_audit() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "secret stuff",
            RecorderRedactionLevel::None,
        )]);

        let actor = human_actor();
        exec.grant_elevation(
            actor.clone(),
            AccessTier::A3PrivilegedRaw,
            "incident".to_string(),
            now(),
            60_000,
        );

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let _ = exec.execute(&actor, &req, now());

        let entries = exec.audit_log().entries();
        // Grant + query = 2 entries.
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[1].event_type,
            AuditEventType::RecorderQueryPrivileged
        );
    }

    // -----------------------------------------------------------------------
    // Query response serialization
    // -----------------------------------------------------------------------

    #[test]
    fn query_response_serializable() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        let json = serde_json::to_string(&resp).unwrap();
        let decoded: RecorderQueryResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.events.len(), 1);
        assert_eq!(decoded.total_count, 1);
    }

    // -----------------------------------------------------------------------
    // Edge cases
    // -----------------------------------------------------------------------

    #[test]
    fn empty_store_returns_empty_results() {
        let exec = test_executor(vec![]);

        let req = RecorderQueryRequest::default();
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        assert_eq!(resp.events.len(), 0);
        assert_eq!(resp.total_count, 0);
        assert!(!resp.has_more);
    }

    #[test]
    fn pagination_overflow_safe_with_extreme_offset() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "hello",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1])
            .with_limit(8)
            .with_offset(usize::MAX);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert!(resp.events.is_empty());
        assert_eq!(resp.total_count, 1);
        assert!(!resp.has_more);
    }

    #[test]
    fn query_request_builder_chain() {
        let req = RecorderQueryRequest::text_search("error")
            .with_panes(vec![1, 2, 3])
            .with_time_range(1000, 2000)
            .with_limit(50)
            .with_offset(10)
            .with_text(true);

        assert_eq!(req.text_pattern.as_deref(), Some("error"));
        assert_eq!(req.pane_ids, vec![1, 2, 3]);
        assert_eq!(req.time_range.unwrap().start_ms, 1000);
        assert_eq!(req.limit, 50);
        assert_eq!(req.offset, 10);
        assert!(req.include_text);
    }

    #[test]
    fn elevation_grant_validity() {
        let grant = ElevationGrant {
            actor: robot_actor(),
            tier: AccessTier::A3PrivilegedRaw,
            justification: "test".into(),
            granted_at_ms: 1000,
            ttl_ms: 500,
        };

        assert!(grant.is_valid_at(1000));
        assert!(grant.is_valid_at(1499));
        assert!(!grant.is_valid_at(1500));
        assert!(!grant.is_valid_at(2000));
    }

    #[test]
    fn elevation_grant_overflow_safety() {
        let grant = ElevationGrant {
            actor: robot_actor(),
            tier: AccessTier::A2FullQuery,
            justification: "test".into(),
            granted_at_ms: u64::MAX - 10,
            ttl_ms: 100,
        };
        // saturating_add should handle overflow gracefully.
        assert!(grant.is_valid_at(u64::MAX - 5));
    }

    #[test]
    fn workflow_actor_gets_a2_by_default() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "a", RecorderRedactionLevel::None),
            make_event(2, 1, 200, "b", RecorderRedactionLevel::None),
        ]);

        // Workflow has A2 default — cross-pane should work.
        let req = RecorderQueryRequest::for_panes(vec![1, 2]);
        let resp = exec.execute(&workflow_actor(), &req, now()).unwrap();
        assert_eq!(resp.events.len(), 2);
        assert_eq!(resp.effective_tier, AccessTier::A2FullQuery);
    }

    // -----------------------------------------------------------------------
    // Audit scope contains query context
    // -----------------------------------------------------------------------

    #[test]
    fn audit_scope_records_query_context() {
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "data",
            RecorderRedactionLevel::None,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1, 2]).with_time_range(100, 200);
        let _ = exec.execute(&human_actor(), &req, now());

        let entries = exec.audit_log().entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].scope.pane_ids, vec![1, 2]);
        assert_eq!(entries[0].scope.time_range, Some((100, 200)));
        assert_eq!(entries[0].scope.result_count, Some(1));
    }

    // -----------------------------------------------------------------------
    // Redaction at different tiers for T3 data
    // -----------------------------------------------------------------------

    #[test]
    fn a1_masks_t3_data() {
        // Simulate T3 by using unredacted data that classify_event_sensitivity
        // will treat as T1 (since we don't have unredacted_capture=true).
        // For the test, use Partial redaction which classifies as T2.
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "super secret content",
            RecorderRedactionLevel::Partial,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&robot_actor(), &req, now()).unwrap();

        assert!(resp.events[0].redacted);
        assert_ne!(resp.events[0].text.as_deref(), Some("super secret content"));
    }

    #[test]
    fn a2_sees_t2_but_not_t3() {
        // A2 (human) can see T2 (Partial) but T3 would be masked.
        // Since classify_event_sensitivity uses redaction=Partial → T2, human sees it.
        let exec = test_executor(vec![make_event(
            1,
            0,
            100,
            "partially redacted",
            RecorderRedactionLevel::Partial,
        )]);

        let req = RecorderQueryRequest::for_panes(vec![1]);
        let resp = exec.execute(&human_actor(), &req, now()).unwrap();

        // Human (A2) sees T2 content.
        assert_eq!(resp.events[0].text.as_deref(), Some("partially redacted"));
        assert!(!resp.events[0].redacted);
    }

    // -----------------------------------------------------------------------
    // Multiple actors, multiple queries
    // -----------------------------------------------------------------------

    #[test]
    fn multiple_actors_see_different_views() {
        let exec = test_executor(vec![
            make_event(1, 0, 100, "normal output", RecorderRedactionLevel::None),
            make_event(
                1,
                1,
                200,
                "sensitive: password=hunter2",
                RecorderRedactionLevel::Partial,
            ),
        ]);

        let req = RecorderQueryRequest::for_panes(vec![1]);

        // Human (A2): sees both clearly.
        let human_resp = exec.execute(&human_actor(), &req, now()).unwrap();
        assert_eq!(human_resp.events[0].text.as_deref(), Some("normal output"));
        assert_eq!(
            human_resp.events[1].text.as_deref(),
            Some("sensitive: password=hunter2")
        );
        assert!(!human_resp.redaction_applied);

        // Robot (A1): sees T1, masked T2.
        let robot_resp = exec.execute(&robot_actor(), &req, now()).unwrap();
        assert_eq!(robot_resp.events[0].text.as_deref(), Some("normal output"));
        assert!(robot_resp.events[1].redacted);
        assert_ne!(
            robot_resp.events[1].text.as_deref(),
            Some("sensitive: password=hunter2")
        );
        assert!(robot_resp.redaction_applied);
    }

    // -----------------------------------------------------------------------
    // Query error display
    // -----------------------------------------------------------------------

    #[test]
    fn query_error_display() {
        let err = QueryError::AccessDenied {
            actor_tier: AccessTier::A1RedactedQuery,
            required_tier: AccessTier::A3PrivilegedRaw,
        };
        let msg = err.to_string();
        assert!(msg.contains("access denied"));
        assert!(msg.contains("A1"));
        assert!(msg.contains("A3"));
    }

    #[test]
    fn query_error_elevation_display() {
        let err = QueryError::ElevationRequired {
            required_tier: AccessTier::A2FullQuery,
            current_tier: AccessTier::A1RedactedQuery,
        };
        let msg = err.to_string();
        assert!(msg.contains("elevation required"));
    }

    // =========================================================================
    // Batch: DarkBadger wa-1u90p.7.1 — trait impls and edge cases
    // =========================================================================

    // -- RecorderQueryRequest --

    #[test]
    fn recorder_query_request_debug() {
        let req = RecorderQueryRequest::default();
        let dbg = format!("{:?}", req);
        assert!(dbg.contains("RecorderQueryRequest"));
    }

    #[test]
    fn recorder_query_request_clone_independence() {
        let req = RecorderQueryRequest::text_search("hello");
        let mut cloned = req.clone();
        cloned.text_pattern = Some("world".to_string());
        assert_eq!(req.text_pattern.as_deref(), Some("hello"));
    }

    #[test]
    fn recorder_query_request_serde_roundtrip() {
        let req = RecorderQueryRequest::in_range(100, 500)
            .with_panes(vec![1, 2])
            .with_limit(50)
            .with_offset(10);
        let json = serde_json::to_string(&req).unwrap();
        let parsed: RecorderQueryRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.limit, 50);
        assert_eq!(parsed.offset, 10);
        assert_eq!(parsed.pane_ids, vec![1, 2]);
    }

    #[test]
    fn recorder_query_request_default_values() {
        let req = RecorderQueryRequest::default();
        assert!(req.time_range.is_none());
        assert_eq!(req.pane_ids, [] as [u64; 0]);
        assert_eq!(
            req.sources,
            [] as [frankenterm_core_replay_types::recorder_metadata::RecorderEventSource; 0]
        );
        assert!(req.text_pattern.is_none());
        assert_eq!(req.limit, 100);
        assert_eq!(req.offset, 0);
        assert!(req.include_text);
        assert!(req.min_sensitivity.is_none());
        assert!(req.max_sensitivity.is_none());
    }

    #[test]
    fn recorder_query_request_required_tier_no_filters() {
        let req = RecorderQueryRequest::default();
        // Single pane, no text pattern, include_text=true → A1
        assert_eq!(req.required_tier(), AccessTier::A1RedactedQuery);
    }

    // -- TimeRange --

    #[test]
    fn time_range_debug_clone_copy() {
        let tr = TimeRange {
            start_ms: 100,
            end_ms: 200,
        };
        let dbg = format!("{:?}", tr);
        assert!(dbg.contains("TimeRange"));
        let cloned = tr;
        let copied = tr;
        assert_eq!(cloned.start_ms, copied.start_ms);
    }

    #[test]
    fn time_range_serde_roundtrip() {
        let tr = TimeRange {
            start_ms: 1000,
            end_ms: 9999,
        };
        let json = serde_json::to_string(&tr).unwrap();
        let parsed: TimeRange = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.start_ms, 1000);
        assert_eq!(parsed.end_ms, 9999);
    }

    #[test]
    fn time_range_contains_single_point() {
        let tr = TimeRange {
            start_ms: 100,
            end_ms: 100,
        };
        assert!(tr.contains(100));
        assert!(!tr.contains(99));
        assert!(!tr.contains(101));
    }

    #[test]
    fn time_range_contains_zero_range() {
        let tr = TimeRange {
            start_ms: 0,
            end_ms: 0,
        };
        assert!(tr.contains(0));
        assert!(!tr.contains(1));
    }

    // -- QueryEventKind --

    #[test]
    fn query_event_kind_debug_clone_copy() {
        let kind = QueryEventKind::IngressText;
        let dbg = format!("{:?}", kind);
        assert!(dbg.contains("IngressText"));
        let cloned = kind;
        let copied = kind;
        assert_eq!(cloned, copied);
    }

    #[test]
    fn query_event_kind_eq_all_variants() {
        assert_eq!(QueryEventKind::IngressText, QueryEventKind::IngressText);
        assert_eq!(QueryEventKind::EgressOutput, QueryEventKind::EgressOutput);
        assert_eq!(QueryEventKind::ControlMarker, QueryEventKind::ControlMarker);
        assert_eq!(
            QueryEventKind::LifecycleMarker,
            QueryEventKind::LifecycleMarker
        );
        assert_ne!(QueryEventKind::IngressText, QueryEventKind::EgressOutput);
    }

    #[test]
    fn query_event_kind_hash() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(QueryEventKind::IngressText);
        set.insert(QueryEventKind::EgressOutput);
        set.insert(QueryEventKind::ControlMarker);
        set.insert(QueryEventKind::LifecycleMarker);
        assert_eq!(set.len(), 4);
        // Duplicate insert should not increase count
        set.insert(QueryEventKind::IngressText);
        assert_eq!(set.len(), 4);
    }

    #[test]
    fn query_event_kind_serde_snake_case() {
        let json = serde_json::to_string(&QueryEventKind::IngressText).unwrap();
        assert_eq!(json, "\"ingress_text\"");
        let json = serde_json::to_string(&QueryEventKind::EgressOutput).unwrap();
        assert_eq!(json, "\"egress_output\"");
        let json = serde_json::to_string(&QueryEventKind::ControlMarker).unwrap();
        assert_eq!(json, "\"control_marker\"");
        let json = serde_json::to_string(&QueryEventKind::LifecycleMarker).unwrap();
        assert_eq!(json, "\"lifecycle_marker\"");
        // Roundtrip
        let parsed: QueryEventKind = serde_json::from_str("\"ingress_text\"").unwrap();
        assert_eq!(parsed, QueryEventKind::IngressText);
    }

    // -- QueryStats --

    #[test]
    fn query_stats_debug_clone_default() {
        let stats = QueryStats::default();
        let dbg = format!("{:?}", stats);
        assert!(dbg.contains("QueryStats"));
        let cloned = stats.clone();
        assert_eq!(cloned.events_scanned, 0);
        assert_eq!(cloned.events_matched, 0);
        assert_eq!(cloned.events_redacted, 0);
        assert_eq!(cloned.events_excluded, 0);
    }

    #[test]
    fn query_stats_serde_duration_skipped() {
        let stats = QueryStats {
            events_scanned: 100,
            events_matched: 50,
            events_redacted: 5,
            events_excluded: 3,
            duration: Duration::from_millis(42),
        };
        let json = serde_json::to_string(&stats).unwrap();
        // duration should be skipped
        assert!(!json.contains("duration"));
        let parsed: QueryStats = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.events_scanned, 100);
        assert_eq!(parsed.duration, Duration::ZERO);
    }

    // -- QueryPlan --

    #[test]
    fn query_plan_debug_clone() {
        let plan = QueryPlan {
            required_tier: AccessTier::A1RedactedQuery,
            actor_tier: AccessTier::A2FullQuery,
            can_execute: true,
            elevation_needed: false,
            estimated_scan_count: 42,
            sensitivity_tiers_accessed: vec![SensitivityTier::T1Standard],
            explanation: "test plan".to_string(),
        };
        let dbg = format!("{:?}", plan);
        assert!(dbg.contains("QueryPlan"));
        let cloned = plan.clone();
        assert!(cloned.can_execute);
        assert_eq!(cloned.estimated_scan_count, 42);
    }

    #[test]
    fn query_plan_serde_roundtrip() {
        let plan = QueryPlan {
            required_tier: AccessTier::A2FullQuery,
            actor_tier: AccessTier::A1RedactedQuery,
            can_execute: false,
            elevation_needed: true,
            estimated_scan_count: 1000,
            sensitivity_tiers_accessed: vec![
                SensitivityTier::T1Standard,
                SensitivityTier::T2Sensitive,
            ],
            explanation: "needs elevation".to_string(),
        };
        let json = serde_json::to_string(&plan).unwrap();
        let parsed: QueryPlan = serde_json::from_str(&json).unwrap();
        assert!(!parsed.can_execute);
        assert!(parsed.elevation_needed);
    }

    // -- ElevationGrant --

    #[test]
    fn elevation_grant_debug_clone() {
        let grant = ElevationGrant {
            actor: human_actor(),
            tier: AccessTier::A3PrivilegedRaw,
            justification: "investigating incident".to_string(),
            granted_at_ms: 1000,
            ttl_ms: 60_000,
        };
        let dbg = format!("{:?}", grant);
        assert!(dbg.contains("ElevationGrant"));
        let cloned = grant.clone();
        assert_eq!(cloned.ttl_ms, 60_000);
    }

    #[test]
    fn elevation_grant_is_valid_at_boundary() {
        let grant = ElevationGrant {
            actor: human_actor(),
            tier: AccessTier::A3PrivilegedRaw,
            justification: "test".to_string(),
            granted_at_ms: 1000,
            ttl_ms: 500,
        };
        // Valid at start
        assert!(grant.is_valid_at(1000));
        // Valid just before expiry
        assert!(grant.is_valid_at(1499));
        // Invalid at expiry
        assert!(!grant.is_valid_at(1500));
        // Invalid after expiry
        assert!(!grant.is_valid_at(2000));
    }

    #[test]
    fn elevation_grant_is_valid_at_zero_ttl() {
        let grant = ElevationGrant {
            actor: human_actor(),
            tier: AccessTier::A2FullQuery,
            justification: "instant".to_string(),
            granted_at_ms: 1000,
            ttl_ms: 0,
        };
        // Zero TTL: invalid at grant time
        assert!(!grant.is_valid_at(1000));
    }

    // -- QueryError --

    #[test]
    fn query_error_debug_clone() {
        let err = QueryError::Internal("oops".to_string());
        let dbg = format!("{:?}", err);
        assert!(dbg.contains("Internal"));
        let cloned = err.clone();
        assert_eq!(cloned, err);
    }

    #[test]
    fn query_error_partial_eq() {
        let a = QueryError::InvalidRequest("bad".to_string());
        let b = QueryError::InvalidRequest("bad".to_string());
        let c = QueryError::InvalidRequest("other".to_string());
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn query_error_display_invalid_request() {
        let err = QueryError::InvalidRequest("missing field".to_string());
        let msg = err.to_string();
        assert!(msg.contains("invalid query"));
        assert!(msg.contains("missing field"));
    }

    #[test]
    fn query_error_display_internal() {
        let err = QueryError::Internal("db timeout".to_string());
        let msg = err.to_string();
        assert!(msg.contains("internal query error"));
        assert!(msg.contains("db timeout"));
    }

    #[test]
    fn query_error_is_std_error() {
        let err = QueryError::Internal("test".to_string());
        let _: &dyn std::error::Error = &err;
    }

    // -- EventFilter --

    #[test]
    fn event_filter_debug_clone_default() {
        let filter = EventFilter::default();
        let dbg = format!("{:?}", filter);
        assert!(dbg.contains("EventFilter"));
        let cloned = filter.clone();
        assert!(cloned.time_range.is_none());
        assert_eq!(cloned.pane_ids, [] as [u64; 0]);
        assert_eq!(
            cloned.sources,
            [] as [frankenterm_core_replay_types::recorder_metadata::RecorderEventSource; 0]
        );
        assert!(cloned.text_pattern.is_none());
    }

    // -- InMemoryEventStore --

    #[test]
    fn in_memory_event_store_default() {
        let store = InMemoryEventStore::default();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
    }

    // -- QueryStatsAggregator --

    #[test]
    fn query_stats_aggregator_debug_clone_default() {
        let agg = QueryStatsAggregator::default();
        let dbg = format!("{:?}", agg);
        assert!(dbg.contains("QueryStatsAggregator"));
        let cloned = agg.clone();
        assert_eq!(cloned.total_queries, 0);
        assert_eq!(cloned.total_results, 0);
        assert_eq!(cloned.total_redacted, 0);
        assert_eq!(cloned.total_denied, 0);
    }

    #[test]
    fn query_stats_aggregator_new_is_default() {
        let a = QueryStatsAggregator::new();
        let b = QueryStatsAggregator::default();
        assert_eq!(a.total_queries, b.total_queries);
        assert_eq!(a.total_denied, b.total_denied);
    }

    // -- mask_text edge cases --

    #[test]
    fn mask_text_len_nine_boundary() {
        // 9 chars: should show first 2 + mask 5 + last 2
        let masked = mask_text("123456789");
        assert_eq!(masked, "12*****89");
    }

    #[test]
    fn mask_text_len_eight_all_masked() {
        // 8 chars: all masked
        let masked = mask_text("12345678");
        assert_eq!(masked, "********");
    }

    #[test]
    fn mask_text_single_char() {
        let masked = mask_text("x");
        assert_eq!(masked, "*");
    }
}
