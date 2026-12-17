//! Live pure-Rust FrankenSQLite recorder storage and sequential event reader
//! (`Dicklesworthstone/frankenterm#164`).
//!
//! Backs [`crate::recorder_storage::RecorderStorage`] and
//! [`crate::recorder_storage::RecorderEventReader`] with
//! [`frankenterm_frankensqlite::FrankenSqliteRecorderStore`] (`fsqlite = "=0.5.1"`).
//! Refuses unavailable, corrupt-header, or full-storage databases fail-closed
//! without ever falling back to stubs, `rusqlite`, or in-memory state.

#![cfg(feature = "frankensqlite-recorder")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use frankenterm_frankensqlite::{
    CheckpointCommitStatus, FrankenSqliteEngine, FrankenSqliteRecorderStore, FsqlError,
    FsqlOpenConfig, FsqlRecoveryState, RecorderCursorOffset, RecorderEventInput, RecorderSearchHit,
};
use serde::{Deserialize, Serialize};

use crate::policy::Redactor;
use crate::recorder_storage::{
    AppendRequest, AppendResponse, CheckpointCommitOutcome, CheckpointConsumerId, CursorRecord,
    EventCursorError, FlushMode, FlushStats, RecorderBackendKind, RecorderCheckpoint,
    RecorderConsumerLag, RecorderEventCursor, RecorderEventReader, RecorderOffset, RecorderStorage,
    RecorderStorageError, RecorderStorageErrorClass, RecorderStorageHealth, RecorderStorageLag,
    RusqliteStorageConfig,
};
use crate::recording::{RecorderEvent, RecorderEventPayload, RecorderRedactionLevel};

/// Configuration for the live pure-Rust FrankenSQLite recorder backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FrankenSqliteStorageConfig {
    /// Path to the FrankenSQLite recorder database (`events.fsqlite3`).
    pub db_path: PathBuf,
    /// Maximum concurrent append calls admitted.
    pub queue_capacity: usize,
    /// Maximum events accepted in a single batch.
    pub max_batch_events: usize,
    /// Maximum serialized payload bytes accepted in a single batch.
    pub max_batch_bytes: usize,
    /// Maximum idempotency entries retained.
    pub max_idempotency_entries: usize,
    /// Optional hard on-disk storage ceiling in bytes (enforced fail-closed).
    pub max_db_bytes: Option<u64>,
}

impl Default for FrankenSqliteStorageConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from(".ft/recorder-log/events.fsqlite3"),
            queue_capacity: 1024,
            max_batch_events: 256,
            max_batch_bytes: 256 * 1024,
            max_idempotency_entries: 4096,
            max_db_bytes: None,
        }
    }
}

impl FrankenSqliteStorageConfig {
    /// Derive a sibling FrankenSQLite recorder config from a [`RusqliteStorageConfig`].
    #[must_use]
    pub fn from_rusqlite_sibling(rusqlite: &RusqliteStorageConfig) -> Self {
        let db_path = if rusqlite
            .db_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("fsqlite3"))
        {
            rusqlite.db_path.clone()
        } else if rusqlite
            .db_path
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|f| f == "events.sqlite3")
        {
            rusqlite.db_path.with_file_name("events.fsqlite3")
        } else {
            rusqlite.db_path.with_extension("fsqlite3")
        };
        Self {
            db_path,
            queue_capacity: rusqlite.queue_capacity,
            max_batch_events: rusqlite.max_batch_events,
            max_batch_bytes: rusqlite.max_batch_bytes,
            max_idempotency_entries: rusqlite.max_idempotency_entries,
            max_db_bytes: None,
        }
    }

    /// Validate configuration bounds for runtime safety.
    pub fn validate(&self) -> Result<(), RecorderStorageError> {
        if self.queue_capacity == 0 {
            return Err(RecorderStorageError::InvalidRequest {
                message: "queue_capacity must be >= 1".to_string(),
            });
        }
        if self.max_batch_events == 0 {
            return Err(RecorderStorageError::InvalidRequest {
                message: "max_batch_events must be >= 1".to_string(),
            });
        }
        if self.max_batch_bytes == 0 {
            return Err(RecorderStorageError::InvalidRequest {
                message: "max_batch_bytes must be >= 1".to_string(),
            });
        }
        if self.max_idempotency_entries == 0 {
            return Err(RecorderStorageError::InvalidRequest {
                message: "max_idempotency_entries must be >= 1".to_string(),
            });
        }
        Ok(())
    }

    fn to_open_config(&self, read_only: bool) -> FsqlOpenConfig {
        FsqlOpenConfig {
            read_only,
            wal_mode: !read_only,
            page_size_hint: None,
            busy_timeout_ms: 5_000,
            max_db_bytes: self.max_db_bytes,
        }
    }
}

fn to_recorder_offset(offset: RecorderCursorOffset) -> RecorderOffset {
    RecorderOffset {
        segment_id: offset.segment_id,
        byte_offset: offset.byte_offset,
        ordinal: offset.ordinal,
    }
}

fn to_fsql_offset(offset: &RecorderOffset) -> RecorderCursorOffset {
    RecorderCursorOffset {
        segment_id: offset.segment_id,
        byte_offset: offset.byte_offset,
        ordinal: offset.ordinal,
    }
}

fn map_fsql_storage_error(err: FsqlError) -> RecorderStorageError {
    match err {
        FsqlError::Unavailable(message) | FsqlError::Connect(message) => {
            RecorderStorageError::BackendUnavailable {
                backend: RecorderBackendKind::FrankenSqlite,
                message,
            }
        }
        FsqlError::IdempotencyConflict { batch_id } => {
            RecorderStorageError::IdempotencyConflict { batch_id }
        }
        FsqlError::CheckpointRegression {
            consumer_id,
            current_ordinal,
            attempted_ordinal,
        } => RecorderStorageError::CheckpointRegression {
            consumer: consumer_id,
            current_ordinal,
            attempted_ordinal,
        },
        FsqlError::MalformedData { ordinal, detail } => RecorderStorageError::CorruptRecord {
            offset: ordinal.unwrap_or(0),
            reason: detail,
        },
        FsqlError::StorageFull { detail, .. } => RecorderStorageError::Io(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            format!("frankensqlite storage full: {detail}"),
        )),
        other => RecorderStorageError::Sqlite(other.to_string()),
    }
}

fn extract_and_redact_event(event: &RecorderEvent, redactor: &Redactor) -> (RecorderEvent, String) {
    let mut scrubbed = event.clone();
    let raw_text = match &mut scrubbed.payload {
        RecorderEventPayload::IngressText {
            text, redaction, ..
        } => {
            let next = redactor.redact(text);
            if next != *text && *redaction == RecorderRedactionLevel::None {
                *redaction = RecorderRedactionLevel::Partial;
            }
            *text = next.clone();
            next
        }
        RecorderEventPayload::EgressOutput {
            text, redaction, ..
        } => {
            let next = redactor.redact(text);
            if next != *text && *redaction == RecorderRedactionLevel::None {
                *redaction = RecorderRedactionLevel::Partial;
            }
            *text = next.clone();
            next
        }
        RecorderEventPayload::ControlMarker {
            control_marker_type,
            details,
        } => {
            if let Ok(serialized) = serde_json::to_string(details) {
                let next = redactor.redact(&serialized);
                if let Ok(parsed) = serde_json::from_str(&next) {
                    *details = parsed;
                }
                format!("{control_marker_type:?} {next}")
            } else {
                format!("{control_marker_type:?}")
            }
        }
        RecorderEventPayload::LifecycleMarker {
            lifecycle_phase,
            reason,
            details,
        } => {
            if let Some(r) = reason.as_mut() {
                *r = redactor.redact(r);
            }
            let details_text = if let Ok(serialized) = serde_json::to_string(details) {
                let next = redactor.redact(&serialized);
                if let Ok(parsed) = serde_json::from_str(&next) {
                    *details = parsed;
                }
                next
            } else {
                String::new()
            };
            format!(
                "{lifecycle_phase:?} {} {details_text}",
                reason.as_deref().unwrap_or("")
            )
        }
    };
    (scrubbed, raw_text)
}

struct OwnedSlotGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for OwnedSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_slot(
    counter: &Arc<AtomicUsize>,
    capacity: usize,
) -> Result<OwnedSlotGuard, RecorderStorageError> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        if current >= capacity {
            return Err(RecorderStorageError::QueueFull { capacity });
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                return Ok(OwnedSlotGuard {
                    counter: Arc::clone(counter),
                });
            }
            Err(observed) => current = observed,
        }
    }
}

/// Live pure-Rust FrankenSQLite recorder storage implementation.
#[derive(Clone)]
pub struct FrankenSqliteRecorderStorage {
    config: FrankenSqliteStorageConfig,
    store: FrankenSqliteRecorderStore,
    in_flight: Arc<AtomicUsize>,
    checkpoint_in_flight: Arc<AtomicUsize>,
    flush_in_flight: Arc<AtomicUsize>,
    last_error: Arc<std::sync::Mutex<Option<String>>>,
}

impl std::fmt::Debug for FrankenSqliteRecorderStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrankenSqliteRecorderStorage")
            .field("db_path", &self.config.db_path)
            .field("queue_capacity", &self.config.queue_capacity)
            .field("max_db_bytes", &self.config.max_db_bytes)
            .field("in_flight", &self.in_flight.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl FrankenSqliteRecorderStorage {
    /// Open or create a live on-disk FrankenSQLite recorder database.
    ///
    /// Refuses corrupt headers, non-regular paths, unwritable directories, or
    /// quota violations fail-closed without mutating corrupt files.
    pub fn open(config: FrankenSqliteStorageConfig) -> Result<Self, RecorderStorageError> {
        config.validate()?;
        if let Some(parent) = config.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let open_cfg = config.to_open_config(false);
        let store = FrankenSqliteRecorderStore::open(&config.db_path, &open_cfg)
            .map_err(map_fsql_storage_error)?;
        Ok(Self {
            config,
            store,
            in_flight: Arc::new(AtomicUsize::new(0)),
            checkpoint_in_flight: Arc::new(AtomicUsize::new(0)),
            flush_in_flight: Arc::new(AtomicUsize::new(0)),
            last_error: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Database path on disk.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.config.db_path
    }

    /// Borrow the underlying [`FrankenSqliteRecorderStore`].
    #[must_use]
    pub const fn store(&self) -> &FrankenSqliteRecorderStore {
        &self.store
    }

    /// Return a sequential event reader over this database file.
    #[must_use]
    pub fn event_reader(&self) -> FrankenSqliteEventReader {
        FrankenSqliteEventReader::new(self.config.db_path.clone())
    }

    /// Full-text search over redacted event payloads via native FTS5.
    pub fn search_fts(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RecorderSearchHit>, RecorderStorageError> {
        self.store
            .search_fts(query, limit)
            .map_err(map_fsql_storage_error)
    }

    /// Inspect full recovery state (header, interrupted migration journal,
    /// storage cap, and historical JSON row validation).
    #[must_use]
    pub fn audit_recovery_state(&self) -> FsqlRecoveryState {
        self.store.audit_recovery_state()
    }

    /// Expose admission counters for tests matching `RecorderStorageInstance`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn checkpoint_in_flight_count(&self) -> usize {
        self.checkpoint_in_flight.load(Ordering::Acquire)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn flush_in_flight_count(&self) -> usize {
        self.flush_in_flight.load(Ordering::Acquire)
    }

    fn record_error(&self, operation: &'static str, err: &RecorderStorageError) {
        if matches!(
            err.class(),
            RecorderStorageErrorClass::TerminalData | RecorderStorageErrorClass::TerminalConfig
        ) {
            return;
        }
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = Some(format!(
                "{operation} failed (class={:?}): {err}",
                err.class()
            ));
        }
    }

    fn clear_error(&self) {
        if let Ok(mut guard) = self.last_error.lock() {
            *guard = None;
        }
    }

    fn append_batch_sync(
        &self,
        req: AppendRequest,
    ) -> Result<AppendResponse, RecorderStorageError> {
        if req.batch_id.trim().is_empty() {
            return Err(RecorderStorageError::InvalidRequest {
                message: "batch_id must not be empty".to_string(),
            });
        }
        if req.events.is_empty() {
            return Err(RecorderStorageError::InvalidRequest {
                message: "events must not be empty".to_string(),
            });
        }
        if req.events.len() > self.config.max_batch_events {
            return Err(RecorderStorageError::InvalidRequest {
                message: format!(
                    "batch event count {} exceeds max {}",
                    req.events.len(),
                    self.config.max_batch_events
                ),
            });
        }

        let redactor = Redactor::new();
        let mut inputs = Vec::with_capacity(req.events.len());
        let mut total_bytes = 0usize;
        for event in &req.events {
            let (scrubbed, raw_text) = extract_and_redact_event(event, &redactor);
            let payload_json = serde_json::to_string(&scrubbed)?;
            total_bytes = total_bytes
                .checked_add(payload_json.len().saturating_add(4))
                .ok_or_else(|| RecorderStorageError::InvalidRequest {
                    message: "batch byte size overflow".to_string(),
                })?;
            inputs.push(RecorderEventInput {
                event_id: scrubbed.event_id,
                pane_id: scrubbed.pane_id,
                session_id: scrubbed.session_id,
                sequence: scrubbed.sequence,
                occurred_at_ms: scrubbed.occurred_at_ms,
                recorded_at_ms: scrubbed.recorded_at_ms,
                raw_text,
                payload_json,
            });
        }
        if total_bytes > self.config.max_batch_bytes {
            return Err(RecorderStorageError::InvalidRequest {
                message: format!(
                    "batch bytes {} exceeds max {}",
                    total_bytes, self.config.max_batch_bytes
                ),
            });
        }

        let committed_at_ms = crate::recording::epoch_ms_now();
        let result = self
            .store
            .append_batch(&req.batch_id, &inputs, committed_at_ms)
            .map_err(map_fsql_storage_error);

        match result {
            Ok(receipt) => {
                self.clear_error();
                Ok(AppendResponse {
                    backend: RecorderBackendKind::FrankenSqlite,
                    accepted_count: receipt.accepted_count,
                    first_offset: to_recorder_offset(receipt.first_offset),
                    last_offset: to_recorder_offset(receipt.last_offset),
                    committed_durability: req.required_durability,
                    committed_at_ms,
                    was_idempotent_replay: receipt.was_idempotent_replay,
                })
            }
            Err(err) => {
                self.record_error("append_batch", &err);
                Err(err)
            }
        }
    }

    fn flush_sync(&self, mode: FlushMode) -> Result<FlushStats, RecorderStorageError> {
        let res = self
            .store
            .flush_wal(mode == FlushMode::Durable)
            .map_err(map_fsql_storage_error);
        match res {
            Ok(latest) => {
                self.clear_error();
                Ok(FlushStats {
                    backend: RecorderBackendKind::FrankenSqlite,
                    flushed_at_ms: crate::recording::epoch_ms_now(),
                    latest_offset: latest.map(to_recorder_offset),
                })
            }
            Err(err) => {
                self.record_error("flush", &err);
                Err(err)
            }
        }
    }

    fn commit_checkpoint_sync(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> Result<CheckpointCommitOutcome, RecorderStorageError> {
        let offset = to_fsql_offset(&checkpoint.upto_offset);
        let res = self
            .store
            .commit_checkpoint_with_schema(
                &checkpoint.consumer.0,
                &offset,
                &checkpoint.schema_version,
                checkpoint.committed_at_ms,
            )
            .map_err(map_fsql_storage_error);
        match res {
            Ok(CheckpointCommitStatus::Advanced) => {
                self.clear_error();
                Ok(CheckpointCommitOutcome::Advanced)
            }
            Ok(CheckpointCommitStatus::NoopAlreadyAdvanced) => {
                self.clear_error();
                Ok(CheckpointCommitOutcome::NoopAlreadyAdvanced)
            }
            Err(err) => {
                self.record_error("commit_checkpoint", &err);
                Err(err)
            }
        }
    }

    fn read_checkpoint_sync(
        &self,
        consumer: &CheckpointConsumerId,
    ) -> Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        let record = self
            .store
            .read_checkpoint(&consumer.0)
            .map_err(map_fsql_storage_error)?;
        Ok(record.map(|cp| RecorderCheckpoint {
            consumer: CheckpointConsumerId(cp.consumer_id),
            upto_offset: to_recorder_offset(cp.offset),
            schema_version: cp.schema_version,
            committed_at_ms: cp.updated_at_ms,
        }))
    }

    fn health_sync(&self) -> RecorderStorageHealth {
        let mut last_error = self.last_error.lock().ok().and_then(|g| g.clone());
        let latest_offset = match self.store.latest_offset() {
            Ok(offset) => offset.map(to_recorder_offset),
            Err(err) => {
                if last_error.is_none() {
                    last_error = Some(err.to_string());
                }
                None
            }
        };
        RecorderStorageHealth {
            backend: RecorderBackendKind::FrankenSqlite,
            degraded: last_error.is_some(),
            queue_depth: self.in_flight.load(Ordering::Acquire),
            queue_capacity: self.config.queue_capacity,
            latest_offset,
            last_error,
        }
    }

    fn lag_metrics_sync(&self) -> Result<RecorderStorageLag, RecorderStorageError> {
        let latest = self
            .store
            .latest_offset()
            .map_err(map_fsql_storage_error)?
            .map(to_recorder_offset);
        let latest_ordinal = latest.as_ref().map_or(0, |o| o.ordinal);
        let checkpoints = self
            .store
            .list_checkpoints()
            .map_err(map_fsql_storage_error)?;
        let consumers = checkpoints
            .into_iter()
            .map(|cp| RecorderConsumerLag {
                consumer: CheckpointConsumerId(cp.consumer_id),
                offsets_behind: latest_ordinal.saturating_sub(cp.offset.ordinal),
            })
            .collect();
        Ok(RecorderStorageLag {
            latest_offset: latest,
            consumers,
        })
    }
}

impl RecorderStorage for FrankenSqliteRecorderStorage {
    fn backend_kind(&self) -> RecorderBackendKind {
        RecorderBackendKind::FrankenSqlite
    }

    async fn append_batch(
        &self,
        req: AppendRequest,
    ) -> Result<AppendResponse, RecorderStorageError> {
        let slot = try_acquire_slot(&self.in_flight, self.config.queue_capacity)?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            storage.append_batch_sync(req)
        })
        .await
        .map_err(|_| RecorderStorageError::BlockingOperation {
            operation: "append_batch",
            failure: crate::recorder_storage::RecorderBlockingFailure::RuntimeFailure,
        })?
    }

    async fn append_batch_with_cx(
        &self,
        cx: &crate::cx::Cx,
        req: AppendRequest,
    ) -> Result<AppendResponse, RecorderStorageError> {
        if cx.checkpoint().is_err() {
            let kind = cx.root_cancel_cause().map(|reason| reason.kind);
            return Err(RecorderStorageError::BlockingOperation {
                operation: "append_batch",
                failure: crate::recorder_storage::RecorderBlockingFailure::CancelledBeforeStart {
                    kind,
                },
            });
        }
        let slot = try_acquire_slot(&self.in_flight, self.config.queue_capacity)?;
        let storage = self.clone();
        let res = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            storage.append_batch_sync(req)
        })
        .await
        .map_err(|err| RecorderStorageError::BlockingOperation {
            operation: "append_batch",
            failure: map_spawn_error(err),
        })?;
        deliver_cx_result("append_batch", cx, res)
    }

    async fn flush(&self, mode: FlushMode) -> Result<FlushStats, RecorderStorageError> {
        let slot = try_acquire_slot(&self.flush_in_flight, 1)?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            storage.flush_sync(mode)
        })
        .await
        .map_err(|_| RecorderStorageError::BlockingOperation {
            operation: "flush",
            failure: crate::recorder_storage::RecorderBlockingFailure::RuntimeFailure,
        })?
    }

    async fn flush_with_cx(
        &self,
        cx: &crate::cx::Cx,
        mode: FlushMode,
    ) -> Result<FlushStats, RecorderStorageError> {
        if cx.checkpoint().is_err() {
            let kind = cx.root_cancel_cause().map(|reason| reason.kind);
            return Err(RecorderStorageError::BlockingOperation {
                operation: "flush",
                failure: crate::recorder_storage::RecorderBlockingFailure::CancelledBeforeStart {
                    kind,
                },
            });
        }
        let slot = try_acquire_slot(&self.flush_in_flight, 1)?;
        let storage = self.clone();
        let res = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            storage.flush_sync(mode)
        })
        .await
        .map_err(|err| RecorderStorageError::BlockingOperation {
            operation: "flush",
            failure: map_spawn_error(err),
        })?;
        deliver_cx_result("flush", cx, res)
    }

    async fn read_checkpoint(
        &self,
        consumer: &CheckpointConsumerId,
    ) -> Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        let storage = self.clone();
        let consumer = consumer.clone();
        crate::runtime_async::spawn_blocking(move || storage.read_checkpoint_sync(&consumer))
            .await
            .map_err(|_| RecorderStorageError::BlockingOperation {
                operation: "read_checkpoint",
                failure: crate::recorder_storage::RecorderBlockingFailure::RuntimeFailure,
            })?
    }

    async fn read_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        consumer: &CheckpointConsumerId,
    ) -> Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        if cx.checkpoint().is_err() {
            let kind = cx.root_cancel_cause().map(|reason| reason.kind);
            return Err(RecorderStorageError::BlockingOperation {
                operation: "read_checkpoint",
                failure: crate::recorder_storage::RecorderBlockingFailure::CancelledBeforeStart {
                    kind,
                },
            });
        }
        let storage = self.clone();
        let consumer = consumer.clone();
        let res = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            storage.read_checkpoint_sync(&consumer)
        })
        .await
        .map_err(|err| RecorderStorageError::BlockingOperation {
            operation: "read_checkpoint",
            failure: map_spawn_error(err),
        })?;
        deliver_cx_result("read_checkpoint", cx, res)
    }

    async fn commit_checkpoint(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> Result<CheckpointCommitOutcome, RecorderStorageError> {
        let slot = try_acquire_slot(&self.checkpoint_in_flight, 1)?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            storage.commit_checkpoint_sync(checkpoint)
        })
        .await
        .map_err(|_| RecorderStorageError::BlockingOperation {
            operation: "commit_checkpoint",
            failure: crate::recorder_storage::RecorderBlockingFailure::RuntimeFailure,
        })?
    }

    async fn commit_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        checkpoint: RecorderCheckpoint,
    ) -> Result<CheckpointCommitOutcome, RecorderStorageError> {
        if cx.checkpoint().is_err() {
            let kind = cx.root_cancel_cause().map(|reason| reason.kind);
            return Err(RecorderStorageError::BlockingOperation {
                operation: "commit_checkpoint",
                failure: crate::recorder_storage::RecorderBlockingFailure::CancelledBeforeStart {
                    kind,
                },
            });
        }
        let slot = try_acquire_slot(&self.checkpoint_in_flight, 1)?;
        let storage = self.clone();
        let res = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            storage.commit_checkpoint_sync(checkpoint)
        })
        .await
        .map_err(|err| RecorderStorageError::BlockingOperation {
            operation: "commit_checkpoint",
            failure: map_spawn_error(err),
        })?;
        deliver_cx_result("commit_checkpoint", cx, res)
    }

    async fn health(&self) -> RecorderStorageHealth {
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || storage.health_sync())
            .await
            .unwrap_or_else(|_| RecorderStorageHealth {
                backend: RecorderBackendKind::FrankenSqlite,
                degraded: true,
                queue_depth: self.in_flight.load(Ordering::Acquire),
                queue_capacity: self.config.queue_capacity,
                latest_offset: None,
                last_error: Some("frankensqlite health blocking worker failed".to_string()),
            })
    }

    async fn health_with_cx(&self, cx: &crate::cx::Cx) -> RecorderStorageHealth {
        if cx.checkpoint().is_err() {
            return RecorderStorageHealth {
                backend: RecorderBackendKind::FrankenSqlite,
                degraded: true,
                queue_depth: self.in_flight.load(Ordering::Acquire),
                queue_capacity: self.config.queue_capacity,
                latest_offset: None,
                last_error: Some("health cancelled pre-start via Cx".to_string()),
            };
        }
        self.health().await
    }

    async fn lag_metrics(&self) -> Result<RecorderStorageLag, RecorderStorageError> {
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || storage.lag_metrics_sync())
            .await
            .map_err(|_| RecorderStorageError::BlockingOperation {
                operation: "lag_metrics",
                failure: crate::recorder_storage::RecorderBlockingFailure::RuntimeFailure,
            })?
    }

    async fn lag_metrics_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<RecorderStorageLag, RecorderStorageError> {
        if cx.checkpoint().is_err() {
            let kind = cx.root_cancel_cause().map(|reason| reason.kind);
            return Err(RecorderStorageError::BlockingOperation {
                operation: "lag_metrics",
                failure: crate::recorder_storage::RecorderBlockingFailure::CancelledBeforeStart {
                    kind,
                },
            });
        }
        let storage = self.clone();
        let res =
            crate::runtime_async::spawn_blocking_with_cx(cx, move || storage.lag_metrics_sync())
                .await
                .map_err(|err| RecorderStorageError::BlockingOperation {
                    operation: "lag_metrics",
                    failure: map_spawn_error(err),
                })?;
        deliver_cx_result("lag_metrics", cx, res)
    }
}

fn map_spawn_error(
    error: crate::runtime_async::SpawnBlockingWithCxError,
) -> crate::recorder_storage::RecorderBlockingFailure {
    use crate::recorder_storage::RecorderBlockingFailure;
    use crate::runtime_async::SpawnBlockingWithCxError;
    match error {
        SpawnBlockingWithCxError::CancelledBeforeSpawn { kind } => {
            RecorderBlockingFailure::CancelledBeforeStart { kind }
        }
        SpawnBlockingWithCxError::CancelledMidFlight { kind } => {
            RecorderBlockingFailure::CancelledMidFlight { kind }
        }
        SpawnBlockingWithCxError::RuntimeFailure => RecorderBlockingFailure::RuntimeFailure,
        SpawnBlockingWithCxError::CancellationWatcherTimerFailure => {
            RecorderBlockingFailure::CancellationWatcherTimerFailure
        }
    }
}

fn deliver_cx_result<T>(
    operation: &'static str,
    cx: &crate::cx::Cx,
    result: Result<T, RecorderStorageError>,
) -> Result<T, RecorderStorageError> {
    let value = result?;
    if cx.checkpoint().is_err() {
        let kind = cx.root_cancel_cause().map(|reason| reason.kind);
        return Err(RecorderStorageError::BlockingOperation {
            operation,
            failure: crate::recorder_storage::RecorderBlockingFailure::CancelledMidFlight { kind },
        });
    }
    Ok(value)
}

/// Sequential read-only event reader over a FrankenSQLite recorder database.
#[derive(Debug, Clone)]
pub struct FrankenSqliteEventReader {
    db_path: PathBuf,
    max_record_payload_bytes: u64,
    snapshot_head: Option<RecorderOffset>,
}

impl FrankenSqliteEventReader {
    /// Construct a reader targeting `db_path` (opened read-only per cursor/head query).
    #[must_use]
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            max_record_payload_bytes:
                crate::tuning_config::IngestTuning::DEFAULT_MAX_RECORD_PAYLOAD_BYTES as u64,
            snapshot_head: None,
        }
    }

    /// Open a bounded read-only reader, verifying header integrity, regular file
    /// identity, and schema presence fail-closed before admitting any reads.
    pub fn open_bounded_with_cx(
        cx: &crate::cx::Cx,
        db_path: PathBuf,
        max_record_payload_bytes: u64,
    ) -> Result<Self, EventCursorError> {
        cx.checkpoint().map_err(|_| {
            EventCursorError::Unavailable("frankensqlite_read_cancelled".to_owned())
        })?;
        if max_record_payload_bytes == 0
            || max_record_payload_bytes
                > crate::tuning_config::IngestTuning::DEFAULT_MAX_RECORD_PAYLOAD_BYTES as u64
        {
            return Err(EventCursorError::Unavailable(
                "frankensqlite_invalid_read_limit".to_owned(),
            ));
        }

        let store = Self::open_store_readonly(&db_path)?;
        let head = store
            .head_offset()
            .map(to_recorder_offset)
            .map_err(|err| EventCursorError::Unavailable(format!("frankensqlite_head: {err}")))?;

        Ok(Self {
            db_path,
            max_record_payload_bytes,
            snapshot_head: Some(head),
        })
    }

    /// Inspect precise recovery state of the backing FrankenSQLite recorder store.
    #[must_use]
    pub fn inspect_recovery_state(&self) -> FsqlRecoveryState {
        FrankenSqliteEngine::inspect_path_recovery_state(
            &self.db_path,
            &FsqlOpenConfig {
                read_only: true,
                wal_mode: false,
                ..FsqlOpenConfig::default()
            },
        )
    }

    fn open_store_readonly(db_path: &Path) -> Result<FrankenSqliteRecorderStore, EventCursorError> {
        let ro_cfg = FsqlOpenConfig {
            read_only: true,
            wal_mode: false,
            page_size_hint: None,
            busy_timeout_ms: 2_000,
            max_db_bytes: None,
        };
        let store =
            FrankenSqliteRecorderStore::open(db_path, &ro_cfg).map_err(|err| match err {
                FsqlError::MalformedData { ordinal, detail } => EventCursorError::Corrupt {
                    offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: ordinal.unwrap_or(0),
                    },
                    reason: detail,
                },
                other => EventCursorError::Unavailable(format!(
                    "failed to open frankensqlite recorder '{}': {other}",
                    db_path.display()
                )),
            })?;
        // Verify required recorder_events table exists fail-closed.
        store
            .engine()
            .query_row_cells(
                "SELECT ordinal, segment_id, byte_offset, payload_json, payload_bytes
                 FROM recorder_events LIMIT 1",
                &[],
            )
            .map_err(|err| {
                EventCursorError::Unavailable(format!(
                    "frankensqlite recorder '{}' is missing required recorder_events schema: {err}",
                    db_path.display()
                ))
            })?;
        Ok(store)
    }
}

impl RecorderEventReader for FrankenSqliteEventReader {
    fn open_cursor(
        &self,
        from: RecorderOffset,
    ) -> Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        self.open_cursor_at_ordinal(from.ordinal)
    }

    fn open_cursor_at_ordinal(
        &self,
        target_ordinal: u64,
    ) -> Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        let store = Self::open_store_readonly(&self.db_path)?;
        let head = match &self.snapshot_head {
            Some(h) => h.clone(),
            None => store
                .head_offset()
                .map(to_recorder_offset)
                .map_err(|err| EventCursorError::Unavailable(err.to_string()))?,
        };
        if let Some(snap_head) = &self.snapshot_head
            && target_ordinal > snap_head.ordinal
        {
            return Err(EventCursorError::Unavailable(
                "frankensqlite_ordinal_beyond_snapshot".to_owned(),
            ));
        }
        let start_offset = if target_ordinal >= head.ordinal {
            head.clone()
        } else {
            RecorderOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: target_ordinal,
            }
        };
        Ok(Box::new(FrankenSqliteCursor {
            store,
            next_offset: start_offset,
            head_ordinal_cap: self.snapshot_head.as_ref().map(|h| h.ordinal),
            max_record_payload_bytes: self.max_record_payload_bytes,
        }))
    }

    fn head_offset(&self) -> Result<RecorderOffset, EventCursorError> {
        if let Some(head) = &self.snapshot_head {
            return Ok(head.clone());
        }
        let store = Self::open_store_readonly(&self.db_path)?;
        store
            .head_offset()
            .map(to_recorder_offset)
            .map_err(|err| EventCursorError::Unavailable(err.to_string()))
    }
}

struct FrankenSqliteCursor {
    store: FrankenSqliteRecorderStore,
    next_offset: RecorderOffset,
    head_ordinal_cap: Option<u64>,
    max_record_payload_bytes: u64,
}

impl RecorderEventCursor for FrankenSqliteCursor {
    fn next_batch(&mut self, max: usize) -> Result<Vec<CursorRecord>, EventCursorError> {
        if max == 0 {
            return Ok(Vec::new());
        }
        if let Some(cap) = self.head_ordinal_cap
            && self.next_offset.ordinal >= cap
        {
            return Ok(Vec::new());
        }
        let rows = self
            .store
            .read_events_from(self.next_offset.ordinal, max.min(256))
            .map_err(|err| match err {
                FsqlError::MalformedData { ordinal, detail } => EventCursorError::Corrupt {
                    offset: RecorderOffset {
                        segment_id: self.next_offset.segment_id,
                        byte_offset: self.next_offset.byte_offset,
                        ordinal: ordinal.unwrap_or(self.next_offset.ordinal),
                    },
                    reason: detail,
                },
                other => EventCursorError::Io(other.to_string()),
            })?;

        let mut batch = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(cap) = self.head_ordinal_cap
                && row.ordinal >= cap
            {
                break;
            }
            let offset = RecorderOffset {
                segment_id: row.segment_id,
                byte_offset: row.byte_offset,
                ordinal: row.ordinal,
            };
            if row.payload_bytes > self.max_record_payload_bytes
                || row.payload_json.len() as u64 > self.max_record_payload_bytes
            {
                return Err(EventCursorError::Corrupt {
                    offset,
                    reason: "frankensqlite_record_payload_limit".to_owned(),
                });
            }
            let event: RecorderEvent = serde_json::from_str(&row.payload_json).map_err(|err| {
                EventCursorError::Corrupt {
                    offset: offset.clone(),
                    reason: format!("malformed historical RecorderEvent JSON: {err}"),
                }
            })?;
            self.next_offset = RecorderOffset {
                segment_id: offset.segment_id,
                byte_offset: offset.byte_offset.saturating_add(row.payload_bytes),
                ordinal: offset.ordinal.saturating_add(1),
            };
            batch.push(CursorRecord { event, offset });
        }
        Ok(batch)
    }

    fn current_offset(&self) -> RecorderOffset {
        self.next_offset.clone()
    }
}
