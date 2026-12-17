//! Injected OS journal, policy, and clock ports for portable `ft robot` execution.
//!
//! Zero host session discovery, zero ambient SQLite databases, and zero wall-clock
//! reads (`SystemTime::now`) are permitted anywhere inside `frankenterm-robot-contracts`.

use crate::envelope::PaneStateData;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Errors raised by caller-supplied ports.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PortError {
    #[error("pane {0} not found in journal")]
    PaneNotFound(u64),
    #[error("journal storage error: {0}")]
    Storage(String),
}

/// Deterministic clock port injected by the embedding OS or test harness.
pub trait ClockPort: Send + Sync {
    /// Current logical epoch timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Advance the logical clock by `delta_ms` and return the new timestamp.
    fn advance_ms(&self, delta_ms: u64) -> u64;
}

/// Lock-free deterministic virtual clock for reproducible replay and wait boundaries.
#[derive(Debug)]
pub struct DeterministicClock {
    now_ms: AtomicU64,
}

impl DeterministicClock {
    #[must_use]
    pub const fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(initial_ms),
        }
    }

    pub fn set_ms(&self, value_ms: u64) {
        self.now_ms.store(value_ms, Ordering::Release);
    }
}

impl ClockPort for DeterministicClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn advance_ms(&self, delta_ms: u64) -> u64 {
        let prev = self.now_ms.fetch_add(delta_ms, Ordering::AcqRel);
        prev.saturating_add(delta_ms)
    }
}

/// Sensitivity tier attached to each journal record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityTier {
    T1Standard,
    T2Sensitive,
    T3Restricted,
}

/// Caller identity supplied to the OS policy port on every robot operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub principal: String,
    pub actor_kind: String,
}

impl CallerIdentity {
    #[must_use]
    pub fn robot(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            actor_kind: "robot".to_owned(),
        }
    }
}

/// Authorization & redaction decision returned by [`PolicyPort`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow {
        max_sensitivity: SensitivityTier,
        redact_output: bool,
    },
    RequireApproval {
        reason: String,
    },
    Deny {
        reason: String,
    },
}

/// Caller-supplied authorization and redaction policy port.
pub trait PolicyPort: Send + Sync {
    fn evaluate_state(&self, caller: &CallerIdentity) -> PolicyDecision;
    fn evaluate_read(&self, caller: &CallerIdentity, pane_id: u64) -> PolicyDecision;
    fn evaluate_wait(&self, caller: &CallerIdentity, pane_id: u64) -> PolicyDecision;
    fn evaluate_send(&self, caller: &CallerIdentity, pane_id: u64, text: &str) -> PolicyDecision;
}

/// Dynamic policy configuration that supports live mid-transcript policy changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicySnapshot {
    pub allowed_panes: Option<BTreeSet<u64>>,
    pub max_sensitivity: SensitivityTier,
    pub redact_output: bool,
    pub allow_send: bool,
    pub require_send_approval: bool,
    pub denied_reason: Option<String>,
}

impl Default for PolicySnapshot {
    fn default() -> Self {
        Self {
            allowed_panes: None,
            max_sensitivity: SensitivityTier::T1Standard,
            redact_output: true,
            allow_send: true,
            require_send_approval: false,
            denied_reason: None,
        }
    }
}

/// Thread-safe mutable policy port supporting mid-transcript policy updates.
#[derive(Debug)]
pub struct DynamicPolicyPort {
    state: Mutex<PolicySnapshot>,
}

impl DynamicPolicyPort {
    #[must_use]
    pub fn new(snapshot: PolicySnapshot) -> Self {
        Self {
            state: Mutex::new(snapshot),
        }
    }

    pub fn update(&self, next: PolicySnapshot) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = next;
        }
    }

    fn check_pane_access(&self, pane_id: u64) -> PolicyDecision {
        let Ok(guard) = self.state.lock() else {
            return PolicyDecision::Deny {
                reason: "policy store unavailable".to_owned(),
            };
        };
        if let Some(reason) = &guard.denied_reason {
            return PolicyDecision::Deny {
                reason: reason.clone(),
            };
        }
        if let Some(allowed) = &guard.allowed_panes
            && !allowed.contains(&pane_id)
        {
            return PolicyDecision::Deny {
                reason: format!("pane {pane_id} is outside caller policy scope"),
            };
        }
        PolicyDecision::Allow {
            max_sensitivity: guard.max_sensitivity,
            redact_output: guard.redact_output,
        }
    }
}

impl PolicyPort for DynamicPolicyPort {
    fn evaluate_state(&self, _caller: &CallerIdentity) -> PolicyDecision {
        let Ok(guard) = self.state.lock() else {
            return PolicyDecision::Deny {
                reason: "policy store unavailable".to_owned(),
            };
        };
        if let Some(reason) = &guard.denied_reason {
            return PolicyDecision::Deny {
                reason: reason.clone(),
            };
        }
        PolicyDecision::Allow {
            max_sensitivity: guard.max_sensitivity,
            redact_output: guard.redact_output,
        }
    }

    fn evaluate_read(&self, _caller: &CallerIdentity, pane_id: u64) -> PolicyDecision {
        self.check_pane_access(pane_id)
    }

    fn evaluate_wait(&self, _caller: &CallerIdentity, pane_id: u64) -> PolicyDecision {
        self.check_pane_access(pane_id)
    }

    fn evaluate_send(&self, _caller: &CallerIdentity, pane_id: u64, _text: &str) -> PolicyDecision {
        let base = self.check_pane_access(pane_id);
        if !matches!(base, PolicyDecision::Allow { .. }) {
            return base;
        }
        let Ok(guard) = self.state.lock() else {
            return PolicyDecision::Deny {
                reason: "policy store unavailable".to_owned(),
            };
        };
        if !guard.allow_send {
            return PolicyDecision::Deny {
                reason: "send denied by caller policy".to_owned(),
            };
        }
        if guard.require_send_approval {
            return PolicyDecision::RequireApproval {
                reason: "send requires operator approval under active policy".to_owned(),
            };
        }
        base
    }
}

/// One ordered journal event owned by the embedding OS journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    pub ordinal: u64,
    pub event_id: String,
    pub pane_id: u64,
    pub sequence: u64,
    pub occurred_at_ms: u64,
    /// Earliest logical clock timestamp at which this output becomes observable.
    pub visible_at_ms: u64,
    pub sensitivity: SensitivityTier,
    /// When `true`, the record is explicitly hidden (e.g., private/suppressed
    /// stream) and must neither satisfy a wait predicate nor appear in errors.
    pub hidden: bool,
    pub text: String,
}

/// Pane metadata stored in the caller-supplied journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneDescriptor {
    pub pane_id: u64,
    pub pane_uuid: Option<String>,
    pub tab_id: u64,
    pub window_id: u64,
    pub domain: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub observed: bool,
    pub ignore_reason: Option<String>,
}

impl PaneDescriptor {
    #[must_use]
    pub fn to_pane_state(&self, last_activity: Option<u64>) -> PaneStateData {
        PaneStateData {
            pane_id: self.pane_id,
            pane_uuid: self.pane_uuid.clone(),
            tab_id: self.tab_id,
            window_id: self.window_id,
            domain: self.domain.clone(),
            title: self.title.clone(),
            cwd: self.cwd.clone(),
            observed: self.observed,
            ignore_reason: self.ignore_reason.clone(),
            last_activity,
        }
    }
}

/// Caller-supplied journal port owning panes, ordered event streams, and cursors.
pub trait JournalPort: Send + Sync {
    fn upsert_pane(&self, pane: PaneDescriptor) -> Result<(), PortError>;
    fn list_panes(&self) -> Result<Vec<PaneDescriptor>, PortError>;
    fn get_pane(&self, pane_id: u64) -> Result<Option<PaneDescriptor>, PortError>;
    fn append_record(&self, record: JournalRecord) -> Result<u64, PortError>;
    /// Return ordered records for `pane_id` whose `visible_at_ms <= as_of_ms`.
    fn read_pane_records_as_of(
        &self,
        pane_id: u64,
        as_of_ms: u64,
    ) -> Result<Vec<JournalRecord>, PortError>;
    /// Return ordered records across all panes whose `visible_at_ms <= as_of_ms`.
    fn read_all_records_as_of(&self, as_of_ms: u64) -> Result<Vec<JournalRecord>, PortError>;
    fn read_cursor(&self, consumer_id: &str) -> Result<Option<u64>, PortError>;
    fn commit_cursor(&self, consumer_id: &str, ordinal: u64, now_ms: u64) -> Result<(), PortError>;
}

/// In-memory [`JournalPort`] implementation for pure-library embedding and deterministic replay.
#[derive(Debug, Default)]
pub struct MemoryJournal {
    inner: Mutex<MemoryJournalState>,
}

#[derive(Debug, Default)]
struct MemoryJournalState {
    panes: BTreeMap<u64, PaneDescriptor>,
    records: Vec<JournalRecord>,
    cursors: BTreeMap<String, u64>,
}

impl MemoryJournal {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl JournalPort for MemoryJournal {
    fn upsert_pane(&self, pane: PaneDescriptor) -> Result<(), PortError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        guard.panes.insert(pane.pane_id, pane);
        Ok(())
    }

    fn list_panes(&self) -> Result<Vec<PaneDescriptor>, PortError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        Ok(guard.panes.values().cloned().collect())
    }

    fn get_pane(&self, pane_id: u64) -> Result<Option<PaneDescriptor>, PortError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        Ok(guard.panes.get(&pane_id).cloned())
    }

    fn append_record(&self, mut record: JournalRecord) -> Result<u64, PortError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        if let Some(existing) = guard.records.iter().find(|r| r.event_id == record.event_id) {
            return Ok(existing.ordinal);
        }
        let ordinal = guard.records.len() as u64;
        record.ordinal = ordinal;
        guard.records.push(record);
        Ok(ordinal)
    }

    fn read_pane_records_as_of(
        &self,
        pane_id: u64,
        as_of_ms: u64,
    ) -> Result<Vec<JournalRecord>, PortError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        Ok(guard
            .records
            .iter()
            .filter(|r| r.pane_id == pane_id && r.visible_at_ms <= as_of_ms)
            .cloned()
            .collect())
    }

    fn read_all_records_as_of(&self, as_of_ms: u64) -> Result<Vec<JournalRecord>, PortError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        Ok(guard
            .records
            .iter()
            .filter(|r| r.visible_at_ms <= as_of_ms)
            .cloned()
            .collect())
    }

    fn read_cursor(&self, consumer_id: &str) -> Result<Option<u64>, PortError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        Ok(guard.cursors.get(consumer_id).copied())
    }

    fn commit_cursor(
        &self,
        consumer_id: &str,
        ordinal: u64,
        _now_ms: u64,
    ) -> Result<(), PortError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| PortError::Storage("memory journal lock poisoned".to_owned()))?;
        if let Some(&prev) = guard.cursors.get(consumer_id)
            && ordinal < prev
        {
            return Err(PortError::Storage(format!(
                "cursor regression for '{consumer_id}': {ordinal} < {prev}"
            )));
        }
        guard.cursors.insert(consumer_id.to_owned(), ordinal);
        Ok(())
    }
}

/// Persistent [`JournalPort`] backed by pure-Rust `frankenterm-frankensqlite`
/// (`fsqlite = "=0.5.1"`, single `asupersync = "=0.6.2"` closure, zero bundled C SQLite).
#[cfg(feature = "frankensqlite-journal")]
#[derive(Debug, Clone)]
pub struct FrankenSqliteJournal {
    store: frankenterm_frankensqlite::FrankenSqliteRecorderStore,
}

#[cfg(feature = "frankensqlite-journal")]
impl FrankenSqliteJournal {
    /// Open or create a persistent FrankenSQLite journal at `db_path`.
    pub fn open(db_path: &std::path::Path) -> Result<Self, PortError> {
        let store = frankenterm_frankensqlite::FrankenSqliteRecorderStore::open(
            db_path,
            &frankenterm_frankensqlite::FsqlOpenConfig::default(),
        )
        .map_err(|err| PortError::Storage(err.to_string()))?;
        store
            .engine()
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS robot_contract_panes (
                    pane_id INTEGER PRIMARY KEY,
                    descriptor_json TEXT NOT NULL
                );",
            )
            .map_err(|err| PortError::Storage(err.to_string()))?;
        Ok(Self { store })
    }

    #[must_use]
    pub const fn store(&self) -> &frankenterm_frankensqlite::FrankenSqliteRecorderStore {
        &self.store
    }
}

#[cfg(feature = "frankensqlite-journal")]
impl JournalPort for FrankenSqliteJournal {
    fn upsert_pane(&self, pane: PaneDescriptor) -> Result<(), PortError> {
        let json =
            serde_json::to_string(&pane).map_err(|err| PortError::Storage(err.to_string()))?;
        let pane_i64 = i64::try_from(pane.pane_id)
            .map_err(|_| PortError::Storage("pane_id exceeds i64::MAX".to_owned()))?;
        self.store
            .engine()
            .execute_params(
                "INSERT INTO robot_contract_panes (pane_id, descriptor_json)
                 VALUES (?1, ?2)
                 ON CONFLICT(pane_id) DO UPDATE SET descriptor_json = excluded.descriptor_json",
                &[
                    frankenterm_frankensqlite::FsqlCell::Integer(pane_i64),
                    frankenterm_frankensqlite::FsqlCell::Text(json),
                ],
            )
            .map_err(|err| PortError::Storage(err.to_string()))?;
        Ok(())
    }

    fn list_panes(&self) -> Result<Vec<PaneDescriptor>, PortError> {
        let rows = self
            .store
            .engine()
            .query_map_cells(
                "SELECT descriptor_json FROM robot_contract_panes ORDER BY pane_id ASC",
                &[],
            )
            .map_err(|err| PortError::Storage(err.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let json = row
                .first()
                .and_then(frankenterm_frankensqlite::FsqlCell::as_str)
                .ok_or_else(|| PortError::Storage("non-text pane descriptor".to_owned()))?;
            let desc: PaneDescriptor =
                serde_json::from_str(json).map_err(|err| PortError::Storage(err.to_string()))?;
            out.push(desc);
        }
        Ok(out)
    }

    fn get_pane(&self, pane_id: u64) -> Result<Option<PaneDescriptor>, PortError> {
        let pane_i64 = i64::try_from(pane_id)
            .map_err(|_| PortError::Storage("pane_id exceeds i64::MAX".to_owned()))?;
        let row = self
            .store
            .engine()
            .query_row_cells(
                "SELECT descriptor_json FROM robot_contract_panes WHERE pane_id = ?1",
                &[frankenterm_frankensqlite::FsqlCell::Integer(pane_i64)],
            )
            .map_err(|err| PortError::Storage(err.to_string()))?;
        match row {
            Some(cells) => {
                let json = cells
                    .first()
                    .and_then(frankenterm_frankensqlite::FsqlCell::as_str)
                    .ok_or_else(|| PortError::Storage("non-text pane descriptor".to_owned()))?;
                let desc: PaneDescriptor = serde_json::from_str(json)
                    .map_err(|err| PortError::Storage(err.to_string()))?;
                Ok(Some(desc))
            }
            None => Ok(None),
        }
    }

    fn append_record(&self, record: JournalRecord) -> Result<u64, PortError> {
        let payload_json =
            serde_json::to_string(&record).map_err(|err| PortError::Storage(err.to_string()))?;
        // Never index hidden record text into FTS5.
        let indexed_text = if record.hidden {
            String::new()
        } else {
            record.text.clone()
        };
        let batch_id = format!("ucr17:{}", record.event_id);
        let input = frankenterm_frankensqlite::RecorderEventInput {
            event_id: record.event_id,
            pane_id: record.pane_id,
            session_id: None,
            sequence: record.sequence,
            occurred_at_ms: record.occurred_at_ms,
            recorded_at_ms: record.visible_at_ms,
            raw_text: indexed_text,
            payload_json,
        };
        let receipt = self
            .store
            .append_batch(&batch_id, &[input], record.visible_at_ms)
            .map_err(|err| PortError::Storage(err.to_string()))?;
        Ok(receipt.last_offset.ordinal)
    }

    fn read_pane_records_as_of(
        &self,
        pane_id: u64,
        as_of_ms: u64,
    ) -> Result<Vec<JournalRecord>, PortError> {
        let all = self.read_all_records_as_of(as_of_ms)?;
        Ok(all.into_iter().filter(|r| r.pane_id == pane_id).collect())
    }

    fn read_all_records_as_of(&self, as_of_ms: u64) -> Result<Vec<JournalRecord>, PortError> {
        let rows = self
            .store
            .read_events_from(0, 100_000)
            .map_err(|err| PortError::Storage(err.to_string()))?;
        let mut out = Vec::new();
        for row in rows {
            let mut rec: JournalRecord = serde_json::from_str(&row.payload_json)
                .map_err(|err| PortError::Storage(err.to_string()))?;
            rec.ordinal = row.ordinal;
            if rec.visible_at_ms <= as_of_ms {
                out.push(rec);
            }
        }
        Ok(out)
    }

    fn read_cursor(&self, consumer_id: &str) -> Result<Option<u64>, PortError> {
        let cp = self
            .store
            .read_checkpoint(consumer_id)
            .map_err(|err| PortError::Storage(err.to_string()))?;
        Ok(cp.map(|c| c.offset.ordinal))
    }

    fn commit_cursor(&self, consumer_id: &str, ordinal: u64, now_ms: u64) -> Result<(), PortError> {
        self.store
            .commit_checkpoint(
                consumer_id,
                &frankenterm_frankensqlite::RecorderCursorOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal,
                },
                now_ms,
            )
            .map_err(|err| PortError::Storage(err.to_string()))
    }
}
