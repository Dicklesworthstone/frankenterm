//! Recorder storage abstraction with append-log and rusqlite backends.
//!
//! This module implements the `wa-oegrb.3.2` hot-path baseline:
//! - append-only batched writes with deterministic offsets
//! - bounded in-flight admission and explicit overload signaling
//! - idempotent `batch_id` handling (durable in SQLite; process-local and bounded by cache
//!   retention for AppendLog until receipt reconstruction lands)
//! - ordinary-reopen writer/checkpoint state and torn-tail recovery
//!
//! ## Write/checkpoint invariant contract
//! - `append_batch` is append-only: accepted records advance `next_offset` and `next_ordinal`
//!   monotonically and never rewrite prior bytes.
//! - `batch_id` is idempotent within retention bounds: replaying an existing `batch_id`
//!   returns the same offsets without duplicating writes. A replay that requests stronger
//!   durability upgrades the cached response after flushing the already-written batch. Reusing
//!   the ID for different ordered event content is a typed, zero-mutation conflict.
//! - `commit_checkpoint` is monotonic per consumer: lower ordinals are rejected with
//!   `CheckpointRegression`, identical ordinals are `NoopAlreadyAdvanced`, and higher ordinals
//!   are accepted as `Advanced`.
//! - checkpoint state survives ordinary reopen in AppendLog's `state.json` or Rusqlite's
//!   `recorder_checkpoints` table. AppendLog's candidate-file and parent-directory sync protocol
//!   is tracked separately; ordinary reopen is not host-power-loss proof.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
#[cfg(test)]
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(unix)]
use cap_fs_ext::OpenOptionsSyncExt as _;
use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
#[cfg(any(unix, windows))]
use cap_std::fs::MetadataExt as _;
use cap_std::fs::{Dir as CapDir, Metadata as CapMetadata, OpenOptions as CapOpenOptions};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::runtime_async::Mutex;

use crate::recording::RecorderEvent;

#[cfg(feature = "frankensqlite-recorder")]
pub use crate::recorder_storage_frankensqlite::{
    FrankenSqliteEventReader, FrankenSqliteRecorderStorage, FrankenSqliteStorageConfig,
};

/// Stable backend identity for recorder storage implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderBackendKind {
    /// Local append-only log backend.
    AppendLog,
    /// Recorder database implemented with the `rusqlite` crate.
    Rusqlite,
    /// Reserved for a future recorder backend implemented with FrankenSQLite.
    #[serde(rename = "frankensqlite")]
    FrankenSqlite,
}

impl RecorderBackendKind {
    /// Every stable recorder backend identity, including reserved selectors.
    pub const ALL: [Self; 3] = [Self::AppendLog, Self::Rusqlite, Self::FrankenSqlite];

    /// The backend used when `storage.recorder_backend` is unset: the append
    /// log on Unix, and the `rusqlite` recorder elsewhere. Off Unix the append
    /// log refuses to open, because its path leases, writer lock and directory
    /// sync are qualified only there (Windows byte-range locks would deny the
    /// indexer's concurrent reads), so defaulting to it would stop `ft watch`
    /// at recorder bootstrap.
    #[must_use]
    pub const fn platform_default() -> Self {
        if cfg!(unix) {
            Self::AppendLog
        } else {
            Self::Rusqlite
        }
    }

    /// The backends that open on this platform, for the cross-backend tests:
    /// both on Unix, and only `rusqlite` elsewhere, where the append log
    /// refuses to open (see [`Self::platform_default`]).
    #[cfg(test)]
    pub(crate) const fn opening_on_this_platform() -> &'static [Self] {
        if cfg!(unix) {
            &[Self::AppendLog, Self::Rusqlite]
        } else {
            &[Self::Rusqlite]
        }
    }
}

impl std::fmt::Display for RecorderBackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AppendLog => write!(f, "append_log"),
            Self::Rusqlite => write!(f, "rusqlite"),
            Self::FrankenSqlite => write!(f, "frankensqlite"),
        }
    }
}

/// A recorder backend that is implemented and safe to construct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecorderBackendSelection {
    /// Local append-only log backend.
    AppendLog,
    /// Recorder database implemented with the `rusqlite` crate.
    Rusqlite,
    /// Pure-Rust recorder database implemented with FrankenSQLite (`fsqlite = "=0.5.1"`).
    #[cfg(feature = "frankensqlite-recorder")]
    FrankenSqlite,
}

impl RecorderBackendSelection {
    /// Every backend that is implemented and safe to construct.
    #[cfg(not(feature = "frankensqlite-recorder"))]
    pub const ALL: [Self; 2] = [Self::AppendLog, Self::Rusqlite];

    /// Every backend that is implemented and safe to construct.
    #[cfg(feature = "frankensqlite-recorder")]
    pub const ALL: [Self; 3] = [Self::AppendLog, Self::Rusqlite, Self::FrankenSqlite];

    /// Return the public backend identity represented by this selection.
    #[must_use]
    pub const fn backend_kind(self) -> RecorderBackendKind {
        match self {
            Self::AppendLog => RecorderBackendKind::AppendLog,
            Self::Rusqlite => RecorderBackendKind::Rusqlite,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite => RecorderBackendKind::FrankenSqlite,
        }
    }
}

/// Typed rejection returned when a requested recorder backend is not wired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "recorder backend {requested} is unavailable: FrankenSQLite recorder integration is not wired; use append_log or rusqlite"
)]
pub struct RecorderBackendSelectionError {
    requested: RecorderBackendKind,
}

impl RecorderBackendSelectionError {
    /// Return the backend identity that was rejected.
    #[must_use]
    pub const fn requested(self) -> RecorderBackendKind {
        self.requested
    }
}

/// Resolve a public recorder selector to an implemented backend.
///
/// Callers must invoke this before performing filesystem or database work.
pub fn select_recorder_backend(
    requested: RecorderBackendKind,
) -> std::result::Result<RecorderBackendSelection, RecorderBackendSelectionError> {
    match requested {
        RecorderBackendKind::AppendLog => Ok(RecorderBackendSelection::AppendLog),
        RecorderBackendKind::Rusqlite => Ok(RecorderBackendSelection::Rusqlite),
        #[cfg(feature = "frankensqlite-recorder")]
        RecorderBackendKind::FrankenSqlite => Ok(RecorderBackendSelection::FrankenSqlite),
        #[cfg(not(feature = "frankensqlite-recorder"))]
        RecorderBackendKind::FrankenSqlite => Err(RecorderBackendSelectionError { requested }),
    }
}

/// Describes which backend source the indexer should read from.
///
/// This is the backend-neutral descriptor that `IndexerConfig` uses to
/// select the right [`RecorderEventReader`] without hard-coding a file path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecorderSourceDescriptor {
    /// Append-log file backend.
    AppendLog {
        /// Path to the append-log data file.
        data_path: PathBuf,
    },
    /// Rusqlite database backend.
    Rusqlite {
        /// Path to the SQLite database file.
        db_path: PathBuf,
    },
}

impl std::fmt::Display for RecorderSourceDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AppendLog { data_path } => {
                write!(f, "append_log({})", data_path.display())
            }
            Self::Rusqlite { db_path } => {
                write!(f, "rusqlite({})", db_path.display())
            }
        }
    }
}

impl RecorderSourceDescriptor {
    /// Return the backend kind for this descriptor.
    pub fn backend_kind(&self) -> RecorderBackendKind {
        match self {
            Self::AppendLog { .. } => RecorderBackendKind::AppendLog,
            Self::Rusqlite { .. } => RecorderBackendKind::Rusqlite,
        }
    }
}

/// Durability requested by append callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurabilityLevel {
    /// Accepted in bounded in-memory buffer only.
    Enqueued,
    /// Appended to backend write surface (buffer flushed).
    Appended,
    /// Appended and fsync'd to durable media.
    Fsync,
}

impl DurabilityLevel {
    fn rank(self) -> u8 {
        match self {
            Self::Enqueued => 0,
            Self::Appended => 1,
            Self::Fsync => 2,
        }
    }

    fn satisfies(self, required: Self) -> bool {
        self.rank() >= required.rank()
    }
}

/// Flush mode for explicit flush calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlushMode {
    /// Flush buffered bytes only.
    Buffered,
    /// Flush and fsync durable state.
    Durable,
}

/// Canonical logical position in the append log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderOffset {
    /// Segment identifier (single-segment for baseline backend).
    pub segment_id: u64,
    /// Byte offset of the record start in segment.
    pub byte_offset: u64,
    /// Monotonic logical ordinal across appended records.
    pub ordinal: u64,
}

/// Append batch request.
#[derive(Debug, Clone)]
pub struct AppendRequest {
    /// Idempotency key for this batch.
    pub batch_id: String,
    /// Ordered recorder events to append.
    pub events: Vec<RecorderEvent>,
    /// Required durability level.
    pub required_durability: DurabilityLevel,
    /// Producer timestamp for diagnostics.
    pub producer_ts_ms: u64,
}

/// Append result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendResponse {
    /// Backend that committed this append.
    pub backend: RecorderBackendKind,
    /// Number of accepted events.
    pub accepted_count: usize,
    /// First committed offset in this batch.
    pub first_offset: RecorderOffset,
    /// Last committed offset in this batch.
    pub last_offset: RecorderOffset,
    /// Durability actually achieved by commit.
    pub committed_durability: DurabilityLevel,
    /// Commit timestamp.
    pub committed_at_ms: u64,
    /// True only when this response came from an existing idempotency entry.
    ///
    /// Canonical receipts persisted by a backend always store `false`; a cache
    /// hit returns a transient clone with this bit set. The serde default keeps
    /// pre-field receipts readable without misclassifying them as replays.
    #[serde(default)]
    pub was_idempotent_replay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedAppendReceipt {
    request_digest_sha256: String,
    response: AppendResponse,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CachedAppendReceiptWire {
    Current(CachedAppendReceipt),
    Legacy(AppendResponse),
}

fn digest_serialized_event_payloads<'a>(payloads: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ft.recorder.append-request.v1\0");
    for payload in payloads {
        hasher.update(
            u64::try_from(payload.len())
                .unwrap_or(u64::MAX)
                .to_le_bytes(),
        );
        hasher.update(payload);
    }
    hex::encode(hasher.finalize())
}

/// Checkpoint consumer identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CheckpointConsumerId(pub String);

/// Durable consumer checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderCheckpoint {
    pub consumer: CheckpointConsumerId,
    pub upto_offset: RecorderOffset,
    pub schema_version: String,
    pub committed_at_ms: u64,
}

/// Result of checkpoint commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointCommitOutcome {
    Advanced,
    NoopAlreadyAdvanced,
    RejectedOutOfOrder,
}

/// Health snapshot for recorder storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderStorageHealth {
    pub backend: RecorderBackendKind,
    pub degraded: bool,
    /// Number of admitted append calls, including owned blocking work still settling in the
    /// built-in backends. Their checkpoint and flush calls use separate single-flight admissions
    /// and are not counted.
    pub queue_depth: usize,
    /// Configured append admission capacity. Built-in checkpoint and flush capacity is one.
    pub queue_capacity: usize,
    pub latest_offset: Option<RecorderOffset>,
    pub last_error: Option<String>,
}

/// Per-consumer lag view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderConsumerLag {
    pub consumer: CheckpointConsumerId,
    pub offsets_behind: u64,
}

/// Lag metrics for storage and checkpoint consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderStorageLag {
    pub latest_offset: Option<RecorderOffset>,
    pub consumers: Vec<RecorderConsumerLag>,
}

/// Flush metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushStats {
    pub backend: RecorderBackendKind,
    pub flushed_at_ms: u64,
    pub latest_offset: Option<RecorderOffset>,
}

/// Stable classification for storage errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderStorageErrorClass {
    Retryable,
    Overload,
    TerminalConfig,
    TerminalData,
    Corruption,
    DependencyUnavailable,
}

/// Typed failure reported when recorder work cannot settle through the owned
/// blocking executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderBlockingFailure {
    /// The caller was already cancelled, so no blocking work was admitted.
    CancelledBeforeStart {
        /// Structured cancellation kind, when the caller context carries one.
        kind: Option<crate::outcome::CancelKind>,
    },
    /// The caller cancelled after blocking work was admitted.
    ///
    /// A closure that already started is not preempted and may still settle the
    /// storage effect after this error reaches the caller.
    CancelledMidFlight {
        /// Structured cancellation kind, when the caller context carries one.
        kind: Option<crate::outcome::CancelKind>,
    },
    /// The blocking executor or its result-delivery path failed. The caller
    /// must reconcile storage state before assuming that no effect occurred.
    RuntimeFailure,
    /// The cancellation watcher could not classify a timer failure while the
    /// caller context was still live. Admitted work may still settle after this
    /// error reaches the caller.
    CancellationWatcherTimerFailure,
}

impl std::fmt::Display for RecorderBlockingFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CancelledBeforeStart { kind } => {
                write!(formatter, "cancelled before start (kind={kind:?})")
            }
            Self::CancelledMidFlight { kind } => {
                write!(formatter, "cancelled mid-flight (kind={kind:?})")
            }
            Self::RuntimeFailure => formatter.write_str("runtime failure"),
            Self::CancellationWatcherTimerFailure => {
                formatter.write_str("cancellation watcher timer failure")
            }
        }
    }
}

/// Storage-layer error type with stable classes.
#[derive(Debug, Error)]
pub enum RecorderStorageError {
    #[error("append-log writer requires recovery after an uncertain data write")]
    AppendLogNeedsRecovery,
    #[error("recorder state exceeds {resource} limit ({limit})")]
    StateResourceLimit {
        resource: &'static str,
        limit: usize,
    },
    /// Retry the same operation: a failed rename or later step may already
    /// have installed the candidate. Never interpret this as a rollback.
    #[error("recorder state publication failed at {phase:?} (may_be_published={may_be_published})")]
    StatePublication {
        phase: StatePublicationPhase,
        may_be_published: bool,
        operation_id: String,
        io_kind: Option<std::io::ErrorKind>,
    },
    #[error("queue full (capacity={capacity})")]
    QueueFull { capacity: usize },

    #[error("invalid append request: {message}")]
    InvalidRequest { message: String },

    #[error(
        "checkpoint regression for consumer {consumer}: current={current_ordinal}, attempted={attempted_ordinal}"
    )]
    CheckpointRegression {
        consumer: String,
        current_ordinal: u64,
        attempted_ordinal: u64,
    },

    #[error("corrupt append-log record at offset={offset}: {reason}")]
    CorruptRecord { offset: u64, reason: String },

    #[error(
        "corrupt cached response for batch {batch_id}: expected backend {expected_backend}, found {actual_backend}"
    )]
    CorruptCachedResponse {
        batch_id: String,
        expected_backend: RecorderBackendKind,
        actual_backend: RecorderBackendKind,
    },

    #[error(
        "corrupt cached response for batch {batch_id}: persisted receipts cannot be marked as idempotent replays"
    )]
    CorruptCachedReplayReceipt { batch_id: String },

    #[error("corrupt cached response for batch {batch_id}: {reason}")]
    CorruptCachedReceiptEncoding { batch_id: String, reason: String },

    #[error("batch_id {batch_id} was reused for different ordered event content")]
    IdempotencyConflict { batch_id: String },

    #[error(
        "storage operation {operation} returned backend {actual_backend}, but the storage instance is {expected_backend}"
    )]
    BackendIdentityMismatch {
        operation: &'static str,
        expected_backend: RecorderBackendKind,
        actual_backend: RecorderBackendKind,
    },

    #[error("recorder {operation} blocking execution failed: {failure}")]
    BlockingOperation {
        operation: &'static str,
        failure: RecorderBlockingFailure,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("SQLite error: {0}")]
    Sqlite(String),

    #[error(transparent)]
    BackendSelection(#[from] RecorderBackendSelectionError),

    #[error("backend {backend} unavailable: {message}")]
    BackendUnavailable {
        backend: RecorderBackendKind,
        message: String,
    },
}

impl RecorderStorageError {
    /// Stable error-class mapping for retry and policy decisions.
    #[must_use]
    pub fn class(&self) -> RecorderStorageErrorClass {
        match self {
            Self::QueueFull { .. } => RecorderStorageErrorClass::Overload,
            Self::InvalidRequest { .. }
            | Self::StateResourceLimit { .. }
            | Self::CheckpointRegression { .. }
            | Self::IdempotencyConflict { .. } => RecorderStorageErrorClass::TerminalData,
            Self::AppendLogNeedsRecovery
            | Self::CorruptRecord { .. }
            | Self::CorruptCachedResponse { .. }
            | Self::CorruptCachedReplayReceipt { .. }
            | Self::CorruptCachedReceiptEncoding { .. }
            | Self::BackendIdentityMismatch { .. } => RecorderStorageErrorClass::Corruption,
            Self::BlockingOperation {
                failure: RecorderBlockingFailure::RuntimeFailure,
                ..
            } => RecorderStorageErrorClass::DependencyUnavailable,
            Self::BlockingOperation { .. } => RecorderStorageErrorClass::Retryable,
            Self::Io(_) | Self::StatePublication { .. } => RecorderStorageErrorClass::Retryable,
            Self::Json(_) => RecorderStorageErrorClass::TerminalData,
            Self::Sqlite(_) => RecorderStorageErrorClass::Retryable,
            Self::BackendSelection(_) => RecorderStorageErrorClass::TerminalConfig,
            Self::BackendUnavailable { .. } => RecorderStorageErrorClass::DependencyUnavailable,
        }
    }
}

/// Finite, content-free state publication diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatePublicationPhase {
    Prepare,
    WriteCandidate,
    SyncCandidate,
    Rename,
    VerifyPublished,
    SyncDirectory,
    Acknowledge,
}

fn recorder_blocking_error(
    operation: &'static str,
    error: crate::runtime_async::SpawnBlockingWithCxError,
) -> RecorderStorageError {
    use crate::runtime_async::SpawnBlockingWithCxError;

    let failure = match error {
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
    };
    RecorderStorageError::BlockingOperation { operation, failure }
}

fn recorder_blocking_runtime_error(operation: &'static str) -> RecorderStorageError {
    RecorderStorageError::BlockingOperation {
        operation,
        failure: RecorderBlockingFailure::RuntimeFailure,
    }
}

fn recorder_pre_cancelled_error(
    operation: &'static str,
    cx: &crate::cx::Cx,
) -> Option<RecorderStorageError> {
    cx.checkpoint().is_err().then(|| {
        let kind = cx.root_cancel_cause().map(|reason| reason.kind);
        RecorderStorageError::BlockingOperation {
            operation,
            failure: RecorderBlockingFailure::CancelledBeforeStart { kind },
        }
    })
}

fn recorder_post_admission_cancelled_error(
    operation: &'static str,
    cx: &crate::cx::Cx,
) -> Option<RecorderStorageError> {
    cx.checkpoint().is_err().then(|| {
        let kind = cx.root_cancel_cause().map(|reason| reason.kind);
        RecorderStorageError::BlockingOperation {
            operation,
            failure: RecorderBlockingFailure::CancelledMidFlight { kind },
        }
    })
}

fn deliver_owned_blocking_result<T>(
    operation: &'static str,
    cx: &crate::cx::Cx,
    result: std::result::Result<T, RecorderStorageError>,
) -> std::result::Result<T, RecorderStorageError> {
    let value = result?;
    if let Some(error) = recorder_post_admission_cancelled_error(operation, cx) {
        return Err(error);
    }
    Ok(value)
}

/// Recorder storage boundary used by capture and indexing layers.
#[allow(async_fn_in_trait)]
pub trait RecorderStorage: Send + Sync {
    fn backend_kind(&self) -> RecorderBackendKind;
    /// Return append-log data path when available for file-backed backends.
    ///
    /// Backends without a file-based append log should return `None`.
    fn append_log_data_path(&self) -> Option<&Path> {
        None
    }

    async fn append_batch(
        &self,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError>;

    /// Cx-first [`Self::append_batch`] (ft-xbnl0.2.3).
    ///
    /// The default implementation rejects pre-cancelled callers before delegating. Built-in
    /// backends additionally offload owned blocking work: cancellation observed after admission
    /// returns typed non-success, while an already-started storage effect settles to its natural
    /// result for exact retry reconciliation. A successful result passes a final caller-Cx
    /// delivery gate.
    async fn append_batch_with_cx(
        &self,
        cx: &crate::cx::Cx,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("append_batch", cx) {
            return Err(error);
        }
        self.append_batch(req).await
    }

    async fn flush(&self, mode: FlushMode)
    -> std::result::Result<FlushStats, RecorderStorageError>;

    /// Cx-first [`Self::flush`] (ft-xbnl0.2.3). The default implementation rejects
    /// pre-cancelled callers before delegating. Built-in backends use the same owned-settlement
    /// and final delivery-gate contract as [`Self::append_batch_with_cx`].
    async fn flush_with_cx(
        &self,
        cx: &crate::cx::Cx,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("flush", cx) {
            return Err(error);
        }
        self.flush(mode).await
    }

    async fn read_checkpoint(
        &self,
        consumer: &CheckpointConsumerId,
    ) -> std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError>;

    /// Cx-first [`Self::read_checkpoint`] (ft-xbnl0.2.3). Default
    /// implementation checks caller cancellation before
    /// delegating to the non-cx `read_checkpoint`.
    async fn read_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        consumer: &CheckpointConsumerId,
    ) -> std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("read_checkpoint", cx) {
            return Err(error);
        }
        self.read_checkpoint(consumer).await
    }

    /// Commit one checkpoint under the backend's mutation authority.
    ///
    /// The built-in backends use fail-fast single-flight admission for checkpoint writes.
    /// An overlapping commit returns [`RecorderStorageError::QueueFull`] with capacity `1`;
    /// callers that generate concurrent checkpoints must retry from their monotonic source
    /// position rather than assuming the queued write will eventually run.
    async fn commit_checkpoint(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError>;

    /// Cx-first [`Self::commit_checkpoint`] (ft-xbnl0.2.3). The default implementation rejects
    /// pre-cancelled callers before delegating. Built-in backends use the same owned-settlement
    /// and final delivery-gate contract as [`Self::append_batch_with_cx`].
    async fn commit_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("commit_checkpoint", cx) {
            return Err(error);
        }
        self.commit_checkpoint(checkpoint).await
    }

    async fn health(&self) -> RecorderStorageHealth;

    /// ft-xbnl0.2.3 Cx-first sibling of [`Self::health`]. Default
    /// implementation checks caller cancellation before
    /// delegating to the non-cx `health`. On cancellation, returns
    /// a degraded health snapshot (the health call itself has no
    /// error surface — it always returns a snapshot).
    async fn health_with_cx(&self, cx: &crate::cx::Cx) -> RecorderStorageHealth {
        if cx.checkpoint().is_err() {
            return RecorderStorageHealth {
                // Preserve the probed backend in degraded snapshots so
                // operators can distinguish a cancelled database-backend
                // probe from a healthy append-log selection.
                backend: self.backend_kind(),
                degraded: true,
                queue_depth: 0,
                queue_capacity: 0,
                latest_offset: None,
                last_error: Some("health cancelled pre-start via Cx".to_string()),
            };
        }
        self.health().await
    }

    async fn lag_metrics(&self) -> std::result::Result<RecorderStorageLag, RecorderStorageError>;

    /// Cx-first [`Self::lag_metrics`] (ft-xbnl0.2.3). Default
    /// implementation checks caller cancellation before
    /// delegating to the non-cx `lag_metrics`.
    async fn lag_metrics_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> std::result::Result<RecorderStorageLag, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("lag_metrics", cx) {
            return Err(error);
        }
        self.lag_metrics().await
    }
}

/// Append-log backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppendLogStorageConfig {
    /// Path to append-only data file.
    pub data_path: PathBuf,
    /// Path to persisted writer/checkpoint state.
    ///
    /// Opening resolves existing symlinks and reserves the sibling staging
    /// path (`with_extension("tmp")`) and its `.lock` sidecar. These paths
    /// must be distinct from the data file; the sidecar remains after close.
    pub state_path: PathBuf,
    /// Maximum concurrent append calls admitted.
    pub queue_capacity: usize,
    /// Maximum events accepted in a single batch.
    pub max_batch_events: usize,
    /// Maximum serialized payload bytes accepted in a single batch.
    pub max_batch_bytes: usize,
    /// Maximum idempotency cache entries retained.
    pub max_idempotency_entries: usize,
}

impl AppendLogStorageConfig {
    /// Validate numeric limits; filesystem identity admission happens on open.
    pub fn validate(&self) -> std::result::Result<(), RecorderStorageError> {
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
}

impl Default for AppendLogStorageConfig {
    fn default() -> Self {
        let data_path = PathBuf::from(".ft/recorder-log/events.log");
        let state_path = PathBuf::from(".ft/recorder-log/state.json");
        Self {
            data_path,
            state_path,
            queue_capacity: 1024,
            max_batch_events: 256,
            max_batch_bytes: 256 * 1024,
            max_idempotency_entries: 4096,
        }
    }
}

/// Size retention and optional duration/age retention for the append log.
///
/// Once the active log reaches `roll_at_bytes` it is sealed into a numbered
/// segment file beside it and a fresh active log starts; ordinals continue.
/// After each roll the oldest sealed segments are deleted while the recorder's
/// append-log files exceed `max_total_bytes`. The newest sealed segment is
/// retained even when it alone exceeds the budget: its name is the recovery
/// authority for the active log's segment and ordinal base. Rolling and deletion
/// only happen while no consumer checkpoint is registered: path-based readers
/// resume by byte offset within the active file, so a checkpointed consumer pins
/// the log. Deleting a segment also retires its cached batch receipts, so a retry
/// of pruned data appends it again instead of acknowledging unavailable records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendLogRetention {
    pub roll_at_bytes: u64,
    pub max_total_bytes: u64,
    /// Age since the segment's durable seal, not an event-supplied timestamp.
    /// Unknown legacy seal times, checkpoints and the newest anchor are held.
    pub max_age_ms: Option<u64>,
    /// Maximum nonempty active-segment duration. None preserves size-only rolls.
    pub roll_after_ms: Option<u64>,
}

impl AppendLogRetention {
    /// Watcher default: 256 MiB segments, 2 GiB total.
    pub const WATCHER_DEFAULT: Self = Self {
        roll_at_bytes: 256 * 1024 * 1024,
        max_total_bytes: 2 * 1024 * 1024 * 1024,
        max_age_ms: None,
        roll_after_ms: None,
    };

    #[must_use]
    pub fn has_time_policy(self) -> bool {
        self.max_age_ms.is_some() || self.roll_after_ms.is_some()
    }
}

/// Effects settled by one recorder-maintenance turn. The active log and newest
/// sealed recovery anchor are never age-purged. Holds are reported separately
/// because a retention window is not a promise to discard unread consumer data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecorderRetentionMaintenance {
    pub rolled_segments: u64,
    pub deleted_segments: u64,
    pub deleted_bytes: u64,
    pub checkpoint_held: bool,
    pub unknown_age_held: bool,
}

/// A durable timestamp applies only to the exact file/range that was sealed.
/// Directory mtimes and caller-provided event timestamps are never age authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SealedAppendLogMetadata {
    segment_id: u64,
    first_ordinal: u64,
    end_ordinal: u64,
    bytes: u64,
    sealed_at_ms: u64,
}

impl SealedAppendLogMetadata {
    fn matches(&self, segment: &SealedAppendLogSegment) -> bool {
        self.segment_id == segment.segment_id
            && self.first_ordinal == segment.first_ordinal
            && self.end_ordinal == segment.end_ordinal
            && self.bytes == segment.bytes
    }
}

/// Byte budget for the rusqlite recorder (ft-pod45o).
///
/// When a committed append leaves the database's pages in use above
/// `max_total_bytes`, the oldest events are deleted, a bounded number per
/// transaction, until the pages in use are a sixteenth below it; a large
/// backlog continues after later appends. Two kinds of event are never deleted:
/// those at or above the lowest consumer checkpoint, so a consumer keeps what it
/// has not acknowledged, and those of the batch just appended, whose last event
/// is the authority for the next ordinal and byte offset. Deletion is per event,
/// so the oldest retained batch can be cut; every batch that loses an event also
/// loses its idempotency receipt, so a retry of it appends again instead of
/// failing receipt verification. Appends reuse free pages before they grow the
/// file. A database this backend creates uses incremental auto-vacuum, so free
/// pages beyond an eighth of the budget, as after a large backlog, also go back
/// to the filesystem, a bounded number per append. An older database only
/// reuses them, so it stops growing but does not shrink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RusqliteRetention {
    pub max_total_bytes: u64,
}

impl RusqliteRetention {
    /// Watcher default: the append log's 2 GiB total budget.
    pub const WATCHER_DEFAULT: Self = Self {
        max_total_bytes: AppendLogRetention::WATCHER_DEFAULT.max_total_bytes,
    };
}

/// A sealed append-log segment: `<log name>.<segment id>.<first>-<end>`, with
/// `end` the exclusive ordinal bound. The name alone restores ordinals after a
/// crash anywhere in the roll sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedAppendLogSegment {
    pub segment_id: u64,
    pub first_ordinal: u64,
    pub end_ordinal: u64,
    pub file_name: String,
    pub bytes: u64,
}

// Rolling (roll_and_prune) is Unix-only; other platforms never seal.
#[cfg(any(unix, test))]
fn sealed_segment_file_name(
    log_name: &str,
    segment_id: u64,
    first_ordinal: u64,
    end_ordinal: u64,
) -> String {
    format!("{log_name}.{segment_id:020}.{first_ordinal:020}-{end_ordinal:020}")
}

fn parse_sealed_segment_file_name(log_name: &str, file_name: &str) -> Option<(u64, u64, u64)> {
    let rest = file_name.strip_prefix(log_name)?.strip_prefix('.')?;
    let (segment, range) = rest.split_once('.')?;
    let (first, end) = range.split_once('-')?;
    let all_digits = |part: &str| part.len() == 20 && part.bytes().all(|b| b.is_ascii_digit());
    if !(all_digits(segment) && all_digits(first) && all_digits(end)) {
        return None;
    }
    let parsed = (
        segment.parse().ok()?,
        first.parse().ok()?,
        end.parse().ok()?,
    );
    (parsed.1 <= parsed.2).then_some(parsed)
}

/// Sealed segments beside the active log, oldest first.
fn list_sealed_segments(
    directory: &CapDir,
    log_name: &str,
) -> std::result::Result<Vec<SealedAppendLogSegment>, RecorderStorageError> {
    let mut sealed = Vec::new();
    for entry in directory.entries()? {
        let entry = entry?;
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some((segment_id, first_ordinal, end_ordinal)) =
            parse_sealed_segment_file_name(log_name, &file_name)
        else {
            continue;
        };
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        sealed.push(SealedAppendLogSegment {
            segment_id,
            first_ordinal,
            end_ordinal,
            file_name,
            bytes: metadata.len(),
        });
    }
    sealed.sort_by_key(|segment| segment.segment_id);
    Ok(sealed)
}

/// Temporary name of the next active log while a roll installs it.
fn rolling_file_name(log_name: &str) -> String {
    format!("{log_name}.rolling")
}

/// Rusqlite recorder backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RusqliteStorageConfig {
    /// Path to the recorder SQLite database.
    pub db_path: PathBuf,
    /// Maximum concurrent append calls admitted.
    pub queue_capacity: usize,
    /// Maximum events accepted in a single batch.
    pub max_batch_events: usize,
    /// Maximum serialized payload bytes accepted in a single batch.
    pub max_batch_bytes: usize,
    /// Maximum idempotency entries retained in the batch cache table.
    pub max_idempotency_entries: usize,
}

impl RusqliteStorageConfig {
    /// Validate config for runtime safety.
    pub fn validate(&self) -> std::result::Result<(), RecorderStorageError> {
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
}

impl Default for RusqliteStorageConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::from(".ft/recorder-log/events.sqlite3"),
            queue_capacity: 1024,
            max_batch_events: 256,
            max_batch_bytes: 256 * 1024,
            max_idempotency_entries: 4096,
        }
    }
}

/// Startup-time recorder storage selector/config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecorderStorageConfig {
    /// Requested backend kind for recorder writes.
    pub backend: RecorderBackendKind,
    /// Append-log backend settings.
    pub append_log: AppendLogStorageConfig,
    /// Rusqlite backend settings.
    pub rusqlite: RusqliteStorageConfig,
}

impl RecorderStorageConfig {
    /// Resolve the requested backend without performing any I/O.
    pub fn select_backend(
        &self,
    ) -> std::result::Result<RecorderBackendSelection, RecorderBackendSelectionError> {
        select_recorder_backend(self.backend)
    }

    /// Derive the live FrankenSQLite recorder configuration from this config's
    /// database directory and batch limits.
    #[cfg(feature = "frankensqlite-recorder")]
    #[must_use]
    pub fn frankensqlite_config(&self) -> FrankenSqliteStorageConfig {
        FrankenSqliteStorageConfig::from_rusqlite_sibling(&self.rusqlite)
    }
}

impl Default for RecorderStorageConfig {
    fn default() -> Self {
        Self {
            backend: RecorderBackendKind::platform_default(),
            append_log: AppendLogStorageConfig::default(),
            rusqlite: RusqliteStorageConfig::default(),
        }
    }
}

/// Runtime-selected recorder storage backend.
#[derive(Debug)]
pub enum RecorderStorageInstance {
    AppendLog(AppendLogRecorderStorage),
    Rusqlite(RusqliteRecorderStorage),
    #[cfg(feature = "frankensqlite-recorder")]
    FrankenSqlite(FrankenSqliteRecorderStorage),
}

impl RecorderStorageInstance {
    #[must_use]
    pub fn has_time_retention(&self) -> bool {
        match self {
            Self::AppendLog(storage) => storage
                .retention
                .is_some_and(AppendLogRetention::has_time_policy),
            Self::Rusqlite(_) => false,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(_) => false,
        }
    }

    /// Enable append-log retention; no effect on other backends (ft-w1nas).
    #[must_use]
    pub fn with_append_log_retention(self, retention: AppendLogRetention) -> Self {
        match self {
            Self::AppendLog(storage) => Self::AppendLog(storage.with_retention(retention)),
            other @ Self::Rusqlite(_) => other,
            #[cfg(feature = "frankensqlite-recorder")]
            other @ Self::FrankenSqlite(_) => other,
        }
    }

    /// Enable rusqlite retention; no effect on other backends (ft-pod45o).
    #[must_use]
    pub fn with_rusqlite_retention(self, retention: RusqliteRetention) -> Self {
        match self {
            Self::Rusqlite(storage) => Self::Rusqlite(storage.with_retention(retention)),
            other @ Self::AppendLog(_) => other,
            #[cfg(feature = "frankensqlite-recorder")]
            other @ Self::FrankenSqlite(_) => other,
        }
    }

    /// Run opted-in append-log time retention, including during idle capture.
    /// The selected SQLite backends have no segment age policy.
    pub async fn maintain_retention_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        match self {
            Self::AppendLog(storage) => storage.maintain_retention_with_cx(cx).await,
            Self::Rusqlite(_) => {
                if let Some(error) = recorder_pre_cancelled_error("retention", cx) {
                    return Err(error);
                }
                Ok(RecorderRetentionMaintenance::default())
            }
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(_) => {
                if let Some(error) = recorder_pre_cancelled_error("retention", cx) {
                    return Err(error);
                }
                Ok(RecorderRetentionMaintenance::default())
            }
        }
    }
}

impl RecorderStorage for RecorderStorageInstance {
    fn backend_kind(&self) -> RecorderBackendKind {
        match self {
            Self::AppendLog(inner) => inner.backend_kind(),
            Self::Rusqlite(inner) => inner.backend_kind(),
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.backend_kind(),
        }
    }

    fn append_log_data_path(&self) -> Option<&Path> {
        match self {
            Self::AppendLog(inner) => inner.append_log_data_path(),
            Self::Rusqlite(inner) => inner.append_log_data_path(),
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.append_log_data_path(),
        }
    }

    async fn append_batch(
        &self,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.append_batch(req).await,
            Self::Rusqlite(inner) => inner.append_batch(req).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.append_batch(req).await,
        }
    }

    async fn append_batch_with_cx(
        &self,
        cx: &crate::cx::Cx,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.append_batch_with_cx(cx, req).await,
            Self::Rusqlite(inner) => inner.append_batch_with_cx(cx, req).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.append_batch_with_cx(cx, req).await,
        }
    }

    async fn flush(
        &self,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.flush(mode).await,
            Self::Rusqlite(inner) => inner.flush(mode).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.flush(mode).await,
        }
    }

    async fn flush_with_cx(
        &self,
        cx: &crate::cx::Cx,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.flush_with_cx(cx, mode).await,
            Self::Rusqlite(inner) => inner.flush_with_cx(cx, mode).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.flush_with_cx(cx, mode).await,
        }
    }

    async fn read_checkpoint(
        &self,
        consumer: &CheckpointConsumerId,
    ) -> std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.read_checkpoint(consumer).await,
            Self::Rusqlite(inner) => inner.read_checkpoint(consumer).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.read_checkpoint(consumer).await,
        }
    }

    async fn read_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        consumer: &CheckpointConsumerId,
    ) -> Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.read_checkpoint_with_cx(cx, consumer).await,
            Self::Rusqlite(inner) => inner.read_checkpoint_with_cx(cx, consumer).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.read_checkpoint_with_cx(cx, consumer).await,
        }
    }

    async fn commit_checkpoint(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.commit_checkpoint(checkpoint).await,
            Self::Rusqlite(inner) => inner.commit_checkpoint(checkpoint).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.commit_checkpoint(checkpoint).await,
        }
    }

    async fn commit_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.commit_checkpoint_with_cx(cx, checkpoint).await,
            Self::Rusqlite(inner) => inner.commit_checkpoint_with_cx(cx, checkpoint).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.commit_checkpoint_with_cx(cx, checkpoint).await,
        }
    }

    async fn health(&self) -> RecorderStorageHealth {
        match self {
            Self::AppendLog(inner) => inner.health().await,
            Self::Rusqlite(inner) => inner.health().await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.health().await,
        }
    }

    async fn health_with_cx(&self, cx: &crate::cx::Cx) -> RecorderStorageHealth {
        match self {
            Self::AppendLog(inner) => inner.health_with_cx(cx).await,
            Self::Rusqlite(inner) => inner.health_with_cx(cx).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.health_with_cx(cx).await,
        }
    }

    async fn lag_metrics(&self) -> std::result::Result<RecorderStorageLag, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.lag_metrics().await,
            Self::Rusqlite(inner) => inner.lag_metrics().await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.lag_metrics().await,
        }
    }

    async fn lag_metrics_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<RecorderStorageLag, RecorderStorageError> {
        match self {
            Self::AppendLog(inner) => inner.lag_metrics_with_cx(cx).await,
            Self::Rusqlite(inner) => inner.lag_metrics_with_cx(cx).await,
            #[cfg(feature = "frankensqlite-recorder")]
            Self::FrankenSqlite(inner) => inner.lag_metrics_with_cx(cx).await,
        }
    }
}

/// Bootstrap recorder storage from startup selector config.
pub fn bootstrap_recorder_storage(
    config: RecorderStorageConfig,
) -> std::result::Result<RecorderStorageInstance, RecorderStorageError> {
    let selection = config.select_backend()?;
    match selection {
        RecorderBackendSelection::AppendLog => {
            tracing::info!(
                target: "recorder::bootstrap",
                backend = %RecorderBackendKind::AppendLog,
                data_path = %config.append_log.data_path.display(),
                state_path = %config.append_log.state_path.display(),
                "Bootstrapping recorder append-log backend"
            );
            let storage = AppendLogRecorderStorage::open(config.append_log)?;
            Ok(RecorderStorageInstance::AppendLog(storage))
        }
        RecorderBackendSelection::Rusqlite => {
            tracing::info!(
                target: "recorder::bootstrap",
                backend = %RecorderBackendKind::Rusqlite,
                db_path = %config.rusqlite.db_path.display(),
                "Bootstrapping recorder rusqlite backend"
            );
            let storage = RusqliteRecorderStorage::open(config.rusqlite)?;
            Ok(RecorderStorageInstance::Rusqlite(storage))
        }
        #[cfg(feature = "frankensqlite-recorder")]
        RecorderBackendSelection::FrankenSqlite => {
            let fsql_cfg = config.frankensqlite_config();
            tracing::info!(
                target: "recorder::bootstrap",
                backend = %RecorderBackendKind::FrankenSqlite,
                db_path = %fsql_cfg.db_path.display(),
                "Bootstrapping recorder frankensqlite backend"
            );
            let storage = FrankenSqliteRecorderStorage::open(fsql_cfg)?;
            Ok(RecorderStorageInstance::FrankenSqlite(storage))
        }
    }
}

/// Bootstrap a live FrankenSQLite recorder backend with an explicit
/// [`FrankenSqliteStorageConfig`] (including optional `max_db_bytes` ceiling).
#[cfg(feature = "frankensqlite-recorder")]
pub fn bootstrap_recorder_storage_with_frankensqlite(
    fsql_cfg: FrankenSqliteStorageConfig,
) -> std::result::Result<RecorderStorageInstance, RecorderStorageError> {
    tracing::info!(
        target: "recorder::bootstrap",
        backend = %RecorderBackendKind::FrankenSqlite,
        db_path = %fsql_cfg.db_path.display(),
        "Bootstrapping recorder frankensqlite backend"
    );
    let storage = FrankenSqliteRecorderStorage::open(fsql_cfg)?;
    Ok(RecorderStorageInstance::FrankenSqlite(storage))
}

/// Baseline append-only recorder backend.
#[derive(Debug, Clone)]
pub struct AppendLogRecorderStorage {
    config: AppendLogStorageConfig,
    /// Size-bounded rolling and deletion; `None` keeps one unbounded log.
    retention: Option<AppendLogRetention>,
    in_flight: Arc<AtomicUsize>,
    checkpoint_in_flight: Arc<AtomicUsize>,
    flush_in_flight: Arc<AtomicUsize>,
    inner: Arc<Mutex<AppendLogInner>>,
}

#[cfg(test)]
#[derive(Clone)]
struct RecorderBlockingTestHook {
    before: Arc<dyn Fn() + Send + Sync>,
    after: Arc<dyn Fn() + Send + Sync>,
}

#[cfg(test)]
impl std::fmt::Debug for RecorderBlockingTestHook {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RecorderBlockingTestHook(..)")
    }
}

#[cfg(test)]
impl RecorderBlockingTestHook {
    fn run_before(&self) {
        (self.before)();
    }

    fn run_after(&self) {
        (self.after)();
    }
}

#[derive(Debug)]
struct RecorderLeaseFile {
    file: File,
    held: bool,
}

impl RecorderLeaseFile {
    fn new(file: File) -> Self {
        Self { file, held: false }
    }

    fn acquire(&mut self) -> std::io::Result<()> {
        fs2::FileExt::try_lock_exclusive(&self.file)?;
        self.held = true;
        Ok(())
    }
}

impl std::ops::Deref for RecorderLeaseFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl Write for RecorderLeaseFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.file.write(bytes)
    }

    fn write_vectored(&mut self, buffers: &[std::io::IoSlice<'_>]) -> std::io::Result<usize> {
        self.file.write_vectored(buffers)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Drop for RecorderLeaseFile {
    fn drop(&mut self) {
        if self.held {
            // A forked child can retain this open-file description until exec.
            // Closing only our descriptor would leave its flock alive. This
            // guard owns the lease; unacquired contenders must never unlock it.
            if fs2::FileExt::unlock(&self.file).is_err() {
                tracing::warn!("recorder lease unlock failed during owner drop");
            }
        }
    }
}

#[derive(Debug)]
struct AppendLogInner {
    // BufWriter flushes before dropping the guard and releasing its lease.
    writer: std::io::BufWriter<RecorderLeaseFile>,
    writer_failed: bool,
    repair_boundary: Option<AppendRepairBoundary>,
    // Keep rollover bound to the same directory opened and synced at startup.
    data_directory: CapDir,
    data_directory_sync: File,
    data_name: PathBuf,
    // A rename was attempted. Before more writes or checkpoint acknowledgements,
    // verify the writer's active name and durably settle the directory and state.
    // Partial-write repair must never clear an uncertain namespace transition.
    roll_pending: bool,
    // Added only after the successor descriptor is installed. Its timestamp is
    // assigned after directory sync; failed publication remains roll_pending.
    pending_seal: Option<SealedAppendLogMetadata>,
    // Field order keeps state authority alive through the writer's final flush.
    state_file: AppendLogStateFile,
    segment_id: u64,
    /// Ordinal of the first record in the active log (sealed segments hold
    /// everything before it).
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only the Unix-only roll_and_prune reads it")
    )]
    segment_base_ordinal: u64,
    /// UTF-8 file name of the active log; sealed segments are named after it.
    /// `None` disables rolling.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only the Unix-only roll_and_prune reads it")
    )]
    log_name: Option<String>,
    /// Last record of the newest sealed segment, reported while the active
    /// log is still empty after a roll.
    sealed_latest: Option<RecorderOffset>,
    active_started_at_ms: Option<u64>,
    sealed_metadata: Vec<SealedAppendLogMetadata>,
    next_offset: u64,
    next_ordinal: u64,
    latest_record_start: Option<u64>,
    checkpoints: HashMap<String, RecorderCheckpoint>,
    idempotency_cache: HashMap<String, CachedAppendReceipt>,
    idempotency_order: VecDeque<String>,
    last_error: Option<String>,
    #[cfg(test)]
    append_test_hook: Option<RecorderBlockingTestHook>,
    #[cfg(test)]
    checkpoint_test_hook: Option<RecorderBlockingTestHook>,
    #[cfg(test)]
    flush_test_hook: Option<RecorderBlockingTestHook>,
    #[cfg(all(test, unix))]
    prune_test_error_segment: Option<u64>,
}

/// Logical boundary preceding a batch which never obtained a receipt. Earlier
/// acknowledged records may still be buffered and must be flushed, not dropped.
#[derive(Debug, Clone, Copy)]
struct AppendRepairBoundary {
    next_offset: u64,
    next_ordinal: u64,
    latest_record_start: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersistedState {
    segment_id: u64,
    next_offset: u64,
    next_ordinal: u64,
    #[serde(deserialize_with = "deserialize_unique_checkpoints")]
    checkpoints: HashMap<String, RecorderCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sealed_metadata: Vec<SealedAppendLogMetadata>,
}

fn deserialize_unique_checkpoints<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, RecorderCheckpoint>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct UniqueCheckpoints;
    impl<'de> serde::de::Visitor<'de> for UniqueCheckpoints {
        type Value = HashMap<String, RecorderCheckpoint>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("unique checkpoint consumer identities")
        }
        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut checkpoints = HashMap::new();
            while let Some(key) = map.next_key::<String>()? {
                if checkpoints.contains_key(&key) {
                    return Err(serde::de::Error::custom(
                        "duplicate checkpoint consumer identity",
                    ));
                }
                checkpoints.insert(key, map.next_value()?);
            }
            Ok(checkpoints)
        }
    }
    deserializer.deserialize_map(UniqueCheckpoints)
}

/// Version-1 persisted-state budgets, independent of machine memory. Durable
/// consumers are never evicted to meet these limits; admission fails instead.
pub const RECORDER_STATE_MAX_BYTES_V1: usize = 16 * 1024 * 1024;
pub const RECORDER_STATE_MAX_CONSUMERS_V1: usize = 65_536;
pub const RECORDER_STATE_MAX_CONSUMER_BYTES_V1: usize = 1024;
pub const RECORDER_STATE_MAX_SCHEMA_BYTES_V1: usize = 128;
/// Seal-clock registry bound, also covered by the aggregate state byte budget.
pub const RECORDER_STATE_MAX_SEGMENTS_V1: usize = 4096;
#[cfg(unix)]
const RECORDER_AGE_PRUNE_BATCH: usize = 32;

fn state_limit(resource: &'static str, limit: usize) -> RecorderStorageError {
    RecorderStorageError::StateResourceLimit { resource, limit }
}

fn validate_checkpoint_state(checkpoint: &RecorderCheckpoint) -> Result<(), RecorderStorageError> {
    if checkpoint.consumer.0.len() > RECORDER_STATE_MAX_CONSUMER_BYTES_V1 {
        return Err(state_limit(
            "consumer_bytes",
            RECORDER_STATE_MAX_CONSUMER_BYTES_V1,
        ));
    }
    if checkpoint.schema_version.len() > RECORDER_STATE_MAX_SCHEMA_BYTES_V1 {
        return Err(state_limit(
            "schema_bytes",
            RECORDER_STATE_MAX_SCHEMA_BYTES_V1,
        ));
    }
    Ok(())
}

impl PersistedState {
    fn validate(&self) -> Result<(), RecorderStorageError> {
        if self.sealed_metadata.len() > RECORDER_STATE_MAX_SEGMENTS_V1 {
            return Err(state_limit(
                "sealed_segment_count",
                RECORDER_STATE_MAX_SEGMENTS_V1,
            ));
        }
        let mut previous_segment = None;
        for segment in &self.sealed_metadata {
            if segment.first_ordinal >= segment.end_ordinal
                || segment.bytes == 0
                || previous_segment.is_some_and(|previous| previous >= segment.segment_id)
                || segment.segment_id >= self.segment_id
            {
                return Err(RecorderStorageError::InvalidRequest {
                    message: "invalid recorder sealed-segment registry".to_string(),
                });
            }
            previous_segment = Some(segment.segment_id);
        }
        if self.checkpoints.len() > RECORDER_STATE_MAX_CONSUMERS_V1 {
            return Err(state_limit(
                "consumer_count",
                RECORDER_STATE_MAX_CONSUMERS_V1,
            ));
        }
        for (key, checkpoint) in &self.checkpoints {
            validate_checkpoint_state(checkpoint)?;
            if key != &checkpoint.consumer.0 {
                return Err(RecorderStorageError::InvalidRequest {
                    message: "persisted checkpoint identity mismatch".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Stable bytes for publication identity and exact retry reconciliation.
    /// Keep the runtime map unchanged; only the persisted object's key order
    /// is canonical. Existing state files with arbitrary key order still load.
    fn canonical_bytes(&self) -> Result<Vec<u8>, RecorderStorageError> {
        self.validate()?;
        struct BoundedStateBytes {
            bytes: Vec<u8>,
            exceeded: bool,
        }
        impl Write for BoundedStateBytes {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.len() > RECORDER_STATE_MAX_BYTES_V1 - self.bytes.len() {
                    self.exceeded = true;
                    return Err(std::io::Error::other("recorder state byte limit"));
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        #[derive(Serialize)]
        struct WireState<'a> {
            segment_id: u64,
            next_offset: u64,
            next_ordinal: u64,
            checkpoints: std::collections::BTreeMap<&'a str, &'a RecorderCheckpoint>,
            #[serde(skip_serializing_if = "Option::is_none")]
            active_started_at_ms: Option<u64>,
            #[serde(skip_serializing_if = "<[SealedAppendLogMetadata]>::is_empty")]
            sealed_metadata: &'a [SealedAppendLogMetadata],
        }

        let mut output = BoundedStateBytes {
            bytes: Vec::new(),
            exceeded: false,
        };
        let encoded = serde_json::to_writer_pretty(
            &mut output,
            &WireState {
                segment_id: self.segment_id,
                next_offset: self.next_offset,
                next_ordinal: self.next_ordinal,
                active_started_at_ms: self.active_started_at_ms,
                sealed_metadata: &self.sealed_metadata,
                checkpoints: self
                    .checkpoints
                    .iter()
                    .map(|(key, value)| (key.as_str(), value))
                    .collect(),
            },
        );
        if output.exceeded {
            return Err(state_limit("serialized_bytes", RECORDER_STATE_MAX_BYTES_V1));
        }
        encoded?;
        Ok(output.bytes)
    }
}

#[derive(Debug, Clone, Copy)]
struct ScanResult {
    valid_len: u64,
    valid_records: u64,
    latest_record_start: Option<u64>,
}

impl ScanResult {
    fn matches_persisted_state(self, persisted: &PersistedState) -> bool {
        persisted.next_offset == self.valid_len && persisted.next_ordinal == self.valid_records
    }
}

fn recover_checkpoints_from_scan(
    checkpoints: HashMap<String, RecorderCheckpoint>,
    recovered_segment_id: u64,
    base_ordinal: u64,
    scan: ScanResult,
) -> HashMap<String, RecorderCheckpoint> {
    checkpoints
        .into_iter()
        .filter_map(|(consumer, mut checkpoint)| {
            let within_scanned_log = scan.valid_records > 0
                && scan.valid_len > 0
                && checkpoint.upto_offset.ordinal >= base_ordinal
                && checkpoint.upto_offset.ordinal - base_ordinal < scan.valid_records
                && checkpoint.upto_offset.byte_offset < scan.valid_len;
            if !within_scanned_log {
                return None;
            }
            checkpoint.upto_offset.segment_id = recovered_segment_id;
            Some((consumer, checkpoint))
        })
        .collect()
}

impl AppendLogRecorderStorage {
    /// Open or create an append-log recorder backend.
    ///
    /// On Unix, the data descriptor holds a nonblocking exclusive writer lease
    /// until this backend is dropped. Competing opens fail with a retryable I/O
    /// error before tail recovery can inspect or truncate a live writer's log.
    /// A separate staging-name lease excludes writers sharing snapshot paths.
    /// Path aliases within this configuration are rejected before recovery.
    /// Role-neutral name leases also exclude cross-configuration data/state/
    /// staging collisions. Hard-link aliases across roles remain a separate
    /// inode-authority concern. This is not a security boundary for directories
    /// writable by an adversary.
    pub fn open(
        mut config: AppendLogStorageConfig,
    ) -> std::result::Result<Self, RecorderStorageError> {
        config.validate()?;
        // Path leases, the writer lock and directory sync are qualified only
        // on Unix (see RecorderBackendKind::platform_default). Refuse before
        // touching the filesystem: on Windows the path admission below failed
        // first, with "Incorrect function", so this refusal was never seen.
        if !cfg!(unix) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "the append-log recorder is qualified only on Unix; set storage.recorder_backend = \"rusqlite\"",
            )
            .into());
        }
        config.data_path = resolve_recorder_path(&config.data_path)?;
        config.state_path = resolve_recorder_path(&config.state_path)?;
        validate_recorder_paths(&config)?;
        ensure_durable_parent_chain(&config.data_path)?;
        ensure_durable_parent_chain(&config.state_path)?;
        validate_recorder_paths(&config)?;

        // The staging-name lease also excludes distinct logs that share state
        // or whose different state extensions produce the same staging path.
        let path_leases = acquire_recorder_path_leases(&config)?;
        // Creating lease directories can expose an initially absent Unicode
        // alias of the reserved namespace. Reject it before opening resources.
        validate_recorder_paths(&config)?;
        let mut state_file = AppendLogStateFile::open(&config.state_path)?;
        state_file.path_leases = path_leases;
        state_file.check_lock()?;
        validate_recorder_paths(&config)?;
        let (data_dir, data_name) = recorder_parent(&config.data_path)?;
        let mut options = recorder_open_options();
        options.create(true).read(true).append(true);
        let mut file = RecorderLeaseFile::new(data_dir.open_with(&data_name, &options)?.into_std());
        if !file.metadata()?.is_file() {
            return Err(invalid_recorder_path("data path is not a regular file"));
        }

        // Recovery may truncate a torn tail, so acquire authority before the
        // scan, not just before appending. BufWriter retains this exact guard;
        // its final flush precedes explicit unlock, even if a concurrent fork
        // keeps a duplicate descriptor alive. Initialization errors also unlock.
        // Unix flock is advisory and leaves independent indexer reads working.
        // Windows whole-file locks deny those reads; its writer authority needs
        // a separate protocol rather than silently breaking live observation.
        #[cfg(unix)]
        file.acquire()?;

        validate_recorder_paths(&config)?;

        // ft-tfxjg: Persist events.log inode and data directory entry at open time.
        // In configurations where data_path and state_path reside in disjoint directories,
        // state_file.directory_sync only fsyncs state_path's parent directory.
        // During subsequent append_batch calls, Fsync uses sync_data() (fdatasync) on
        // the events log file descriptor, flushing data blocks and size without modifying
        // the parent directory entry. Under held path leases and writer lock, the directory
        // entry is invariant across the lifetime of the writer. Syncing child inode first
        // and parent directory entry second establishes namespace durability prior to
        // append traffic without adding per-append directory sync overhead.
        file.file.sync_all()?;
        let data_dir_sync = open_directory_sync(&data_dir)?;
        let held_data_dir = CapMetadata::from_file(&data_dir_sync)?;
        let current_data_dir = data_dir.dir_metadata()?;
        if !held_data_dir.is_dir()
            || recorder_file_identity(&held_data_dir)? != recorder_file_identity(&current_data_dir)?
        {
            return Err(std::io::Error::other("recorder data directory identity changed").into());
        }
        sync_directory_file(&data_dir_sync)?;

        let persisted = state_file.load()?;
        let scan = scan_valid_prefix(&mut file.file)?;
        // Sealed segment names are the authority for where the active log's
        // ordinals start (ft-w1nas); without any, this is the legacy single log.
        let log_name = data_name.to_str().map(str::to_owned);
        let sealed = match &log_name {
            Some(name) => {
                match data_dir.remove_file(rolling_file_name(name)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                list_sealed_segments(&data_dir, name)?
            }
            None => Vec::new(),
        };
        let (recovered_segment_id, segment_base_ordinal) = match sealed.last() {
            Some(last) => (
                last.segment_id.checked_add(1).ok_or_else(|| {
                    RecorderStorageError::InvalidRequest {
                        message: "recorder segment identity exhausted".to_string(),
                    }
                })?,
                last.end_ordinal,
            ),
            None => (0, 0),
        };
        let recovered_next_ordinal = segment_base_ordinal
            .checked_add(scan.valid_records)
            .ok_or_else(|| RecorderStorageError::InvalidRequest {
                message: "recorder ordinal exhausted".to_string(),
            })?;
        let sealed_latest = match (sealed.last(), scan.valid_records) {
            (Some(last), 0) if last.end_ordinal > last.first_ordinal => {
                let mut read = recorder_open_options();
                read.read(true);
                let mut sealed_file = data_dir.open_with(&last.file_name, &read)?.into_std();
                // Sealed files were synced whole; a read-only scan that would
                // need to trim a tail just leaves the latest offset unknown.
                scan_valid_prefix(&mut sealed_file)
                    .ok()
                    .and_then(|scan| scan.latest_record_start)
                    .map(|byte_offset| RecorderOffset {
                        segment_id: last.segment_id,
                        byte_offset,
                        ordinal: last.end_ordinal - 1,
                    })
            }
            _ => None,
        };
        let state_matches_scan = if sealed.is_empty() {
            scan.matches_persisted_state(&persisted)
        } else {
            persisted.segment_id == recovered_segment_id
                && persisted.next_offset == scan.valid_len
                && persisted.next_ordinal == recovered_next_ordinal
        };

        let next_offset = if state_matches_scan {
            persisted.next_offset
        } else {
            scan.valid_len
        };

        let next_ordinal = if state_matches_scan {
            persisted.next_ordinal
        } else {
            recovered_next_ordinal
        };

        let segment_id = if state_matches_scan {
            persisted.segment_id
        } else {
            recovered_segment_id
        };

        // An active legacy segment starts its duration clock when first seen by
        // this writer. That may delay a roll, but never invents an earlier age.
        let active_started_at_ms = (scan.valid_records != 0).then(|| {
            if persisted.segment_id == recovered_segment_id {
                persisted.active_started_at_ms
            } else {
                None
            }
            .unwrap_or_else(crate::recording::epoch_ms_now)
        });
        // A crash before the roll's state publication leaves an unknown seal
        // age. Never reconstruct it from event timestamps or filesystem mtimes.
        let sealed_metadata = persisted
            .sealed_metadata
            .into_iter()
            .filter(|metadata| {
                metadata.sealed_at_ms != 0
                    && sealed
                        .binary_search_by_key(&metadata.segment_id, |segment| segment.segment_id)
                        .is_ok_and(|index| metadata.matches(&sealed[index]))
            })
            .collect();

        let checkpoints = if state_matches_scan {
            persisted.checkpoints
        } else {
            recover_checkpoints_from_scan(
                persisted.checkpoints,
                recovered_segment_id,
                segment_base_ordinal,
                scan,
            )
        };

        file.file.seek(SeekFrom::End(0))?;

        let inner = AppendLogInner {
            writer: std::io::BufWriter::new(file),
            writer_failed: false,
            repair_boundary: None,
            data_directory: data_dir,
            data_directory_sync: data_dir_sync,
            data_name,
            roll_pending: false,
            pending_seal: None,
            state_file,
            segment_id,
            segment_base_ordinal,
            log_name,
            sealed_latest,
            active_started_at_ms,
            sealed_metadata,
            next_offset,
            next_ordinal,
            latest_record_start: scan.latest_record_start,
            checkpoints,
            idempotency_cache: HashMap::new(),
            idempotency_order: VecDeque::new(),
            last_error: None,
            #[cfg(test)]
            append_test_hook: None,
            #[cfg(test)]
            checkpoint_test_hook: None,
            #[cfg(test)]
            flush_test_hook: None,
            #[cfg(all(test, unix))]
            prune_test_error_segment: None,
        };

        Ok(Self {
            config,
            retention: None,
            in_flight: Arc::new(AtomicUsize::new(0)),
            checkpoint_in_flight: Arc::new(AtomicUsize::new(0)),
            flush_in_flight: Arc::new(AtomicUsize::new(0)),
            inner: Arc::new(Mutex::new(inner)),
        })
    }

    /// Enable size-bounded rolling and deletion (ft-w1nas).
    #[must_use]
    pub fn with_retention(mut self, retention: AppendLogRetention) -> Self {
        self.retention = Some(retention);
        self
    }

    /// Run the configured time policy under the same owned writer authority as
    /// appends. Cancellation can stop admission/delivery, but cannot abandon an
    /// admitted rename or deletion. Flush and maintenance share one admission
    /// slot, so a timer cannot build an unbounded blocking-work backlog.
    pub async fn maintain_retention_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("retention", cx) {
            return Err(error);
        }
        #[cfg(unix)]
        {
            let Some(retention) = self.retention.filter(|policy| policy.has_time_policy()) else {
                return Ok(RecorderRetentionMaintenance::default());
            };
            let slot = self.try_acquire_flush_slot()?;
            let inner = Arc::clone(&self.inner);
            let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
                let _slot = slot;
                futures::executor::block_on(async move {
                    let settlement_cx = crate::cx::for_request();
                    let mut inner = inner
                        .lock_with_cx(&settlement_cx)
                        .await
                        .map_err(|_| recorder_blocking_runtime_error("retention"))?;
                    let result = Self::maintain_retention_with_clock(
                        &mut inner,
                        retention,
                        crate::recording::epoch_ms_now,
                    );
                    match &result {
                        Ok(_) => Self::clear_last_error(&mut inner),
                        Err(error) => Self::record_last_error(&mut inner, "retention", error),
                    }
                    result
                })
            })
            .await
            .map_err(|error| recorder_blocking_error("retention", error))?;
            deliver_owned_blocking_result("retention", cx, result)
        }
        #[cfg(not(unix))]
        Ok(RecorderRetentionMaintenance::default())
    }

    #[cfg(unix)]
    fn maintain_retention_with_clock(
        inner: &mut AppendLogInner,
        retention: AppendLogRetention,
        now: impl Fn() -> u64,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        if !retention.has_time_policy() {
            return Ok(RecorderRetentionMaintenance::default());
        }
        // A failed append can leave a torn tail. The ordinary owned repair
        // barrier settles it before maintenance inspects or changes the log.
        Self::repair_writer(inner)?;
        let report = Self::roll_and_prune_with_clock(inner, retention, &now)?;
        if report.rolled_segments != 0 || report.checkpoint_held {
            return Ok(report);
        }
        // No write or roll is required to expire a previously sealed prefix.
        Self::prune_sealed(inner, retention, now())
    }

    /// Seal the active log once it reaches the roll size, then delete the
    /// oldest sealed segments beyond the byte budget. Called with the inner
    /// lock held after a committed append. Namespace changes must settle before
    /// subsequent appends; a maintenance error never invalidates that prior batch.
    #[cfg(unix)]
    fn roll_and_prune(
        inner: &mut AppendLogInner,
        retention: AppendLogRetention,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        Self::roll_and_prune_with_clock(inner, retention, crate::recording::epoch_ms_now)
    }

    #[cfg(unix)]
    fn roll_and_prune_with_clock(
        inner: &mut AppendLogInner,
        retention: AppendLogRetention,
        now: impl Fn() -> u64,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        Self::settle_pending_roll_with_clock(inner, &now)?;
        let mut report = RecorderRetentionMaintenance::default();
        if inner.writer_failed || inner.repair_boundary.is_some() || !inner.checkpoints.is_empty() {
            report.checkpoint_held = !inner.checkpoints.is_empty();
            return Ok(report);
        }
        let duration_due = retention.roll_after_ms.is_some_and(|max_duration| {
            inner.active_started_at_ms.is_some_and(|started| {
                now()
                    .checked_sub(started)
                    .is_some_and(|age| age >= max_duration)
            })
        });
        if inner.next_offset == 0
            || (inner.next_offset < retention.roll_at_bytes.max(1) && !duration_due)
        {
            return Ok(report);
        }
        let Some(log_name) = inner.log_name.clone() else {
            return Ok(report);
        };
        // Keep the registry bounded without evicting clocks for retained data.
        // An eligible oldest prefix may free capacity before this new roll.
        if inner.sealed_metadata.len() >= RECORDER_STATE_MAX_SEGMENTS_V1 {
            report = Self::prune_sealed(inner, retention, now())?;
        }
        let next_segment_id = inner.segment_id.checked_add(1).ok_or_else(|| {
            RecorderStorageError::InvalidRequest {
                message: "recorder segment identity exhausted".to_string(),
            }
        })?;
        let seal = SealedAppendLogMetadata {
            segment_id: inner.segment_id,
            first_ordinal: inner.segment_base_ordinal,
            end_ordinal: inner.next_ordinal,
            bytes: inner.next_offset,
            // Admit the longest possible clock encoding before any rename.
            sealed_at_ms: u64::MAX,
        };
        let mut candidate = Self::state_snapshot(inner);
        candidate.segment_id = next_segment_id;
        candidate.next_offset = 0;
        candidate.active_started_at_ms = None;
        candidate.sealed_metadata.push(seal.clone());
        candidate.canonical_bytes()?;
        Self::check_active_writer_identity(inner)?;
        Self::flush_writer(inner)?;
        inner.writer.get_ref().sync_data()?;

        // Stage and lock the next active log before touching the current one.
        let rolling = rolling_file_name(&log_name);
        let mut options = recorder_open_options();
        options.create_new(true).read(true).append(true);
        let directory = &inner.data_directory;
        let mut next = RecorderLeaseFile::new(directory.open_with(&rolling, &options)?.into_std());
        if let Err(error) = next.acquire().and_then(|()| next.file.sync_all()) {
            drop(next);
            let _ = directory.remove_file(&rolling);
            return Err(error.into());
        }

        let sealed_name = sealed_segment_file_name(
            &log_name,
            inner.segment_id,
            inner.segment_base_ordinal,
            inner.next_ordinal,
        );
        // Even an error return can leave a rename applied. Keep this obligation
        // until exact inode/name checks and directory durability establish which
        // file the writer owns; generic buffered-write repair is insufficient.
        inner.roll_pending = true;
        if let Err(error) = directory.rename(&log_name, directory, &sealed_name) {
            drop(next);
            let _ = directory.remove_file(&rolling);
            return Err(error.into());
        }
        if let Err(error) = directory.rename(&rolling, directory, &log_name) {
            // Roll back only a demonstrably uninstalled successor. Never rename
            // over an active name whose replacement may already have succeeded.
            let active_absent = directory
                .symlink_metadata(&log_name)
                .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound);
            if active_absent
                && recorder_named_file_matches(directory, &rolling, &next.file)?
                && recorder_named_file_matches(
                    directory,
                    &sealed_name,
                    &inner.writer.get_ref().file,
                )?
            {
                let _ = directory.rename(&sealed_name, directory, &log_name);
            }
            drop(next);
            let _ = directory.remove_file(&rolling);
            return Err(error.into());
        }

        // Both names changed: install the new descriptor and counters BEFORE
        // any fallible sync/publication. Otherwise an error sends the next batch
        // into the sealed inode, past its frozen ordinal range.
        inner.sealed_latest = Self::latest_offset(inner);
        inner.writer = std::io::BufWriter::new(next);
        inner.segment_id = next_segment_id;
        inner.segment_base_ordinal = inner.next_ordinal;
        inner.next_offset = 0;
        inner.latest_record_start = None;
        inner.active_started_at_ms = None;
        inner.pending_seal = Some(seal);
        Self::settle_pending_roll_with_clock(inner, &now)?;
        report.rolled_segments = 1;

        // Registry-pressure pruning and post-roll pruning share this turn's
        // age budget. Byte-pressure deletions may conservatively consume that
        // allowance too; they must never reset it and double an age-only turn.
        let age_budget = RECORDER_AGE_PRUNE_BATCH.saturating_sub(
            usize::try_from(report.deleted_segments).unwrap_or(RECORDER_AGE_PRUNE_BATCH),
        );
        let pruned = Self::prune_sealed_with_age_budget(inner, retention, now(), age_budget)?;
        report.deleted_segments += pruned.deleted_segments;
        report.deleted_bytes = report.deleted_bytes.saturating_add(pruned.deleted_bytes);
        report.unknown_age_held |= pruned.unknown_age_held;
        Ok(report)
    }

    #[cfg(unix)]
    fn prune_sealed(
        inner: &mut AppendLogInner,
        retention: AppendLogRetention,
        now_ms: u64,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        Self::prune_sealed_with_age_budget(inner, retention, now_ms, RECORDER_AGE_PRUNE_BATCH)
    }

    #[cfg(unix)]
    fn prune_sealed_with_age_budget(
        inner: &mut AppendLogInner,
        retention: AppendLogRetention,
        now_ms: u64,
        age_budget: usize,
    ) -> Result<RecorderRetentionMaintenance, RecorderStorageError> {
        let mut report = RecorderRetentionMaintenance::default();
        // Every caller uses the same lease, writer and checkpoint gate. A seal
        // clock that has not completed state publication cannot authorize purge.
        if inner.roll_pending || inner.writer_failed || inner.repair_boundary.is_some() {
            return Err(RecorderStorageError::AppendLogNeedsRecovery);
        }
        if !inner.checkpoints.is_empty() {
            report.checkpoint_held = true;
            return Ok(report);
        }
        Self::check_active_writer_identity(inner)?;
        let Some(log_name) = inner.log_name.as_deref() else {
            return Ok(report);
        };
        let directory = &inner.data_directory;
        let sealed = list_sealed_segments(directory, log_name)?;
        // u128 keeps accounting exact even if a directory census contains file
        // lengths whose sum exceeds the u64 configuration domain.
        let mut total: u128 = sealed
            .iter()
            .map(|segment| u128::from(segment.bytes))
            .sum::<u128>()
            + u128::from(inner.next_offset);
        let mut age_deletions = 0;
        for oldest in sealed.iter().take(sealed.len().saturating_sub(1)) {
            let over_budget = total > u128::from(retention.max_total_bytes);
            let clock = inner
                .sealed_metadata
                .binary_search_by_key(&oldest.segment_id, |metadata| metadata.segment_id)
                .ok()
                .map(|index| &inner.sealed_metadata[index])
                .filter(|metadata| metadata.sealed_at_ms != 0 && metadata.matches(oldest));
            if !over_budget {
                let Some(max_age) = retention.max_age_ms else {
                    break;
                };
                let Some(metadata) = clock else {
                    report.unknown_age_held = true;
                    break;
                };
                if age_deletions >= age_budget
                    || !now_ms
                        .checked_sub(metadata.sealed_at_ms)
                        .is_some_and(|age| age >= max_age)
                {
                    break;
                }
                age_deletions += 1;
            }
            #[cfg(test)]
            if inner.prune_test_error_segment == Some(oldest.segment_id) {
                return Err(
                    std::io::Error::other("injected recorder segment deletion failure").into(),
                );
            }
            directory.remove_file(&oldest.file_name)?;
            // Retention ends the idempotency guarantee for these records.
            // Retire receipts immediately after each successful unlink: a later
            // deletion or directory-sync failure must not leave an earlier,
            // already-deleted batch eligible for a false replay acknowledgement.
            inner.idempotency_cache.retain(|_, cached| {
                oldest.segment_id < cached.response.first_offset.segment_id
                    || oldest.segment_id > cached.response.last_offset.segment_id
            });
            let retained_receipts = &inner.idempotency_cache;
            inner
                .idempotency_order
                .retain(|batch_id| retained_receipts.contains_key(batch_id));
            inner
                .sealed_metadata
                .retain(|metadata| metadata.segment_id != oldest.segment_id);
            total -= u128::from(oldest.bytes);
            report.deleted_segments += 1;
            report.deleted_bytes = report.deleted_bytes.saturating_add(oldest.bytes);
            tracing::info!(
                event = "recorder_segment_pruned",
                segment_id = oldest.segment_id,
                first_ordinal = oldest.first_ordinal,
                end_ordinal = oldest.end_ordinal,
                bytes = oldest.bytes,
                reason = if over_budget {
                    "byte_budget"
                } else {
                    "sealed_age"
                },
                "Pruned oldest recorder segment"
            );
        }
        if report.deleted_segments != 0 {
            sync_directory_file(&inner.data_directory_sync)?;
            Self::persist_state(inner)?;
        }
        Ok(report)
    }

    fn check_active_writer_identity(inner: &AppendLogInner) -> Result<(), RecorderStorageError> {
        inner.state_file.check_lock()?;
        if !recorder_named_file_matches(
            &inner.data_directory,
            &inner.data_name,
            &inner.writer.get_ref().file,
        )? {
            return Err(RecorderStorageError::AppendLogNeedsRecovery);
        }
        Ok(())
    }

    fn settle_pending_roll(inner: &mut AppendLogInner) -> Result<(), RecorderStorageError> {
        Self::settle_pending_roll_with_clock(inner, crate::recording::epoch_ms_now)
    }

    fn settle_pending_roll_with_clock(
        inner: &mut AppendLogInner,
        now: impl Fn() -> u64,
    ) -> Result<(), RecorderStorageError> {
        if !inner.roll_pending {
            return Ok(());
        }
        Self::check_active_writer_identity(inner)?;
        sync_directory_file(&inner.data_directory_sync)?;
        if let Some(mut seal) = inner.pending_seal.take() {
            // Only the durable completed namespace transition starts its age.
            // Keep this in memory on publication failure; roll_pending prevents
            // using it until a later publication succeeds. A crash instead
            // recovers the sealed file with unknown age from its filename.
            seal.sealed_at_ms = now();
            // epoch_ms_now uses zero when SystemTime is unavailable/before the
            // epoch. Promoting that sentinel would expire fresh data as soon
            // as the clock recovered. Leave this segment's age unknown instead.
            if seal.sealed_at_ms != 0 {
                inner.sealed_metadata.push(seal);
            }
        }
        Self::persist_state(inner)?;
        inner.roll_pending = false;
        Ok(())
    }

    /// Sealed segments beside the active log, oldest first.
    ///
    /// # Errors
    /// Returns an error when the recorder directory cannot be listed.
    pub fn sealed_segments(
        &self,
    ) -> std::result::Result<Vec<SealedAppendLogSegment>, RecorderStorageError> {
        let (directory, name) = recorder_parent(&self.config.data_path)?;
        match name.to_str() {
            Some(log_name) => list_sealed_segments(&directory, log_name),
            None => Ok(Vec::new()),
        }
    }

    fn try_acquire_slot(&self) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
        try_acquire_owned_bounded_slot(&self.in_flight, self.config.queue_capacity)
    }

    fn try_acquire_checkpoint_slot(
        &self,
    ) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
        try_acquire_owned_bounded_slot(&self.checkpoint_in_flight, 1)
    }

    fn try_acquire_flush_slot(
        &self,
    ) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
        try_acquire_owned_bounded_slot(&self.flush_in_flight, 1)
    }

    fn persist_state(inner: &AppendLogInner) -> std::result::Result<(), RecorderStorageError> {
        inner.state_file.write(&Self::state_snapshot(inner))
    }

    fn state_snapshot(inner: &AppendLogInner) -> PersistedState {
        PersistedState {
            segment_id: inner.segment_id,
            next_offset: inner.next_offset,
            next_ordinal: inner.next_ordinal,
            checkpoints: inner.checkpoints.clone(),
            active_started_at_ms: inner.active_started_at_ms,
            sealed_metadata: inner.sealed_metadata.clone(),
        }
    }

    fn latest_offset(inner: &AppendLogInner) -> Option<RecorderOffset> {
        let Some(byte_offset) = inner.latest_record_start else {
            return inner.sealed_latest.clone();
        };
        Some(RecorderOffset {
            segment_id: inner.segment_id,
            byte_offset,
            ordinal: inner.next_ordinal.checked_sub(1)?,
        })
    }

    /// Return the append-log data file path.
    pub fn data_path(&self) -> &Path {
        &self.config.data_path
    }

    fn clear_last_error(inner: &mut AppendLogInner) {
        inner.last_error = None;
    }

    fn ensure_writer_healthy(inner: &AppendLogInner) -> Result<(), RecorderStorageError> {
        if inner.writer_failed {
            return Err(RecorderStorageError::AppendLogNeedsRecovery);
        }
        Ok(())
    }

    fn flush_writer(inner: &mut AppendLogInner) -> Result<(), RecorderStorageError> {
        Self::ensure_writer_healthy(inner)?;
        if inner.writer.flush().is_err() {
            inner.writer_failed = true;
            return Err(RecorderStorageError::AppendLogNeedsRecovery);
        }
        Ok(())
    }

    fn repair_writer(inner: &mut AppendLogInner) -> Result<(), RecorderStorageError> {
        Self::settle_pending_roll(inner)?;
        if !inner.writer_failed {
            return Ok(());
        }
        let repaired = (|| -> Result<(), RecorderStorageError> {
            Self::check_active_writer_identity(inner)?;
            // BufWriter retains the unwritten remainder after flush errors.
            // Settle it before truncation so acknowledged, buffered records
            // before the failed batch are preserved. Never discard its buffer.
            inner.writer.flush()?;
            if let Some(boundary) = inner.repair_boundary {
                if inner.writer.get_ref().metadata()?.len() < boundary.next_offset {
                    return Err(RecorderStorageError::AppendLogNeedsRecovery);
                }
                // Exclusive writer ownership and the inner mutex remain held.
                // Only the unreceipted batch suffix can be removed here.
                inner.writer.get_ref().set_len(boundary.next_offset)?;
                inner.next_offset = boundary.next_offset;
                inner.next_ordinal = boundary.next_ordinal;
                inner.latest_record_start = boundary.latest_record_start;
            }
            if inner.writer.get_ref().metadata()?.len() != inner.next_offset {
                return Err(RecorderStorageError::AppendLogNeedsRecovery);
            }
            inner.writer.get_ref().sync_data()?;
            Self::persist_state(inner)?;
            Ok(())
        })();
        if repaired.is_err() {
            // Retain both quarantine and boundary even after partial repair;
            // the next owned attempt must establish durability again.
            return Err(RecorderStorageError::AppendLogNeedsRecovery);
        }
        inner.repair_boundary = None;
        inner.writer_failed = false;
        Ok(())
    }

    fn record_last_error(
        inner: &mut AppendLogInner,
        operation: &'static str,
        err: &RecorderStorageError,
    ) {
        if matches!(
            err.class(),
            RecorderStorageErrorClass::TerminalData | RecorderStorageErrorClass::TerminalConfig
        ) {
            return;
        }
        inner.last_error = Some(format!(
            "{operation} failed (class={:?}): {err}",
            err.class()
        ));
    }

    fn ensure_cached_response_durability(
        inner: &mut AppendLogInner,
        response: &mut AppendResponse,
        required_durability: DurabilityLevel,
    ) -> std::result::Result<(), RecorderStorageError> {
        if response.committed_durability.satisfies(required_durability) {
            return Ok(());
        }

        match required_durability {
            DurabilityLevel::Enqueued => {}
            DurabilityLevel::Appended => {
                Self::flush_writer(inner)?;
            }
            DurabilityLevel::Fsync => {
                Self::flush_writer(inner)?;
                inner.writer.get_ref().sync_data()?;
                Self::persist_state(inner)?;
            }
        }

        response.committed_durability = required_durability;
        response.committed_at_ms = crate::recording::epoch_ms_now();
        Ok(())
    }

    async fn append_batch_on_blocking_thread(
        &self,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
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

        let AppendRequest {
            batch_id,
            events,
            required_durability,
            producer_ts_ms: _producer_ts_ms,
        } = req;

        let mut encoded = Vec::with_capacity(events.len());
        let mut total_bytes = 0usize;
        for event in events {
            let payload = serde_json::to_vec(&event)?;
            if payload.len() > u32::MAX as usize {
                return Err(RecorderStorageError::InvalidRequest {
                    message: format!("record payload too large: {} bytes", payload.len()),
                });
            }
            total_bytes = total_bytes
                .checked_add(payload.len().saturating_add(4))
                .ok_or_else(|| RecorderStorageError::InvalidRequest {
                    message: "batch byte size overflow".to_string(),
                })?;
            encoded.push(payload);
        }
        if total_bytes > self.config.max_batch_bytes {
            return Err(RecorderStorageError::InvalidRequest {
                message: format!(
                    "batch bytes {} exceeds max {}",
                    total_bytes, self.config.max_batch_bytes
                ),
            });
        }
        let request_digest_sha256 =
            digest_serialized_event_payloads(encoded.iter().map(Vec::as_slice));

        // Caller cancellation controls the wait for the blocking result, not
        // settlement of an admitted append. Use an independent live context
        // for per-backend serialization so the owned closure always reaches a
        // terminal result and releases its admission guard.
        let settlement_cx = crate::cx::for_request();
        let mut inner = self
            .inner
            .lock_with_cx(&settlement_cx)
            .await
            .map_err(|_| recorder_blocking_runtime_error("append_batch"))?;

        #[cfg(test)]
        let append_test_hook = inner.append_test_hook.clone();
        #[cfg(test)]
        if let Some(hook) = &append_test_hook {
            hook.run_before();
        }

        let result = (|| -> std::result::Result<AppendResponse, RecorderStorageError> {
            if let Some(mut existing) = inner.idempotency_cache.get(&batch_id).cloned() {
                if existing.request_digest_sha256 != request_digest_sha256 {
                    return Err(RecorderStorageError::IdempotencyConflict {
                        batch_id: batch_id.clone(),
                    });
                }
                if existing.response.was_idempotent_replay {
                    return Err(RecorderStorageError::CorruptCachedReplayReceipt {
                        batch_id: batch_id.clone(),
                    });
                }
                Self::repair_writer(&mut inner)?;
                Self::ensure_cached_response_durability(
                    &mut inner,
                    &mut existing.response,
                    required_durability,
                )?;
                inner.idempotency_cache.insert(batch_id, existing.clone());
                existing.response.was_idempotent_replay = true;
                return Ok(existing.response);
            }

            // Validate admission against the boundary repair would restore,
            // before allowing repair to change any bytes for this request.
            let base_offset = inner
                .repair_boundary
                .map_or(inner.next_offset, |b| b.next_offset);
            let base_ordinal = inner
                .repair_boundary
                .map_or(inner.next_ordinal, |b| b.next_ordinal);
            let next_offset = base_offset.checked_add(total_bytes as u64).ok_or_else(|| {
                RecorderStorageError::InvalidRequest {
                    message: "recorder byte offset exhausted".to_string(),
                }
            })?;
            let next_ordinal = base_ordinal
                .checked_add(encoded.len() as u64)
                .ok_or_else(|| RecorderStorageError::InvalidRequest {
                    message: "recorder ordinal exhausted".to_string(),
                })?;
            let active_started_at_ms = inner
                .active_started_at_ms
                .unwrap_or_else(crate::recording::epoch_ms_now);
            // The first accepted batch also establishes this active segment's
            // duration clock. Admit its canonical state before touching bytes.
            if next_offset.to_string().len() != base_offset.to_string().len()
                || next_ordinal.to_string().len() != base_ordinal.to_string().len()
                || inner.active_started_at_ms.is_none()
            {
                PersistedState {
                    next_offset,
                    next_ordinal,
                    active_started_at_ms: Some(active_started_at_ms),
                    ..Self::state_snapshot(&inner)
                }
                .canonical_bytes()?;
            }
            Self::repair_writer(&mut inner)?;
            let first_offset = RecorderOffset {
                segment_id: inner.segment_id,
                byte_offset: inner.next_offset,
                ordinal: inner.next_ordinal,
            };
            let mut last_offset = first_offset.clone();
            let repair_boundary = AppendRepairBoundary {
                next_offset: inner.next_offset,
                next_ordinal: inner.next_ordinal,
                latest_record_start: inner.latest_record_start,
            };

            for payload in encoded {
                let payload_len = payload.len();
                let record_start = inner.next_offset;
                let ordinal = inner.next_ordinal;
                // Either write_all can have emitted a partial record before
                // returning an error. Never append more bytes after that tear.
                let written = inner
                    .writer
                    .write_all(&(payload_len as u32).to_le_bytes())
                    .and_then(|()| inner.writer.write_all(&payload));
                if written.is_err() {
                    inner.writer_failed = true;
                    inner.repair_boundary = Some(repair_boundary);
                    return Err(RecorderStorageError::AppendLogNeedsRecovery);
                }
                inner.next_offset += 4 + payload_len as u64;
                inner.next_ordinal += 1;
                inner.latest_record_start = Some(record_start);
                last_offset = RecorderOffset {
                    segment_id: inner.segment_id,
                    byte_offset: record_start,
                    ordinal,
                };
            }
            inner.active_started_at_ms = Some(active_started_at_ms);

            let mut response = AppendResponse {
                backend: RecorderBackendKind::AppendLog,
                accepted_count: last_offset
                    .ordinal
                    .saturating_sub(first_offset.ordinal)
                    .saturating_add(1) as usize,
                first_offset,
                last_offset,
                committed_durability: DurabilityLevel::Enqueued,
                committed_at_ms: crate::recording::epoch_ms_now(),
                was_idempotent_replay: false,
            };

            // Every record is now accepted by the writer. Retain its identity
            // before any flush, sync, or state save can fail: a retry must
            // upgrade this receipt, not append the same events a second time.
            inner.idempotency_cache.insert(
                batch_id.clone(),
                CachedAppendReceipt {
                    request_digest_sha256: request_digest_sha256.clone(),
                    response: response.clone(),
                },
            );
            inner.idempotency_order.push_back(batch_id.clone());
            while inner.idempotency_cache.len() > self.config.max_idempotency_entries {
                if let Some(evict) = inner.idempotency_order.pop_front() {
                    inner.idempotency_cache.remove(&evict);
                }
            }
            Self::ensure_cached_response_durability(
                &mut inner,
                &mut response,
                required_durability,
            )?;
            inner.idempotency_cache.insert(
                batch_id,
                CachedAppendReceipt {
                    request_digest_sha256,
                    response: response.clone(),
                },
            );
            Ok(response)
        })();

        #[cfg(test)]
        if let Some(hook) = &append_test_hook {
            hook.run_after();
        }

        match result {
            Ok(response) => {
                Self::clear_last_error(&mut inner);
                #[cfg(unix)]
                if let Some(retention) = self.retention
                    && !response.was_idempotent_replay
                {
                    // The batch is committed; a failed roll only postpones
                    // retention and is retried after the next fresh append.
                    // A replay must not roll a pending backlog and prune the
                    // very records whose cached receipt it is returning.
                    if let Err(err) = Self::roll_and_prune(&mut inner, retention) {
                        tracing::warn!(error = %err, "recorder append-log roll failed");
                        Self::record_last_error(&mut inner, "append_log_roll", &err);
                    }
                }
                Ok(response)
            }
            Err(err) => {
                Self::record_last_error(&mut inner, "append_batch", &err);
                Err(err)
            }
        }
    }

    async fn commit_checkpoint_on_blocking_thread(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        let settlement_cx = crate::cx::for_request();
        let mut inner = self
            .inner
            .lock_with_cx(&settlement_cx)
            .await
            .map_err(|_| recorder_blocking_runtime_error("commit_checkpoint"))?;

        #[cfg(test)]
        let checkpoint_test_hook = inner.checkpoint_test_hook.clone();
        #[cfg(test)]
        if let Some(hook) = &checkpoint_test_hook {
            hook.run_before();
        }

        let result = (|| -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
            Self::settle_pending_roll(&mut inner)?;
            Self::ensure_writer_healthy(&inner)?;
            validate_checkpoint_state(&checkpoint)?;
            let key = checkpoint.consumer.0.clone();
            if !inner.checkpoints.contains_key(&key)
                && inner.checkpoints.len() >= RECORDER_STATE_MAX_CONSUMERS_V1
            {
                return Err(state_limit(
                    "consumer_count",
                    RECORDER_STATE_MAX_CONSUMERS_V1,
                ));
            }
            let outcome = match inner.checkpoints.get(&key) {
                Some(existing) if checkpoint.upto_offset.ordinal < existing.upto_offset.ordinal => {
                    return Err(RecorderStorageError::CheckpointRegression {
                        consumer: key,
                        current_ordinal: existing.upto_offset.ordinal,
                        attempted_ordinal: checkpoint.upto_offset.ordinal,
                    });
                }
                Some(existing)
                    if checkpoint.upto_offset.ordinal == existing.upto_offset.ordinal =>
                {
                    CheckpointCommitOutcome::NoopAlreadyAdvanced
                }
                _ => CheckpointCommitOutcome::Advanced,
            };

            if outcome == CheckpointCommitOutcome::Advanced {
                // Once rename has been attempted its outcome can be uncertain.
                // Retain the proposed checkpoint in that case so a later call
                // cannot overwrite potentially published progress with a lower
                // ordinal. Equal retries below must re-establish durability.
                let mut persisted = Self::state_snapshot(&inner);
                persisted.checkpoints.insert(key, checkpoint);
                let publication = inner.state_file.write(&persisted);
                if let Err(err) = publication {
                    if matches!(
                        &err,
                        RecorderStorageError::StatePublication {
                            may_be_published: true,
                            ..
                        }
                    ) {
                        inner.checkpoints = persisted.checkpoints;
                    }
                    return Err(err);
                }
                inner.checkpoints = persisted.checkpoints;
            } else {
                // Includes retries after a lost publication acknowledgement.
                // Noop refers to logical progress, not an exemption from sync.
                Self::persist_state(&inner)?;
            }

            Ok(outcome)
        })();

        #[cfg(test)]
        if let Some(hook) = &checkpoint_test_hook {
            hook.run_after();
        }

        match result {
            Ok(outcome) => {
                Self::clear_last_error(&mut inner);
                Ok(outcome)
            }
            Err(err) => {
                Self::record_last_error(&mut inner, "commit_checkpoint", &err);
                Err(err)
            }
        }
    }

    async fn flush_on_blocking_thread(
        inner: Arc<Mutex<AppendLogInner>>,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        // Caller cancellation controls the wait for admission, not settlement of
        // an already-admitted storage effect. Use a live infrastructure context
        // for the serialization lock so a mid-flight caller cancellation cannot
        // strand the owned blocking closure before it reaches a terminal result.
        let settlement_cx = crate::cx::for_request();
        let mut inner = inner
            .lock_with_cx(&settlement_cx)
            .await
            .map_err(|_| recorder_blocking_runtime_error("flush"))?;

        #[cfg(test)]
        let flush_test_hook = inner.flush_test_hook.clone();
        #[cfg(test)]
        if let Some(hook) = &flush_test_hook {
            hook.run_before();
        }

        let result = (|| -> std::result::Result<FlushStats, RecorderStorageError> {
            // Shutdown may be the next operation after a transient write
            // failure. Reconcile under the same owned writer authority rather
            // than requiring another event to make buffered receipts durable.
            Self::repair_writer(&mut inner)?;
            Self::flush_writer(&mut inner)?;
            if mode == FlushMode::Durable {
                inner.writer.get_ref().sync_data()?;
            }
            Self::persist_state(&inner)?;
            Ok(FlushStats {
                backend: RecorderBackendKind::AppendLog,
                flushed_at_ms: crate::recording::epoch_ms_now(),
                latest_offset: Self::latest_offset(&inner),
            })
        })();

        #[cfg(test)]
        if let Some(hook) = &flush_test_hook {
            hook.run_after();
        }

        match result {
            Ok(stats) => {
                Self::clear_last_error(&mut inner);
                Ok(stats)
            }
            Err(err) => {
                Self::record_last_error(&mut inner, "flush", &err);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
struct InFlightGuard<'a> {
    counter: &'a AtomicUsize,
}

#[cfg(test)]
impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct OwnedInFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for OwnedInFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
fn try_acquire_bounded_slot(
    counter: &AtomicUsize,
    capacity: usize,
) -> std::result::Result<InFlightGuard<'_>, RecorderStorageError> {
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
            Ok(_) => return Ok(InFlightGuard { counter }),
            Err(observed) => current = observed,
        }
    }
}

fn try_acquire_owned_bounded_slot(
    counter: &Arc<AtomicUsize>,
    capacity: usize,
) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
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
                return Ok(OwnedInFlightGuard {
                    counter: Arc::clone(counter),
                });
            }
            Err(observed) => current = observed,
        }
    }
}

impl RecorderStorage for AppendLogRecorderStorage {
    fn backend_kind(&self) -> RecorderBackendKind {
        RecorderBackendKind::AppendLog
    }

    fn append_log_data_path(&self) -> Option<&Path> {
        Some(&self.config.data_path)
    }

    async fn append_batch(
        &self,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        let slot = self.try_acquire_slot()?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            futures::executor::block_on(storage.append_batch_on_blocking_thread(req))
        })
        .await
        .map_err(|_| recorder_blocking_runtime_error("append_batch"))?
    }

    async fn append_batch_with_cx(
        &self,
        cx: &crate::cx::Cx,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("append_batch", cx) {
            return Err(error);
        }
        let slot = self.try_acquire_slot()?;
        let storage = self.clone();
        let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            futures::executor::block_on(storage.append_batch_on_blocking_thread(req))
        })
        .await
        .map_err(|error| recorder_blocking_error("append_batch", error))?;
        deliver_owned_blocking_result("append_batch", cx, result)
    }

    async fn flush(
        &self,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        let flush_slot = self.try_acquire_flush_slot()?;
        let inner = Arc::clone(&self.inner);
        crate::runtime_async::spawn_blocking(move || {
            let _flush_slot = flush_slot;
            futures::executor::block_on(Self::flush_on_blocking_thread(inner, mode))
        })
        .await
        .map_err(|_| recorder_blocking_runtime_error("flush"))?
    }

    async fn flush_with_cx(
        &self,
        cx: &crate::cx::Cx,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("flush", cx) {
            return Err(error);
        }
        let flush_slot = self.try_acquire_flush_slot()?;
        let inner = Arc::clone(&self.inner);
        let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _flush_slot = flush_slot;
            futures::executor::block_on(Self::flush_on_blocking_thread(inner, mode))
        })
        .await
        .map_err(|error| recorder_blocking_error("flush", error))?;
        deliver_owned_blocking_result("flush", cx, result)
    }

    async fn read_checkpoint(
        &self,
        consumer: &CheckpointConsumerId,
    ) -> std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        let inner = self.inner.lock().await;
        Ok(inner.checkpoints.get(&consumer.0).cloned())
    }

    async fn commit_checkpoint(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        let slot = self.try_acquire_checkpoint_slot()?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            futures::executor::block_on(storage.commit_checkpoint_on_blocking_thread(checkpoint))
        })
        .await
        .map_err(|_| recorder_blocking_runtime_error("commit_checkpoint"))?
    }

    async fn commit_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("commit_checkpoint", cx) {
            return Err(error);
        }
        let slot = self.try_acquire_checkpoint_slot()?;
        let storage = self.clone();
        let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            futures::executor::block_on(storage.commit_checkpoint_on_blocking_thread(checkpoint))
        })
        .await
        .map_err(|error| recorder_blocking_error("commit_checkpoint", error))?;
        deliver_owned_blocking_result("commit_checkpoint", cx, result)
    }

    async fn health(&self) -> RecorderStorageHealth {
        let inner = self.inner.lock().await;
        RecorderStorageHealth {
            backend: RecorderBackendKind::AppendLog,
            degraded: inner.last_error.is_some(),
            queue_depth: self.in_flight.load(Ordering::Acquire),
            queue_capacity: self.config.queue_capacity,
            latest_offset: Self::latest_offset(&inner),
            last_error: inner.last_error.clone(),
        }
    }

    async fn lag_metrics(&self) -> std::result::Result<RecorderStorageLag, RecorderStorageError> {
        let inner = self.inner.lock().await;
        let latest = Self::latest_offset(&inner);
        let latest_ordinal = latest.as_ref().map_or(0, |o| o.ordinal);

        let mut consumers = Vec::with_capacity(inner.checkpoints.len());
        for checkpoint in inner.checkpoints.values() {
            consumers.push(RecorderConsumerLag {
                consumer: checkpoint.consumer.clone(),
                offsets_behind: latest_ordinal.saturating_sub(checkpoint.upto_offset.ordinal),
            });
        }
        consumers.sort_by(|a, b| a.consumer.0.cmp(&b.consumer.0));

        Ok(RecorderStorageLag {
            latest_offset: latest,
            consumers,
        })
    }
}

/// Rusqlite-backed recorder storage and event reader.
#[derive(Clone)]
pub struct RusqliteRecorderStorage {
    config: RusqliteStorageConfig,
    retention: Option<RusqliteRetention>,
    in_flight: Arc<AtomicUsize>,
    checkpoint_in_flight: Arc<AtomicUsize>,
    flush_in_flight: Arc<AtomicUsize>,
    read_in_flight: Arc<AtomicUsize>,
    inner: Arc<Mutex<RusqliteInner>>,
}

struct RusqliteInner {
    conn: Connection,
    last_error: Option<String>,
    #[cfg(test)]
    append_test_hook: Option<RecorderBlockingTestHook>,
    #[cfg(test)]
    checkpoint_test_hook: Option<RecorderBlockingTestHook>,
    #[cfg(test)]
    flush_test_hook: Option<RecorderBlockingTestHook>,
}

impl std::fmt::Debug for RusqliteRecorderStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RusqliteRecorderStorage")
            .field("db_path", &self.config.db_path)
            .field("retention", &self.retention)
            .field("queue_capacity", &self.config.queue_capacity)
            .field("in_flight", &self.in_flight.load(Ordering::Relaxed))
            .field(
                "checkpoint_in_flight",
                &self.checkpoint_in_flight.load(Ordering::Relaxed),
            )
            .field(
                "flush_in_flight",
                &self.flush_in_flight.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl RusqliteRecorderStorage {
    // One read may occupy the blocking pool while waiting for this backend's
    // single connection. Admission is owned through settlement, even when the
    // caller cancels; excess diagnostics cannot accumulate blocked workers.
    async fn read_on_worker<T, F>(
        &self,
        cx: Option<&crate::cx::Cx>,
        operation: &'static str,
        read: F,
    ) -> Result<T, RecorderStorageError>
    where
        T: Send + 'static,
        F: FnOnce(&RusqliteInner) -> Result<T, RecorderStorageError> + Send + 'static,
    {
        if let Some(error) = cx.and_then(|cx| recorder_pre_cancelled_error(operation, cx)) {
            return Err(error);
        }
        let slot = try_acquire_owned_bounded_slot(&self.read_in_flight, 1)?;
        let inner = Arc::clone(&self.inner);
        let work = move || {
            let _slot = slot;
            futures::executor::block_on(async move {
                let settlement_cx = crate::cx::for_request();
                let inner = inner
                    .lock_with_cx(&settlement_cx)
                    .await
                    .map_err(|_| recorder_blocking_runtime_error(operation))?;
                read(&inner)
            })
        };
        if let Some(cx) = cx {
            let result = crate::runtime_async::spawn_blocking_with_cx(cx, work)
                .await
                .map_err(|error| recorder_blocking_error(operation, error))?;
            deliver_owned_blocking_result(operation, cx, result)
        } else {
            crate::runtime_async::spawn_blocking(work)
                .await
                .map_err(|_| recorder_blocking_runtime_error(operation))?
        }
    }

    async fn health_on_worker(&self, cx: Option<&crate::cx::Cx>) -> RecorderStorageHealth {
        let result = self
            .read_on_worker(cx, "health", |inner| {
                Ok((
                    sqlite_latest_storage_offset(&inner.conn)?,
                    inner.last_error.clone(),
                ))
            })
            .await;
        let (latest_offset, last_error) = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let diagnostic = match &error {
                    RecorderStorageError::BlockingOperation { .. }
                    | RecorderStorageError::QueueFull { .. } => error.to_string(),
                    _ => format!("health failed (class={:?})", error.class()),
                };
                (None, Some(diagnostic))
            }
        };
        RecorderStorageHealth {
            backend: RecorderBackendKind::Rusqlite,
            degraded: last_error.is_some(),
            queue_depth: self.in_flight.load(Ordering::Acquire),
            queue_capacity: self.config.queue_capacity,
            latest_offset,
            last_error,
        }
    }

    /// Open or create a rusqlite recorder backend.
    pub fn open(config: RusqliteStorageConfig) -> std::result::Result<Self, RecorderStorageError> {
        config.validate()?;
        ensure_parent_dir(&config.db_path)?;
        let conn = Connection::open(&config.db_path).map_err(sqlite_error)?;
        configure_rusqlite_durability(&conn)?;
        initialize_rusqlite_schema(&conn)?;
        Ok(Self {
            config,
            retention: None,
            in_flight: Arc::new(AtomicUsize::new(0)),
            checkpoint_in_flight: Arc::new(AtomicUsize::new(0)),
            flush_in_flight: Arc::new(AtomicUsize::new(0)),
            inner: Arc::new(Mutex::new(RusqliteInner {
                conn,
                last_error: None,
                #[cfg(test)]
                append_test_hook: None,
                #[cfg(test)]
                checkpoint_test_hook: None,
                #[cfg(test)]
                flush_test_hook: None,
            })),
            read_in_flight: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Enable the byte budget (ft-pod45o); see [`RusqliteRetention`].
    #[must_use]
    pub fn with_retention(mut self, retention: RusqliteRetention) -> Self {
        self.retention = Some(retention);
        self
    }

    /// Return a reader over this storage's event stream.
    pub fn event_reader(&self) -> RusqliteEventReader {
        RusqliteEventReader::new(self.config.db_path.clone())
    }

    fn try_acquire_slot(&self) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
        try_acquire_owned_bounded_slot(&self.in_flight, self.config.queue_capacity)
    }

    fn try_acquire_checkpoint_slot(
        &self,
    ) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
        try_acquire_owned_bounded_slot(&self.checkpoint_in_flight, 1)
    }

    fn try_acquire_flush_slot(
        &self,
    ) -> std::result::Result<OwnedInFlightGuard, RecorderStorageError> {
        try_acquire_owned_bounded_slot(&self.flush_in_flight, 1)
    }

    fn clear_last_error(inner: &mut RusqliteInner) {
        inner.last_error = None;
    }

    fn record_last_error(
        inner: &mut RusqliteInner,
        operation: &'static str,
        err: &RecorderStorageError,
    ) {
        if matches!(
            err.class(),
            RecorderStorageErrorClass::TerminalData | RecorderStorageErrorClass::TerminalConfig
        ) {
            return;
        }
        inner.last_error = Some(format!(
            "{operation} failed (class={:?}): {err}",
            err.class()
        ));
    }

    fn cached_response(
        conn: &Connection,
        batch_id: &str,
    ) -> std::result::Result<Option<CachedAppendReceipt>, RecorderStorageError> {
        let response_json = conn
            .query_row(
                "SELECT response_json FROM recorder_batches WHERE batch_id = ?1",
                params![batch_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(sqlite_error)?;
        let receipt = response_json
            .map(|json| {
                let wire = serde_json::from_str::<CachedAppendReceiptWire>(&json).map_err(
                    |error| RecorderStorageError::CorruptCachedReceiptEncoding {
                        batch_id: batch_id.to_string(),
                        reason: format!(
                            "receipt JSON matched neither the current nor legacy schema: {error}"
                        ),
                    },
                )?;
                let (request_digest_sha256, response) = match wire {
                    CachedAppendReceiptWire::Current(receipt) => {
                        (Some(receipt.request_digest_sha256), receipt.response)
                    }
                    CachedAppendReceiptWire::Legacy(response) => (None, response),
                };
                if response.backend != RecorderBackendKind::Rusqlite {
                    return Err(RecorderStorageError::CorruptCachedResponse {
                        batch_id: batch_id.to_string(),
                        expected_backend: RecorderBackendKind::Rusqlite,
                        actual_backend: response.backend,
                    });
                }
                if response.was_idempotent_replay {
                    return Err(RecorderStorageError::CorruptCachedReplayReceipt {
                        batch_id: batch_id.to_string(),
                    });
                }
                let receipt_i64 = |value: u64, field: &str| {
                    i64::try_from(value).map_err(|_| {
                        RecorderStorageError::CorruptCachedReceiptEncoding {
                            batch_id: batch_id.to_string(),
                            reason: format!("{field} value {value} exceeds SQLite INTEGER range"),
                        }
                    })
                };
                let first_ordinal = receipt_i64(response.first_offset.ordinal, "first ordinal")?;
                let last_ordinal = receipt_i64(response.last_offset.ordinal, "last ordinal")?;
                let mut statement = conn
                    .prepare(
                        "SELECT ordinal, segment_id, byte_offset, payload_json
                         FROM recorder_events
                         WHERE batch_id = ?1 AND ordinal BETWEEN ?2 AND ?3
                         ORDER BY ordinal ASC",
                    )
                    .map_err(sqlite_error)?;
                let rows = statement
                    .query_map(params![batch_id, first_ordinal, last_ordinal], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(sqlite_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(sqlite_error)?;
                let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
                    return Err(RecorderStorageError::CorruptCachedReceiptEncoding {
                        batch_id: batch_id.to_string(),
                        reason: "receipt has no committed event rows".to_string(),
                    });
                };
                if response.accepted_count != rows.len() {
                    return Err(RecorderStorageError::CorruptCachedReceiptEncoding {
                        batch_id: batch_id.to_string(),
                        reason: format!(
                            "receipt accepted_count {} does not match {} committed events",
                            response.accepted_count,
                            rows.len()
                        ),
                    });
                }
                let expected_first = (
                    first_ordinal,
                    receipt_i64(response.first_offset.segment_id, "first segment_id")?,
                    receipt_i64(response.first_offset.byte_offset, "first byte_offset")?,
                );
                let expected_last = (
                    last_ordinal,
                    receipt_i64(response.last_offset.segment_id, "last segment_id")?,
                    receipt_i64(response.last_offset.byte_offset, "last byte_offset")?,
                );
                let actual_first = (first.0, first.1, first.2);
                let actual_last = (last.0, last.1, last.2);
                if actual_first != expected_first || actual_last != expected_last {
                    return Err(RecorderStorageError::CorruptCachedReceiptEncoding {
                        batch_id: batch_id.to_string(),
                        reason: "receipt offsets do not match the committed event range"
                            .to_string(),
                    });
                }
                for (index, row) in rows.iter().enumerate() {
                    let index = i64::try_from(index).map_err(|_| {
                        RecorderStorageError::CorruptCachedReceiptEncoding {
                            batch_id: batch_id.to_string(),
                            reason: "committed event count cannot fit in i64".to_string(),
                        }
                    })?;
                    if row.0
                        != first_ordinal.checked_add(index).ok_or_else(|| {
                            RecorderStorageError::CorruptCachedReceiptEncoding {
                                batch_id: batch_id.to_string(),
                                reason: "committed event ordinal range overflowed".to_string(),
                            }
                        })?
                    {
                        return Err(RecorderStorageError::CorruptCachedReceiptEncoding {
                            batch_id: batch_id.to_string(),
                            reason: "committed event ordinals are not contiguous".to_string(),
                        });
                    }
                }
                let stored_digest = digest_serialized_event_payloads(
                    rows.iter().map(|(_, _, _, payload)| payload.as_bytes()),
                );
                let request_digest_sha256 =
                    request_digest_sha256.unwrap_or_else(|| stored_digest.clone());
                let canonical_digest = request_digest_sha256.len() == 64
                    && request_digest_sha256
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
                if !canonical_digest {
                    return Err(RecorderStorageError::CorruptCachedReceiptEncoding {
                        batch_id: batch_id.to_string(),
                        reason: "request digest is not 64 lowercase hexadecimal bytes".to_string(),
                    });
                }
                if request_digest_sha256 != stored_digest {
                    return Err(RecorderStorageError::CorruptCachedReceiptEncoding {
                        batch_id: batch_id.to_string(),
                        reason: "request digest does not match the committed event payloads"
                            .to_string(),
                    });
                }
                Ok(CachedAppendReceipt {
                    request_digest_sha256,
                    response,
                })
            })
            .transpose()?;
        Ok(receipt)
    }

    fn update_cached_response(
        conn: &Connection,
        batch_id: &str,
        receipt: &CachedAppendReceipt,
    ) -> std::result::Result<(), RecorderStorageError> {
        if receipt.response.was_idempotent_replay {
            return Err(RecorderStorageError::CorruptCachedReplayReceipt {
                batch_id: batch_id.to_string(),
            });
        }
        let response_json = serde_json::to_string(receipt)?;
        conn.execute(
            "UPDATE recorder_batches
             SET response_json = ?2, committed_at_ms = ?3
             WHERE batch_id = ?1",
            params![
                batch_id,
                response_json,
                u64_to_sql_i64(receipt.response.committed_at_ms, "committed_at_ms")?,
            ],
        )
        .map_err(sqlite_error)?;
        Ok(())
    }

    async fn append_batch_on_blocking_thread(
        &self,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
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

        let AppendRequest {
            batch_id,
            events,
            required_durability,
            producer_ts_ms: _producer_ts_ms,
        } = req;

        let mut encoded = Vec::with_capacity(events.len());
        let mut total_bytes = 0usize;
        for event in events {
            let payload = serde_json::to_string(&event)?;
            total_bytes = total_bytes
                .checked_add(payload.len().saturating_add(4))
                .ok_or_else(|| RecorderStorageError::InvalidRequest {
                    message: "batch byte size overflow".to_string(),
                })?;
            encoded.push((event, payload));
        }
        if total_bytes > self.config.max_batch_bytes {
            return Err(RecorderStorageError::InvalidRequest {
                message: format!(
                    "batch bytes {} exceeds max {}",
                    total_bytes, self.config.max_batch_bytes
                ),
            });
        }
        let request_digest_sha256 =
            digest_serialized_event_payloads(encoded.iter().map(|(_, payload)| payload.as_bytes()));

        let settlement_cx = crate::cx::for_request();
        let mut inner = self
            .inner
            .lock_with_cx(&settlement_cx)
            .await
            .map_err(|_| recorder_blocking_runtime_error("append_batch"))?;

        #[cfg(test)]
        let append_test_hook = inner.append_test_hook.clone();
        #[cfg(test)]
        if let Some(hook) = &append_test_hook {
            hook.run_before();
        }

        let result = (|| -> std::result::Result<AppendResponse, RecorderStorageError> {
            if let Some(mut existing) = Self::cached_response(&inner.conn, &batch_id)? {
                if existing.request_digest_sha256 != request_digest_sha256 {
                    return Err(RecorderStorageError::IdempotencyConflict {
                        batch_id: batch_id.clone(),
                    });
                }
                if !existing
                    .response
                    .committed_durability
                    .satisfies(required_durability)
                {
                    existing.response.committed_durability = required_durability;
                    existing.response.committed_at_ms = crate::recording::epoch_ms_now();
                    Self::update_cached_response(&inner.conn, &batch_id, &existing)?;
                }
                existing.response.was_idempotent_replay = true;
                return Ok(existing.response);
            }

            let head = sqlite_head_offset(&inner.conn)?;
            let transaction = inner.conn.transaction().map_err(sqlite_error)?;
            let first_offset = head.clone();
            let mut next_ordinal = head.ordinal;
            let mut next_byte_offset = head.byte_offset;
            let mut last_offset = first_offset.clone();
            let committed_at_ms = crate::recording::epoch_ms_now();

            for (event, payload) in encoded {
                let payload_bytes = payload.len() as u64;
                let offset = RecorderOffset {
                    segment_id: 0,
                    byte_offset: next_byte_offset,
                    ordinal: next_ordinal,
                };
                transaction
                    .execute(
                        "INSERT INTO recorder_events (
                             ordinal, segment_id, byte_offset, payload_json, payload_bytes,
                             event_id, pane_id, schema_version, recorded_at_ms, batch_id, inserted_at_ms
                         )
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![
                            u64_to_sql_i64(offset.ordinal, "ordinal")?,
                            u64_to_sql_i64(offset.segment_id, "segment_id")?,
                            u64_to_sql_i64(offset.byte_offset, "byte_offset")?,
                            payload,
                            u64_to_sql_i64(payload_bytes, "payload_bytes")?,
                            event.event_id.as_str(),
                            u64_to_sql_i64(event.pane_id, "pane_id")?,
                            event.schema_version.as_str(),
                            u64_to_sql_i64(event.recorded_at_ms, "recorded_at_ms")?,
                            batch_id.as_str(),
                            u64_to_sql_i64(committed_at_ms, "inserted_at_ms")?,
                        ],
                    )
                    .map_err(sqlite_error)?;
                last_offset = offset;
                next_ordinal = next_ordinal.saturating_add(1);
                next_byte_offset = next_byte_offset.saturating_add(payload_bytes.saturating_add(4));
            }

            let response = AppendResponse {
                backend: RecorderBackendKind::Rusqlite,
                accepted_count: last_offset
                    .ordinal
                    .saturating_sub(first_offset.ordinal)
                    .saturating_add(1) as usize,
                first_offset,
                last_offset,
                committed_durability: required_durability,
                committed_at_ms,
                was_idempotent_replay: false,
            };
            let receipt = CachedAppendReceipt {
                request_digest_sha256,
                response: response.clone(),
            };
            let response_json = serde_json::to_string(&receipt)?;
            transaction
                .execute(
                    "INSERT INTO recorder_batches (batch_id, response_json, committed_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![
                        batch_id.as_str(),
                        response_json,
                        u64_to_sql_i64(committed_at_ms, "committed_at_ms")?,
                    ],
                )
                .map_err(sqlite_error)?;
            evict_rusqlite_receipts(&transaction, self.config.max_idempotency_entries)?;
            transaction.commit().map_err(sqlite_error)?;
            Ok(response)
        })();

        #[cfg(test)]
        if let Some(hook) = &append_test_hook {
            hook.run_after();
        }

        match result {
            Ok(response) => {
                Self::clear_last_error(&mut inner);
                if let Some(retention) = self.retention
                    && !response.was_idempotent_replay
                {
                    // The batch is committed; a failed prune only postpones
                    // retention and is retried after the next append.
                    if let Err(err) = prune_rusqlite_recorder(
                        &mut inner.conn,
                        retention,
                        response.first_offset.ordinal,
                    ) {
                        tracing::warn!(error = %err, "recorder rusqlite retention failed");
                        Self::record_last_error(&mut inner, "rusqlite_retention", &err);
                    }
                }
                Ok(response)
            }
            Err(err) => {
                Self::record_last_error(&mut inner, "append_batch", &err);
                Err(err)
            }
        }
    }

    async fn commit_checkpoint_on_blocking_thread(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        let settlement_cx = crate::cx::for_request();
        let mut inner = self
            .inner
            .lock_with_cx(&settlement_cx)
            .await
            .map_err(|_| recorder_blocking_runtime_error("commit_checkpoint"))?;

        #[cfg(test)]
        let checkpoint_test_hook = inner.checkpoint_test_hook.clone();
        #[cfg(test)]
        if let Some(hook) = &checkpoint_test_hook {
            hook.run_before();
        }

        let result = (|| -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
            // The async mutex covers this instance only. Acquire SQLite writer
            // authority before reading so another connection cannot advance the
            // checkpoint between our comparison and upsert (or noop receipt).
            let transaction = inner
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(sqlite_error)?;
            let existing = read_sqlite_checkpoint(&transaction, &checkpoint.consumer)?;
            let outcome = match existing {
                Some(existing) if checkpoint.upto_offset.ordinal < existing.upto_offset.ordinal => {
                    return Err(RecorderStorageError::CheckpointRegression {
                        consumer: checkpoint.consumer.0.clone(),
                        current_ordinal: existing.upto_offset.ordinal,
                        attempted_ordinal: checkpoint.upto_offset.ordinal,
                    });
                }
                Some(existing)
                    if checkpoint.upto_offset.ordinal == existing.upto_offset.ordinal =>
                {
                    CheckpointCommitOutcome::NoopAlreadyAdvanced
                }
                _ => CheckpointCommitOutcome::Advanced,
            };

            if outcome == CheckpointCommitOutcome::Advanced {
                transaction
                    .execute(
                        "INSERT INTO recorder_checkpoints (
                             consumer, segment_id, byte_offset, ordinal,
                             schema_version, committed_at_ms
                         )
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT(consumer) DO UPDATE SET
                             segment_id = excluded.segment_id,
                             byte_offset = excluded.byte_offset,
                             ordinal = excluded.ordinal,
                             schema_version = excluded.schema_version,
                             committed_at_ms = excluded.committed_at_ms",
                        params![
                            checkpoint.consumer.0,
                            u64_to_sql_i64(checkpoint.upto_offset.segment_id, "segment_id")?,
                            u64_to_sql_i64(checkpoint.upto_offset.byte_offset, "byte_offset")?,
                            u64_to_sql_i64(checkpoint.upto_offset.ordinal, "ordinal")?,
                            checkpoint.schema_version,
                            u64_to_sql_i64(checkpoint.committed_at_ms, "committed_at_ms")?,
                        ],
                    )
                    .map_err(sqlite_error)?;
            }
            transaction.commit().map_err(sqlite_error)?;
            Ok(outcome)
        })();

        #[cfg(test)]
        if let Some(hook) = &checkpoint_test_hook {
            hook.run_after();
        }

        match result {
            Ok(outcome) => {
                Self::clear_last_error(&mut inner);
                Ok(outcome)
            }
            Err(err) => {
                Self::record_last_error(&mut inner, "commit_checkpoint", &err);
                Err(err)
            }
        }
    }

    async fn flush_on_blocking_thread(
        inner: Arc<Mutex<RusqliteInner>>,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        // An admitted SQLite flush remains owned even when the caller
        // stops waiting. Do not let caller cancellation abort the per-backend
        // serialization acquire and leave the closure with an unknown lifetime.
        let settlement_cx = crate::cx::for_request();
        let mut inner = inner
            .lock_with_cx(&settlement_cx)
            .await
            .map_err(|_| recorder_blocking_runtime_error("flush"))?;

        #[cfg(test)]
        let flush_test_hook = inner.flush_test_hook.clone();
        #[cfg(test)]
        if let Some(hook) = &flush_test_hook {
            hook.run_before();
        }

        let result = (|| -> std::result::Result<FlushStats, RecorderStorageError> {
            if mode == FlushMode::Durable {
                inner
                    .conn
                    .execute_batch("PRAGMA wal_checkpoint(FULL);")
                    .map_err(sqlite_error)?;
            }
            Ok(FlushStats {
                backend: RecorderBackendKind::Rusqlite,
                flushed_at_ms: crate::recording::epoch_ms_now(),
                latest_offset: sqlite_latest_storage_offset(&inner.conn)?,
            })
        })();

        #[cfg(test)]
        if let Some(hook) = &flush_test_hook {
            hook.run_after();
        }

        match result {
            Ok(stats) => {
                Self::clear_last_error(&mut inner);
                Ok(stats)
            }
            Err(err) => {
                Self::record_last_error(&mut inner, "flush", &err);
                Err(err)
            }
        }
    }
}

impl RecorderStorage for RusqliteRecorderStorage {
    fn backend_kind(&self) -> RecorderBackendKind {
        RecorderBackendKind::Rusqlite
    }

    async fn append_batch(
        &self,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        let slot = self.try_acquire_slot()?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            futures::executor::block_on(storage.append_batch_on_blocking_thread(req))
        })
        .await
        .map_err(|_| recorder_blocking_runtime_error("append_batch"))?
    }

    async fn append_batch_with_cx(
        &self,
        cx: &crate::cx::Cx,
        req: AppendRequest,
    ) -> std::result::Result<AppendResponse, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("append_batch", cx) {
            return Err(error);
        }
        let slot = self.try_acquire_slot()?;
        let storage = self.clone();
        let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            futures::executor::block_on(storage.append_batch_on_blocking_thread(req))
        })
        .await
        .map_err(|error| recorder_blocking_error("append_batch", error))?;
        deliver_owned_blocking_result("append_batch", cx, result)
    }

    async fn flush(
        &self,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        let flush_slot = self.try_acquire_flush_slot()?;
        let inner = Arc::clone(&self.inner);
        crate::runtime_async::spawn_blocking(move || {
            let _flush_slot = flush_slot;
            futures::executor::block_on(Self::flush_on_blocking_thread(inner, mode))
        })
        .await
        .map_err(|_| recorder_blocking_runtime_error("flush"))?
    }

    async fn flush_with_cx(
        &self,
        cx: &crate::cx::Cx,
        mode: FlushMode,
    ) -> std::result::Result<FlushStats, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("flush", cx) {
            return Err(error);
        }
        let flush_slot = self.try_acquire_flush_slot()?;
        let inner = Arc::clone(&self.inner);
        let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _flush_slot = flush_slot;
            futures::executor::block_on(Self::flush_on_blocking_thread(inner, mode))
        })
        .await
        .map_err(|error| recorder_blocking_error("flush", error))?;
        deliver_owned_blocking_result("flush", cx, result)
    }

    async fn read_checkpoint(
        &self,
        consumer: &CheckpointConsumerId,
    ) -> std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        let consumer = consumer.clone();
        self.read_on_worker(None, "read_checkpoint", move |inner| {
            read_sqlite_checkpoint(&inner.conn, &consumer)
        })
        .await
    }

    async fn read_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        consumer: &CheckpointConsumerId,
    ) -> Result<Option<RecorderCheckpoint>, RecorderStorageError> {
        let consumer = consumer.clone();
        self.read_on_worker(Some(cx), "read_checkpoint", move |inner| {
            read_sqlite_checkpoint(&inner.conn, &consumer)
        })
        .await
    }

    async fn commit_checkpoint(
        &self,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        let slot = self.try_acquire_checkpoint_slot()?;
        let storage = self.clone();
        crate::runtime_async::spawn_blocking(move || {
            let _slot = slot;
            futures::executor::block_on(storage.commit_checkpoint_on_blocking_thread(checkpoint))
        })
        .await
        .map_err(|_| recorder_blocking_runtime_error("commit_checkpoint"))?
    }

    async fn commit_checkpoint_with_cx(
        &self,
        cx: &crate::cx::Cx,
        checkpoint: RecorderCheckpoint,
    ) -> std::result::Result<CheckpointCommitOutcome, RecorderStorageError> {
        if let Some(error) = recorder_pre_cancelled_error("commit_checkpoint", cx) {
            return Err(error);
        }
        let slot = self.try_acquire_checkpoint_slot()?;
        let storage = self.clone();
        let result = crate::runtime_async::spawn_blocking_with_cx(cx, move || {
            let _slot = slot;
            futures::executor::block_on(storage.commit_checkpoint_on_blocking_thread(checkpoint))
        })
        .await
        .map_err(|error| recorder_blocking_error("commit_checkpoint", error))?;
        deliver_owned_blocking_result("commit_checkpoint", cx, result)
    }

    async fn health(&self) -> RecorderStorageHealth {
        self.health_on_worker(None).await
    }

    async fn health_with_cx(&self, cx: &crate::cx::Cx) -> RecorderStorageHealth {
        self.health_on_worker(Some(cx)).await
    }

    async fn lag_metrics(&self) -> std::result::Result<RecorderStorageLag, RecorderStorageError> {
        self.read_on_worker(None, "lag_metrics", |inner| {
            sqlite_recorder_lag(&inner.conn)
        })
        .await
    }

    async fn lag_metrics_with_cx(
        &self,
        cx: &crate::cx::Cx,
    ) -> Result<RecorderStorageLag, RecorderStorageError> {
        self.read_on_worker(Some(cx), "lag_metrics", |inner| {
            sqlite_recorder_lag(&inner.conn)
        })
        .await
    }
}

fn sqlite_recorder_lag(conn: &Connection) -> Result<RecorderStorageLag, RecorderStorageError> {
    let latest = sqlite_latest_storage_offset(conn)?;
    let latest_ordinal = latest.as_ref().map_or(0, |o| o.ordinal);
    let mut stmt = conn
        .prepare(
            "SELECT consumer, segment_id, byte_offset, ordinal, schema_version, committed_at_ms
                 FROM recorder_checkpoints
                 ORDER BY consumer ASC",
        )
        .map_err(sqlite_error)?;
    let mut rows = stmt.query([]).map_err(sqlite_error)?;
    let mut consumers = Vec::new();
    while let Some(row) = rows.next().map_err(sqlite_error)? {
        let checkpoint = sqlite_checkpoint_from_row(row)?;
        consumers.push(RecorderConsumerLag {
            consumer: checkpoint.consumer,
            offsets_behind: latest_ordinal.saturating_sub(checkpoint.upto_offset.ordinal),
        });
    }
    Ok(RecorderStorageLag {
        latest_offset: latest,
        consumers,
    })
}

/// Reader over a rusqlite recorder event stream.
#[derive(Debug, Clone)]
pub struct RusqliteEventReader {
    db_path: PathBuf,
    snapshot: Option<Arc<RusqliteReadSnapshot>>,
}

impl RusqliteEventReader {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            snapshot: None,
        }
    }

    /// Open a finite-head, read-only transaction with bounded JSON allocation.
    ///
    /// Unlike the live reader returned by `new`, all cursors share the captured
    /// database view. The caller must bound the number of rows it consumes.
    /// SQLite's own value limit is set before schema reads, and actual payload
    /// byte lengths are checked before copying JSON into Rust. A progress hook
    /// makes database work cancellation-aware. Run this on a blocking worker.
    pub fn open_bounded_with_cx(
        cx: &crate::cx::Cx,
        db_path: PathBuf,
        max_record_payload_bytes: u64,
    ) -> std::result::Result<Self, EventCursorError> {
        sqlite_snapshot_checkpoint(cx)?;
        if max_record_payload_bytes == 0
            || max_record_payload_bytes
                > crate::tuning_config::IngestTuning::DEFAULT_MAX_RECORD_PAYLOAD_BYTES as u64
        {
            return Err(sqlite_snapshot_unavailable("rusqlite_invalid_read_limit"));
        }
        // SQLITE_OPEN_NOFOLLOW refuses a symlink anywhere in the filename, not
        // only the leaf, so an ordinary ancestor alias (macOS's /tmp and /var,
        // a symlinked home) failed every bounded read. Resolve the parent once;
        // the leaf is still never followed, and a symlink raced into the
        // resolved path still fails SQLite's open.
        let db_path = recorder_path_with_resolved_parent(&db_path)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        // SQLite's VFS open precedes its progress handler. Reject ordinary
        // FIFO/device/symlink inputs before that potentially blocking operation.
        let (directory, name) = recorder_parent(&db_path)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        if !metadata.is_file() {
            return Err(sqlite_snapshot_unavailable("rusqlite_nonregular_source"));
        }
        let source_identity = recorder_file_identity(&metadata)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_identity_unavailable"))?;
        let conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        // Leave finite space for the remaining columns in SQLite's encoded row.
        // This prevents even a dishonest payload_bytes column or an oversized
        // schema value from bypassing the Rust-side allocation guard.
        let sqlite_value_limit = i32::try_from(max_record_payload_bytes + 64 * 1024)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_invalid_read_limit"))?;
        conn.set_limit(
            rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
            sqlite_value_limit,
        )
        .map_err(|_| sqlite_snapshot_unavailable("rusqlite_read_limit_unavailable"))?;
        conn.busy_timeout(std::time::Duration::ZERO)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        let progress_cx = cx.clone();
        conn.progress_handler(1_000, Some(move || progress_cx.checkpoint().is_err()))
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        conn.pragma_update(None, "trusted_schema", false)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_unavailable"))?;
        conn.execute_batch("BEGIN DEFERRED")
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_snapshot_unavailable"))?;
        // Require the indexed table shape used by the recorder. A view or an
        // unindexed ordinal column could turn one bounded page into a full scan.
        let indexed_table: bool = conn
            .query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM pragma_table_list
                     WHERE schema = 'main' AND name = 'recorder_events' AND type = 'table'
                 ) AND EXISTS (
                     SELECT 1 FROM pragma_table_info('recorder_events')
                     WHERE name = 'ordinal' AND upper(type) = 'INTEGER' AND pk = 1
                 ) AND (
                     SELECT COUNT(*) FROM pragma_table_info('recorder_events') WHERE pk > 0
                 ) = 1 AND NOT EXISTS (
                     SELECT 1 FROM pragma_index_list('recorder_events') WHERE origin = 'pk'
                 )",
                [],
                |row| row.get(0),
            )
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_invalid_schema"))?;
        if !indexed_table {
            return Err(sqlite_snapshot_unavailable("rusqlite_invalid_schema"));
        }
        conn.prepare(
            "SELECT ordinal, segment_id, byte_offset, payload_json, payload_bytes
             FROM recorder_events LIMIT 0",
        )
        .map_err(|_| sqlite_snapshot_unavailable("rusqlite_invalid_schema"))?;
        let head = match sqlite_last_record(&conn)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_invalid_head"))?
        {
            Some((last, payload_bytes)) => {
                if payload_bytes > max_record_payload_bytes {
                    return Err(sqlite_snapshot_corrupt(
                        last,
                        "rusqlite_record_payload_limit",
                    ));
                }
                sqlite_snapshot_next_offset(&last, payload_bytes)?
            }
            None => RecorderOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 0,
            },
        };
        let (named_directory, named_leaf) = recorder_parent(&db_path)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_changed"))?;
        let named = named_directory
            .symlink_metadata(&named_leaf)
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_source_changed"))?;
        if !named.is_file()
            || recorder_file_identity(&named)
                .map_err(|_| sqlite_snapshot_unavailable("rusqlite_identity_unavailable"))?
                != source_identity
        {
            return Err(sqlite_snapshot_unavailable("rusqlite_source_changed"));
        }
        sqlite_snapshot_checkpoint(cx)?;
        Ok(Self {
            db_path,
            snapshot: Some(Arc::new(RusqliteReadSnapshot {
                conn: std::sync::Mutex::new(conn),
                head,
                max_record_payload_bytes,
                cx: cx.clone(),
            })),
        })
    }

    fn open_connection(&self) -> std::result::Result<Connection, EventCursorError> {
        let conn = Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| {
                EventCursorError::Unavailable(format!(
                    "failed to open existing rusqlite recorder DB {} read-only: {err}",
                    self.db_path.display()
                ))
            })?;
        conn.prepare(
            "SELECT ordinal, segment_id, byte_offset, payload_json, payload_bytes
             FROM recorder_events
             LIMIT 0",
        )
        .map_err(|err| {
            EventCursorError::Unavailable(format!(
                "rusqlite recorder DB {} is missing the required recorder_events schema: {err}",
                self.db_path.display()
            ))
        })?;
        Ok(conn)
    }
}

impl RecorderEventReader for RusqliteEventReader {
    fn open_cursor(
        &self,
        from: RecorderOffset,
    ) -> std::result::Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        self.open_cursor_at_ordinal(from.ordinal)
    }

    fn open_cursor_at_ordinal(
        &self,
        target_ordinal: u64,
    ) -> std::result::Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        if let Some(snapshot) = &self.snapshot {
            sqlite_snapshot_checkpoint(&snapshot.cx)?;
            if target_ordinal > snapshot.head.ordinal {
                return Err(sqlite_snapshot_unavailable(
                    "rusqlite_ordinal_beyond_snapshot",
                ));
            }
            let next_offset = if target_ordinal == snapshot.head.ordinal {
                snapshot.head.clone()
            } else {
                let conn = snapshot
                    .conn
                    .lock()
                    .map_err(|_| sqlite_snapshot_unavailable("rusqlite_read_lock_poisoned"))?;
                sqlite_cursor_start(&conn, target_ordinal)
                    .map_err(|_| sqlite_snapshot_unavailable("rusqlite_cursor_unavailable"))?
            };
            return Ok(Box::new(RusqliteSnapshotCursor {
                snapshot: Arc::clone(snapshot),
                next_offset,
            }));
        }
        let conn = self.open_connection()?;
        let start = sqlite_cursor_start(&conn, target_ordinal)?;
        Ok(Box::new(RusqliteCursor {
            conn,
            next_offset: start,
        }))
    }

    fn head_offset(&self) -> std::result::Result<RecorderOffset, EventCursorError> {
        if let Some(snapshot) = &self.snapshot {
            sqlite_snapshot_checkpoint(&snapshot.cx)?;
            return Ok(snapshot.head.clone());
        }
        let conn = self.open_connection()?;
        sqlite_head_offset(&conn).map_err(|err| EventCursorError::Unavailable(err.to_string()))
    }
}

struct RusqliteReadSnapshot {
    conn: std::sync::Mutex<Connection>,
    head: RecorderOffset,
    max_record_payload_bytes: u64,
    cx: crate::cx::Cx,
}

impl std::fmt::Debug for RusqliteReadSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RusqliteReadSnapshot")
            .field("head", &self.head)
            .field("max_record_payload_bytes", &self.max_record_payload_bytes)
            .finish_non_exhaustive()
    }
}

fn sqlite_snapshot_unavailable(reason: &'static str) -> EventCursorError {
    EventCursorError::Unavailable(reason.to_string())
}

fn sqlite_snapshot_corrupt(offset: RecorderOffset, reason: &'static str) -> EventCursorError {
    EventCursorError::Corrupt {
        offset,
        reason: reason.to_string(),
    }
}

fn sqlite_snapshot_checkpoint(cx: &crate::cx::Cx) -> Result<(), EventCursorError> {
    cx.checkpoint()
        .map_err(|_| sqlite_snapshot_unavailable("rusqlite_read_cancelled"))
}

fn sqlite_snapshot_next_offset(
    offset: &RecorderOffset,
    payload_bytes: u64,
) -> Result<RecorderOffset, EventCursorError> {
    Ok(RecorderOffset {
        segment_id: offset.segment_id,
        byte_offset: offset
            .byte_offset
            .checked_add(4)
            .and_then(|value| value.checked_add(payload_bytes))
            .ok_or_else(|| sqlite_snapshot_corrupt(offset.clone(), "rusqlite_offset_exhausted"))?,
        ordinal: offset
            .ordinal
            .checked_add(1)
            .ok_or_else(|| sqlite_snapshot_corrupt(offset.clone(), "rusqlite_ordinal_exhausted"))?,
    })
}

struct RusqliteSnapshotCursor {
    snapshot: Arc<RusqliteReadSnapshot>,
    next_offset: RecorderOffset,
}

impl RecorderEventCursor for RusqliteSnapshotCursor {
    fn next_batch(&mut self, max: usize) -> Result<Vec<CursorRecord>, EventCursorError> {
        sqlite_snapshot_checkpoint(&self.snapshot.cx)?;
        if max == 0 || self.next_offset.ordinal >= self.snapshot.head.ordinal {
            return Ok(Vec::new());
        }
        let conn = self
            .snapshot
            .conn
            .lock()
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_read_lock_poisoned"))?;
        let mut stmt = conn
            .prepare(
                "SELECT ordinal, segment_id, byte_offset, payload_bytes,
                        length(CAST(payload_json AS BLOB)),
                        CASE WHEN length(CAST(payload_json AS BLOB)) <= ?3
                             THEN payload_json ELSE NULL END
                 FROM recorder_events
                 WHERE ordinal >= ?1 AND ordinal <= ?2
                 ORDER BY ordinal ASC LIMIT ?4",
            )
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_query_failed"))?;
        let mut rows = stmt
            .query(params![
                i64::try_from(self.next_offset.ordinal)
                    .map_err(|_| sqlite_snapshot_unavailable("rusqlite_invalid_ordinal"))?,
                i64::try_from(self.snapshot.head.ordinal - 1)
                    .map_err(|_| sqlite_snapshot_unavailable("rusqlite_invalid_ordinal"))?,
                self.snapshot.max_record_payload_bytes as i64,
                max.min(256) as i64,
            ])
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_query_failed"))?;
        let mut batch = Vec::with_capacity(max.min(256));
        let mut batch_bytes = 0u64;
        while let Some(row) = rows
            .next()
            .map_err(|_| sqlite_snapshot_unavailable("rusqlite_query_failed"))?
        {
            sqlite_snapshot_checkpoint(&self.snapshot.cx)?;
            let read_unsigned = |column| -> Result<u64, EventCursorError> {
                row.get::<_, i64>(column)
                    .ok()
                    .and_then(|value| u64::try_from(value).ok())
                    .ok_or_else(|| {
                        sqlite_snapshot_corrupt(
                            self.next_offset.clone(),
                            "rusqlite_invalid_record_metadata",
                        )
                    })
            };
            let offset = RecorderOffset {
                ordinal: read_unsigned(0)?,
                segment_id: read_unsigned(1)?,
                byte_offset: read_unsigned(2)?,
            };
            let declared_bytes = read_unsigned(3)?;
            let payload_bytes = read_unsigned(4)?;
            if payload_bytes > self.snapshot.max_record_payload_bytes {
                return Err(sqlite_snapshot_corrupt(
                    offset,
                    "rusqlite_record_payload_limit",
                ));
            }
            if declared_bytes != payload_bytes {
                return Err(sqlite_snapshot_corrupt(
                    offset,
                    "rusqlite_payload_length_mismatch",
                ));
            }
            if !batch.is_empty()
                && payload_bytes > self.snapshot.max_record_payload_bytes - batch_bytes
            {
                break;
            }
            let payload_json = row
                .get_ref(5)
                .map_err(|_| sqlite_snapshot_corrupt(offset.clone(), "rusqlite_invalid_event"))?;
            let rusqlite::types::ValueRef::Text(payload_json) = payload_json else {
                return Err(sqlite_snapshot_corrupt(offset, "rusqlite_invalid_event"));
            };
            let event = serde_json::from_slice::<RecorderEvent>(payload_json)
                .map_err(|_| sqlite_snapshot_corrupt(offset.clone(), "rusqlite_invalid_event"))?;
            self.next_offset = sqlite_snapshot_next_offset(&offset, payload_bytes)?;
            batch_bytes += payload_bytes;
            batch.push(CursorRecord { event, offset });
        }
        Ok(batch)
    }

    fn current_offset(&self) -> RecorderOffset {
        self.next_offset.clone()
    }
}

struct RusqliteCursor {
    conn: Connection,
    next_offset: RecorderOffset,
}

impl RecorderEventCursor for RusqliteCursor {
    fn next_batch(
        &mut self,
        max: usize,
    ) -> std::result::Result<Vec<CursorRecord>, EventCursorError> {
        if max == 0 {
            return Ok(Vec::new());
        }
        let limit = usize_to_sql_i64(max, "cursor batch size")
            .map_err(|err| EventCursorError::Unavailable(err.to_string()))?;
        let start_ordinal = u64_to_sql_i64(self.next_offset.ordinal, "cursor ordinal")
            .map_err(|err| EventCursorError::Unavailable(err.to_string()))?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT ordinal, segment_id, byte_offset, payload_json, payload_bytes
                 FROM recorder_events
                 WHERE ordinal >= ?1
                 ORDER BY ordinal ASC
                 LIMIT ?2",
            )
            .map_err(|err| EventCursorError::Io(err.to_string()))?;
        let mut rows = stmt
            .query(params![start_ordinal, limit])
            .map_err(|err| EventCursorError::Io(err.to_string()))?;
        let mut batch = Vec::with_capacity(max.min(256));
        while let Some(row) = rows
            .next()
            .map_err(|err| EventCursorError::Io(err.to_string()))?
        {
            let ordinal = sql_i64_to_u64(
                row.get::<_, i64>(0)
                    .map_err(|err| EventCursorError::Io(err.to_string()))?,
                "recorder_events.ordinal",
            )?;
            let segment_id = sql_i64_to_u64(
                row.get::<_, i64>(1)
                    .map_err(|err| EventCursorError::Io(err.to_string()))?,
                "recorder_events.segment_id",
            )?;
            let byte_offset = sql_i64_to_u64(
                row.get::<_, i64>(2)
                    .map_err(|err| EventCursorError::Io(err.to_string()))?,
                "recorder_events.byte_offset",
            )?;
            let payload_json = row
                .get::<_, String>(3)
                .map_err(|err| EventCursorError::Io(err.to_string()))?;
            let payload_bytes = sql_i64_to_u64(
                row.get::<_, i64>(4)
                    .map_err(|err| EventCursorError::Io(err.to_string()))?,
                "recorder_events.payload_bytes",
            )?;
            let offset = RecorderOffset {
                segment_id,
                byte_offset,
                ordinal,
            };
            let event = serde_json::from_str::<RecorderEvent>(&payload_json).map_err(|err| {
                EventCursorError::Corrupt {
                    offset: offset.clone(),
                    reason: err.to_string(),
                }
            })?;
            self.next_offset = RecorderOffset {
                segment_id,
                byte_offset: byte_offset.saturating_add(payload_bytes.saturating_add(4)),
                ordinal: ordinal.saturating_add(1),
            };
            batch.push(CursorRecord { event, offset });
        }
        Ok(batch)
    }

    fn current_offset(&self) -> RecorderOffset {
        self.next_offset.clone()
    }
}

fn ensure_parent_dir(path: &Path) -> std::result::Result<(), RecorderStorageError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn sqlite_error(err: rusqlite::Error) -> RecorderStorageError {
    RecorderStorageError::Sqlite(err.to_string())
}

fn u64_to_sql_i64(value: u64, field: &str) -> std::result::Result<i64, RecorderStorageError> {
    i64::try_from(value).map_err(|_| RecorderStorageError::InvalidRequest {
        message: format!("{field} value {value} exceeds SQLite INTEGER range"),
    })
}

fn usize_to_sql_i64(value: usize, field: &str) -> std::result::Result<i64, RecorderStorageError> {
    i64::try_from(value).map_err(|_| RecorderStorageError::InvalidRequest {
        message: format!("{field} value {value} exceeds SQLite INTEGER range"),
    })
}

fn sql_i64_to_u64(value: i64, field: &str) -> std::result::Result<u64, EventCursorError> {
    u64::try_from(value).map_err(|_| EventCursorError::Corrupt {
        offset: RecorderOffset {
            segment_id: 0,
            byte_offset: 0,
            ordinal: 0,
        },
        reason: format!("{field} is negative: {value}"),
    })
}

fn evict_rusqlite_receipts(
    conn: &Connection,
    max_entries: usize,
) -> std::result::Result<(), RecorderStorageError> {
    conn.execute(
        "DELETE FROM recorder_batches
         WHERE rowid IN (
             SELECT rowid FROM recorder_batches
             ORDER BY rowid ASC
             LIMIT (
                 SELECT CASE
                     WHEN COUNT(*) > ?1 THEN COUNT(*) - ?1
                     ELSE 0
                 END
                 FROM recorder_batches
             )
         )",
        params![usize_to_sql_i64(max_entries, "max_idempotency_entries")?],
    )
    .map_err(sqlite_error)?;
    Ok(())
}

/// Most events one retention transaction deletes, bounding its write lock.
const RUSQLITE_RETENTION_ROUND_EVENTS: i64 = 16_384;
/// Most retention transactions per append. A larger backlog, such as an older
/// database first opened with a budget, shrinks over the following appends.
const RUSQLITE_RETENTION_MAX_ROUNDS: usize = 8;
/// Most free pages one append gives back to the filesystem; a larger free
/// list shrinks over the following appends.
const RUSQLITE_RETENTION_VACUUM_PAGES: u64 = 16_384;

/// Page accounting of a recorder database's main schema.
#[derive(Debug, Clone, Copy)]
struct SqlitePageUsage {
    page_size: u64,
    page_count: u64,
    free_pages: u64,
}

impl SqlitePageUsage {
    fn read(conn: &Connection) -> std::result::Result<Self, RecorderStorageError> {
        let pragma = |name: &str| -> std::result::Result<u64, RecorderStorageError> {
            let value: i64 = conn
                .query_row(&format!("PRAGMA main.{name}"), [], |row| row.get(0))
                .map_err(sqlite_error)?;
            Ok(u64::try_from(value).unwrap_or(0))
        };
        Ok(Self {
            page_size: pragma("page_size")?,
            page_count: pragma("page_count")?,
            free_pages: pragma("freelist_count")?,
        })
    }

    /// Bytes in the pages in use: every page but the free list.
    fn used_bytes(self) -> u64 {
        self.page_count
            .saturating_sub(self.free_pages)
            .saturating_mul(self.page_size)
    }
}

/// Keep the database within `retention` (see [`RusqliteRetention`]): delete
/// the oldest events while it is over budget, then give free pages beyond an
/// eighth of the budget back to the filesystem. `keep_from` is the first
/// ordinal of the batch just appended. Returns how many events were deleted.
fn prune_rusqlite_recorder(
    conn: &mut Connection,
    retention: RusqliteRetention,
    keep_from: u64,
) -> std::result::Result<u64, RecorderStorageError> {
    let mut usage = SqlitePageUsage::read(conn)?;
    let deleted = if usage.used_bytes() > retention.max_total_bytes {
        delete_oldest_rusqlite_events(conn, retention, keep_from, &mut usage)?
    } else {
        0
    };
    // Appends reuse free pages before they grow the file, so the pages one
    // prune frees are needed again within the next sixteenth of the budget.
    // Only a free list beyond that, as after a large backlog, is returned.
    let keep_free = (retention.max_total_bytes / 8) / usage.page_size.max(1);
    if usage.free_pages > keep_free {
        let auto_vacuum: i64 = conn
            .query_row("PRAGMA main.auto_vacuum", [], |row| row.get(0))
            .map_err(sqlite_error)?;
        // 2 is INCREMENTAL. The pragma returns a row per freed page and frees
        // one page per step, so step it to the end.
        if auto_vacuum == 2 {
            let pages = (usage.free_pages - keep_free).min(RUSQLITE_RETENTION_VACUUM_PAGES);
            let mut statement = conn
                .prepare(&format!("PRAGMA main.incremental_vacuum({pages})"))
                .map_err(sqlite_error)?;
            let mut rows = statement.query([]).map_err(sqlite_error)?;
            while rows.next().map_err(sqlite_error)?.is_some() {}
        }
    }
    Ok(deleted)
}

/// The deletion half of [`prune_rusqlite_recorder`]: delete the oldest events
/// until the pages in use are a sixteenth below the budget, so the next
/// deletion waits for that much new data instead of adding a transaction to
/// every append. `usage` is updated after each transaction.
fn delete_oldest_rusqlite_events(
    conn: &mut Connection,
    retention: RusqliteRetention,
    keep_from: u64,
    usage: &mut SqlitePageUsage,
) -> std::result::Result<u64, RecorderStorageError> {
    let target = retention.max_total_bytes - retention.max_total_bytes / 16;
    let keep_from = u64_to_sql_i64(keep_from, "retention keep_from")?;
    let mut deleted = 0_u64;
    for _ in 0..RUSQLITE_RETENTION_MAX_ROUNDS {
        let used = usage.used_bytes();
        if used <= target {
            break;
        }
        let transaction = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(sqlite_error)?;
        let (oldest, newest): (Option<i64>, Option<i64>) = transaction
            .query_row(
                "SELECT MIN(ordinal), MAX(ordinal) FROM recorder_events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(sqlite_error)?;
        let (Some(oldest), Some(newest)) = (oldest, newest) else {
            break;
        };
        // Ordinals are contiguous above the oldest retained event, so this is
        // the event count without a table scan. Delete about the excess at the
        // database's average bytes per event; later rounds correct the guess.
        let events = u128::try_from(newest.saturating_sub(oldest).saturating_add(1)).unwrap_or(0);
        let excess = u128::from(used - target);
        let estimate = (excess * events).div_ceil(u128::from(used));
        let round = i64::try_from(estimate)
            .unwrap_or(i64::MAX)
            .clamp(1, RUSQLITE_RETENTION_ROUND_EVENTS);
        let lowest_checkpoint: Option<i64> = transaction
            .query_row("SELECT MIN(ordinal) FROM recorder_checkpoints", [], |row| {
                row.get(0)
            })
            .map_err(sqlite_error)?;
        let mut cut = oldest.saturating_add(round).min(keep_from);
        if let Some(lowest_checkpoint) = lowest_checkpoint {
            cut = cut.min(lowest_checkpoint);
        }
        if cut <= oldest {
            break;
        }
        transaction
            .execute(
                "DELETE FROM recorder_batches WHERE batch_id IN (
                     SELECT DISTINCT batch_id FROM recorder_events WHERE ordinal < ?1
                 )",
                params![cut],
            )
            .map_err(sqlite_error)?;
        let removed = transaction
            .execute(
                "DELETE FROM recorder_events WHERE ordinal < ?1",
                params![cut],
            )
            .map_err(sqlite_error)?;
        transaction.commit().map_err(sqlite_error)?;
        deleted = deleted.saturating_add(removed as u64);
        *usage = SqlitePageUsage::read(conn)?;
    }
    Ok(deleted)
}

/// Establish the writer policy before schema changes or append receipts.
///
/// EXTRA adds directory synchronization for DELETE-journal commits and equals
/// FULL in WAL mode. Preserve existing safe journal modes rather than migrate
/// a database (and contend with its readers) merely by opening a recorder.
/// fullfsync requests the stronger flush on platforms that support it; reading
/// this flag on Linux is not evidence of hardware power-loss durability.
/// https://www.sqlite.org/pragma.html#pragma_synchronous
fn configure_rusqlite_durability(
    conn: &Connection,
) -> std::result::Result<(), RecorderStorageError> {
    let journal_mode: String = conn
        .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
        .map_err(sqlite_error)?;
    let file_backed: bool = conn
        .query_row(
            "SELECT length(file) > 0 FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite_error)?;
    if !file_backed
        || !matches!(
            journal_mode.as_str(),
            "delete" | "truncate" | "persist" | "wal"
        )
    {
        return Err(RecorderStorageError::InvalidRequest {
            message: "SQLite recorder requires a file-backed database with a persistent journal"
                .to_string(),
        });
    }
    conn.execute_batch("PRAGMA main.synchronous = EXTRA; PRAGMA fullfsync = ON;")
        .map_err(sqlite_error)?;
    // SQLite silently ignores unknown PRAGMAs. Do not infer the policy solely
    // from execute_batch succeeding, including on alternate SQLite builds.
    let synchronous: i64 = conn
        .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
        .map_err(sqlite_error)?;
    let fullfsync: i64 = conn
        .query_row("PRAGMA fullfsync", [], |row| row.get(0))
        .map_err(sqlite_error)?;
    if synchronous != 3 || fullfsync != 1 {
        return Err(RecorderStorageError::InvalidRequest {
            message: "SQLite recorder could not establish EXTRA/fullfsync durability policy"
                .to_string(),
        });
    }
    tracing::debug!(
        target: "recorder::bootstrap",
        journal_mode,
        synchronous,
        fullfsync,
        "Verified SQLite recorder connection durability policy"
    );
    Ok(())
}

fn initialize_rusqlite_schema(conn: &Connection) -> std::result::Result<(), RecorderStorageError> {
    // auto_vacuum takes effect only before the first table exists, so a new
    // database gets incremental vacuum for retention (ft-pod45o). On an older
    // database the setting waits for a VACUUM, which this backend never runs.
    conn.execute_batch(
        "
        PRAGMA main.auto_vacuum = INCREMENTAL;
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS recorder_events (
            ordinal INTEGER PRIMARY KEY,
            segment_id INTEGER NOT NULL DEFAULT 0,
            byte_offset INTEGER NOT NULL,
            payload_json TEXT NOT NULL,
            payload_bytes INTEGER NOT NULL,
            event_id TEXT NOT NULL,
            pane_id INTEGER NOT NULL,
            schema_version TEXT NOT NULL,
            recorded_at_ms INTEGER NOT NULL,
            batch_id TEXT NOT NULL,
            inserted_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_recorder_events_event_id
            ON recorder_events(event_id);
        CREATE INDEX IF NOT EXISTS idx_recorder_events_pane_ordinal
            ON recorder_events(pane_id, ordinal);
        CREATE TABLE IF NOT EXISTS recorder_batches (
            batch_id TEXT PRIMARY KEY,
            response_json TEXT NOT NULL,
            committed_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS recorder_checkpoints (
            consumer TEXT PRIMARY KEY,
            segment_id INTEGER NOT NULL,
            byte_offset INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            schema_version TEXT NOT NULL,
            committed_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_recorder_checkpoints_ordinal
            ON recorder_checkpoints(ordinal);
        ",
    )
    .map_err(sqlite_error)
}

fn sqlite_last_record(
    conn: &Connection,
) -> std::result::Result<Option<(RecorderOffset, u64)>, RecorderStorageError> {
    let row = conn
        .query_row(
            "SELECT ordinal, segment_id, byte_offset, payload_bytes
             FROM recorder_events
             ORDER BY ordinal DESC
             LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(sqlite_error)?;
    let Some((ordinal, segment_id, byte_offset, payload_bytes)) = row else {
        return Ok(None);
    };
    let ordinal = u64::try_from(ordinal).map_err(|_| RecorderStorageError::CorruptRecord {
        offset: 0,
        reason: format!("recorder_events.ordinal is negative: {ordinal}"),
    })?;
    let segment_id =
        u64::try_from(segment_id).map_err(|_| RecorderStorageError::CorruptRecord {
            offset: 0,
            reason: format!("recorder_events.segment_id is negative: {segment_id}"),
        })?;
    let byte_offset =
        u64::try_from(byte_offset).map_err(|_| RecorderStorageError::CorruptRecord {
            offset: 0,
            reason: format!("recorder_events.byte_offset is negative: {byte_offset}"),
        })?;
    let payload_bytes =
        u64::try_from(payload_bytes).map_err(|_| RecorderStorageError::CorruptRecord {
            offset: byte_offset,
            reason: format!("recorder_events.payload_bytes is negative: {payload_bytes}"),
        })?;
    Ok(Some((
        RecorderOffset {
            segment_id,
            byte_offset,
            ordinal,
        },
        payload_bytes,
    )))
}

fn sqlite_head_offset(
    conn: &Connection,
) -> std::result::Result<RecorderOffset, RecorderStorageError> {
    let Some((last, payload_bytes)) = sqlite_last_record(conn)? else {
        return Ok(RecorderOffset {
            segment_id: 0,
            byte_offset: 0,
            ordinal: 0,
        });
    };
    Ok(RecorderOffset {
        segment_id: last.segment_id,
        byte_offset: last
            .byte_offset
            .saturating_add(payload_bytes.saturating_add(4)),
        ordinal: last.ordinal.saturating_add(1),
    })
}

fn sqlite_latest_storage_offset(
    conn: &Connection,
) -> std::result::Result<Option<RecorderOffset>, RecorderStorageError> {
    Ok(sqlite_last_record(conn)?.map(|(offset, _)| offset))
}

fn sqlite_cursor_start(
    conn: &Connection,
    target_ordinal: u64,
) -> std::result::Result<RecorderOffset, EventCursorError> {
    let target = i64::try_from(target_ordinal).map_err(|_| {
        EventCursorError::Unavailable(format!(
            "target ordinal {target_ordinal} exceeds SQLite INTEGER range"
        ))
    })?;
    let row = conn
        .query_row(
            "SELECT ordinal, segment_id, byte_offset
             FROM recorder_events
             WHERE ordinal >= ?1
             ORDER BY ordinal ASC
             LIMIT 1",
            params![target],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|err| EventCursorError::Io(err.to_string()))?;
    if let Some((ordinal, segment_id, byte_offset)) = row {
        return Ok(RecorderOffset {
            segment_id: sql_i64_to_u64(segment_id, "recorder_events.segment_id")?,
            byte_offset: sql_i64_to_u64(byte_offset, "recorder_events.byte_offset")?,
            ordinal: sql_i64_to_u64(ordinal, "recorder_events.ordinal")?,
        });
    }
    sqlite_head_offset(conn).map_err(|err| EventCursorError::Unavailable(err.to_string()))
}

fn sqlite_checkpoint_from_row(
    row: &rusqlite::Row<'_>,
) -> std::result::Result<RecorderCheckpoint, RecorderStorageError> {
    let consumer = row.get::<_, String>(0).map_err(sqlite_error)?;
    let segment_id = row.get::<_, i64>(1).map_err(sqlite_error)?;
    let byte_offset = row.get::<_, i64>(2).map_err(sqlite_error)?;
    let ordinal = row.get::<_, i64>(3).map_err(sqlite_error)?;
    let schema_version = row.get::<_, String>(4).map_err(sqlite_error)?;
    let committed_at_ms = row.get::<_, i64>(5).map_err(sqlite_error)?;
    Ok(RecorderCheckpoint {
        consumer: CheckpointConsumerId(consumer),
        upto_offset: RecorderOffset {
            segment_id: u64::try_from(segment_id).map_err(|_| {
                RecorderStorageError::CorruptRecord {
                    offset: 0,
                    reason: format!("checkpoint segment_id is negative: {segment_id}"),
                }
            })?,
            byte_offset: u64::try_from(byte_offset).map_err(|_| {
                RecorderStorageError::CorruptRecord {
                    offset: 0,
                    reason: format!("checkpoint byte_offset is negative: {byte_offset}"),
                }
            })?,
            ordinal: u64::try_from(ordinal).map_err(|_| RecorderStorageError::CorruptRecord {
                offset: 0,
                reason: format!("checkpoint ordinal is negative: {ordinal}"),
            })?,
        },
        schema_version,
        committed_at_ms: u64::try_from(committed_at_ms).map_err(|_| {
            RecorderStorageError::CorruptRecord {
                offset: 0,
                reason: format!("checkpoint committed_at_ms is negative: {committed_at_ms}"),
            }
        })?,
    })
}

fn read_sqlite_checkpoint(
    conn: &Connection,
    consumer: &CheckpointConsumerId,
) -> std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError> {
    let mut stmt = conn
        .prepare(
            "SELECT consumer, segment_id, byte_offset, ordinal, schema_version, committed_at_ms
             FROM recorder_checkpoints
             WHERE consumer = ?1",
        )
        .map_err(sqlite_error)?;
    let mut rows = stmt
        .query(params![consumer.0.as_str()])
        .map_err(sqlite_error)?;
    rows.next()
        .map_err(sqlite_error)?
        .map(sqlite_checkpoint_from_row)
        .transpose()
}

fn invalid_recorder_path(message: impl Into<String>) -> RecorderStorageError {
    RecorderStorageError::InvalidRequest {
        message: message.into(),
    }
}

/// Resolve existing symlinks before reducing parent components. Missing
/// descendants can be normalized without creating directories or files.
fn resolve_recorder_path(path: &Path) -> std::result::Result<PathBuf, RecorderStorageError> {
    let mut resolved = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        if component == std::path::Component::ParentDir {
            match std::fs::metadata(&resolved) {
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(invalid_recorder_path(
                        "parent traversal through a non-directory",
                    ));
                }
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
            resolved.pop();
            continue;
        }
        resolved.push(component.as_os_str());
        match std::fs::canonicalize(&resolved) {
            Ok(canonical) => resolved = canonical,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&resolved) {
                    Ok(_) => {
                        return Err(invalid_recorder_path(
                            "recorder path has a dangling symlink",
                        ));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(resolved)
}

fn recorder_parent(path: &Path) -> std::result::Result<(CapDir, PathBuf), RecorderStorageError> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid_recorder_path("recorder path needs a file name"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok((
        CapDir::open_ambient_dir(parent, cap_std::ambient_authority())?,
        PathBuf::from(name),
    ))
}

/// The recorder path with its parent directory resolved and its leaf left as
/// named, so SQLITE_OPEN_NOFOLLOW applies to the leaf alone.
fn recorder_path_with_resolved_parent(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "recorder path needs a file name",
            )
        })?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Ok(std::fs::canonicalize(parent)?.join(name))
    }
    #[cfg(not(unix))]
    {
        Ok(path.to_path_buf())
    }
}

fn open_directory_sync(directory: &CapDir) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        // CapDir itself may be O_PATH, which Linux cannot fsync.
        Ok(directory.open(".")?.into_std())
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "recorder directory durability is not qualified on this platform",
        ))
    }
}

fn recorder_named_file_matches(
    directory: &CapDir,
    name: impl AsRef<Path>,
    file: &File,
) -> Result<bool, RecorderStorageError> {
    let named = match directory.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let held = CapMetadata::from_file(file)?;
    Ok(named.is_file()
        && held.is_file()
        && recorder_file_identity(&named)? == recorder_file_identity(&held)?)
}

// Only the Unix append-log tests inject directory sync failures.
#[cfg(all(test, unix))]
mod directory_sync_test_hook {
    use super::{CapMetadata, File, RecorderStorageError, recorder_file_identity};
    use std::cell::RefCell;

    struct Recording {
        fail_at: Option<usize>,
        identities: Vec<(u64, u64)>,
    }

    thread_local! {
        static RECORDING: RefCell<Option<Recording>> = const { RefCell::new(None) };
    }

    pub fn start(fail_at: Option<usize>) {
        RECORDING.with(|recording| {
            *recording.borrow_mut() = Some(Recording {
                fail_at,
                identities: Vec::new(),
            });
        });
    }

    pub fn take() -> Vec<(u64, u64)> {
        RECORDING.with(|recording| recording.borrow_mut().take().unwrap().identities)
    }

    pub fn on_sync(file: &File) -> Result<(), RecorderStorageError> {
        RECORDING.with(|recording| {
            let mut recording = recording.borrow_mut();
            let Some(recording) = recording.as_mut() else {
                return Ok(());
            };
            let index = recording.identities.len();
            recording
                .identities
                .push(recorder_file_identity(&CapMetadata::from_file(file)?)?);
            if recording.fail_at == Some(index) {
                return Err(std::io::Error::other("injected directory sync failure").into());
            }
            Ok(())
        })
    }
}

fn sync_directory_file(file: &File) -> std::result::Result<(), RecorderStorageError> {
    #[cfg(all(test, unix))]
    directory_sync_test_hook::on_sync(file)?;
    file.sync_all()?;
    Ok(())
}

/// Ensure parent directories exist for an append-log path, durably fsyncing
/// the relevant ancestor directory chain.
///
/// Directory entries are created capability-bound via `CapDir`, handling concurrent
/// creation and retries (`AlreadyExists`). Syncing traverses from the leaf directory
/// up to the anchor so that child inodes/directory entries are synced before parent
/// directory entries.
fn ensure_durable_parent_chain(path: &Path) -> std::result::Result<(), RecorderStorageError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };

    // Deconstruct parent into its component path segments from anchor down to leaf.
    let mut components = Vec::new();
    let mut cur = parent;
    while let Some(p) = cur.parent() {
        if let Some(file_name) = cur.file_name() {
            components.push(file_name);
            cur = p;
        } else {
            break;
        }
    }

    let anchor = if cur.as_os_str().is_empty() {
        Path::new(".")
    } else {
        cur
    };

    // Open anchor capability-bound.
    let anchor_dir = CapDir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
    let mut dir_chain = Vec::with_capacity(components.len() + 1);
    dir_chain.push(anchor_dir);

    // Descend component-by-component, creating directories if missing and verifying each is a directory.
    for name in components.into_iter().rev() {
        let current_dir = dir_chain.last().unwrap();
        let child_dir = match current_dir.open_dir_nofollow(name) {
            Ok(directory) => directory,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match current_dir.create_dir(name) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err.into()),
                }
                current_dir.open_dir_nofollow(name)?
            }
            Err(err) => return Err(err.into()),
        };
        let meta = child_dir.dir_metadata()?;
        if !meta.is_dir() {
            return Err(invalid_recorder_path(format!(
                "ancestor component {} is not a directory",
                name.display()
            )));
        }
        dir_chain.push(child_dir);
    }

    // Sync from leaf directory up to anchor so child inodes/entries are durable
    // before parent directory entries referencing them are synced.
    for dir in dir_chain.iter().rev() {
        sync_directory_file(&open_directory_sync(dir)?)?;
    }

    Ok(())
}

fn recorder_open_options() -> CapOpenOptions {
    let mut options = CapOpenOptions::new();
    options.follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.nonblock(true);
    options
}

fn recorder_file_identity(
    metadata: &CapMetadata,
) -> std::result::Result<(u64, u64), RecorderStorageError> {
    #[cfg(unix)]
    {
        Ok((metadata.dev(), metadata.ino()))
    }
    #[cfg(windows)]
    {
        metadata
            .volume_serial_number()
            .zip(metadata.file_index())
            .map(|(volume, index)| (u64::from(volume), index))
            .ok_or_else(|| invalid_recorder_path("recorder file identity is unavailable"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        Err(invalid_recorder_path(
            "recorder file identity is unsupported",
        ))
    }
}

fn recorder_link_count(metadata: &CapMetadata) -> std::result::Result<u64, RecorderStorageError> {
    #[cfg(unix)]
    {
        Ok(metadata.nlink())
    }
    #[cfg(windows)]
    {
        metadata
            .number_of_links()
            .map(u64::from)
            .ok_or_else(|| invalid_recorder_path("recorder file link count is unavailable"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        Err(invalid_recorder_path(
            "recorder file link count is unsupported",
        ))
    }
}

fn recorder_state_lock_path(state_path: &Path) -> PathBuf {
    let mut lock_path = state_path.with_extension("tmp").into_os_string();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

const RECORDER_PATH_LEASE_PREFIX: &str = ".ft-recorder-lease-";
const RECORDER_PATH_LEASE_DIRECTORY: &str = ".ft-recorder-leases";

#[derive(Debug)]
struct RecorderPathLease {
    parent: CapDir,
    directory: CapDir,
    name: PathBuf,
    file: RecorderLeaseFile,
}

impl RecorderPathLease {
    fn check(&self) -> Result<(), RecorderStorageError> {
        let named_directory = self
            .parent
            .symlink_metadata(RECORDER_PATH_LEASE_DIRECTORY)?;
        let held_directory = self.directory.dir_metadata()?;
        if !named_directory.is_dir()
            || recorder_file_identity(&named_directory)? != recorder_file_identity(&held_directory)?
        {
            return Err(invalid_recorder_path(
                "recorder lease directory identity changed",
            ));
        }
        let named = self.directory.symlink_metadata(&self.name)?;
        let held = CapMetadata::from_file(&self.file)?;
        if !named.is_file()
            || !held.is_file()
            || recorder_link_count(&named)? != 1
            || recorder_link_count(&held)? != 1
            || recorder_file_identity(&named)? != recorder_file_identity(&held)?
        {
            return Err(invalid_recorder_path(
                "recorder path lease identity changed",
            ));
        }
        Ok(())
    }
}

fn acquire_recorder_path_leases(
    config: &AppendLogStorageConfig,
) -> Result<Vec<RecorderPathLease>, RecorderStorageError> {
    // Unix advisory locks leave independent indexer readers unaffected. Other
    // platforms need their own qualified writer/read-sharing contract.
    if !cfg!(unix) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "recorder path leasing is not qualified on this platform",
        )
        .into());
    }
    let mut paths = vec![
        config.data_path.clone(),
        config.state_path.clone(),
        config.state_path.with_extension("tmp"),
        recorder_state_lock_path(&config.state_path),
    ];
    paths.sort();
    let mut leases = Vec::with_capacity(paths.len());
    for path in paths {
        let (parent, name) = recorder_parent(&path)?;
        match parent.create_dir(RECORDER_PATH_LEASE_DIRECTORY) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        let directory = parent.open_dir_nofollow(RECORDER_PATH_LEASE_DIRECTORY)?;
        // Keep the basename intact: hashing its bytes gives distinct leases to
        // case/Unicode-equivalent names on APFS. The sibling lease directory
        // uses the filesystem's name equivalence, including for absent targets.
        // Do not configure different per-directory case-folding policies for it.
        let mut options = recorder_open_options();
        options.read(true).write(true);
        // Recorders sharing a path create this lease together (ft-nd1c0).
        let file = RecorderLeaseFile::new(
            crate::lock::open_or_create_exclusively(&directory, &name, &options)?.into_std(),
        );
        let mut lease = RecorderPathLease {
            parent,
            directory,
            name,
            file,
        };
        lease.check()?;
        lease.file.acquire()?;
        lease.check()?;
        leases.push(lease);
    }
    // A failed acquisition unlocks every earlier lease. Sidecars deliberately
    // remain: unlinking a lock name would permit a second independent inode.
    Ok(leases)
}

/// Read-only admission. Do this before opening the log: recovery can truncate it.
fn validate_recorder_paths(
    config: &AppendLogStorageConfig,
) -> std::result::Result<(), RecorderStorageError> {
    let paths = [
        ("data", config.data_path.clone()),
        ("state", config.state_path.clone()),
        ("staging", config.state_path.with_extension("tmp")),
        ("state lock", recorder_state_lock_path(&config.state_path)),
    ];
    let mut observed = Vec::with_capacity(paths.len());
    for (role, path) in &paths {
        let canonical = resolve_recorder_path(path)?;
        if canonical.components().any(|component| {
            let name = component.as_os_str().as_encoded_bytes();
            name.eq_ignore_ascii_case(RECORDER_PATH_LEASE_DIRECTORY.as_bytes())
                || name
                    .get(..RECORDER_PATH_LEASE_PREFIX.len())
                    .is_some_and(|prefix| {
                        prefix.eq_ignore_ascii_case(RECORDER_PATH_LEASE_PREFIX.as_bytes())
                    })
        }) {
            return Err(invalid_recorder_path(
                "recorder path uses reserved lease namespace",
            ));
        }
        // APFS also folds non-ASCII characters such as long-s into ASCII.
        // Compare filesystem identities instead of guessing its Unicode tables.
        for ancestor in canonical
            .ancestors()
            .filter(|path| path.file_name().is_some())
        {
            let observed_namespace = (|| -> Result<bool, RecorderStorageError> {
                let (parent, name) = recorder_parent(ancestor)?;
                let reserved = parent.metadata(RECORDER_PATH_LEASE_DIRECTORY)?;
                let candidate = parent.metadata(name)?;
                Ok(recorder_file_identity(&reserved)? == recorder_file_identity(&candidate)?)
            })();
            match observed_namespace {
                Ok(true) => {
                    return Err(invalid_recorder_path(
                        "recorder path aliases reserved lease namespace",
                    ));
                }
                Ok(false) => {}
                Err(RecorderStorageError::Io(err))
                    if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        let metadata = match recorder_parent(&canonical)
            .and_then(|(dir, name)| Ok(dir.metadata(name)?))
        {
            Ok(metadata) => Some(metadata),
            Err(RecorderStorageError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                None
            }
            Err(err) => return Err(err),
        };
        if let Some(metadata) = &metadata {
            if !metadata.is_file() {
                return Err(invalid_recorder_path(format!(
                    "recorder {role} path is not a regular file"
                )));
            }
        }
        let identity = metadata.as_ref().map(recorder_file_identity).transpose()?;
        for (prior_role, prior_path, prior_identity) in &observed {
            if &canonical == prior_path || identity.is_some() && identity == *prior_identity {
                return Err(invalid_recorder_path(format!(
                    "recorder {prior_role} and {role} paths identify the same file"
                )));
            }
        }
        // Mutable state/staging names must not alias an unenumerated file in
        // another configuration. The data descriptor may have read aliases.
        if *role != "data" {
            if let Some(metadata) = &metadata {
                if recorder_link_count(metadata)? != 1 {
                    return Err(invalid_recorder_path(format!(
                        "recorder {role} file must have exactly one hard link"
                    )));
                }
            }
        }
        if matches!(*role, "staging" | "state lock") && canonical != *path {
            return Err(invalid_recorder_path(format!(
                "recorder {role} path must not be a symlink"
            )));
        }
        observed.push((*role, canonical, identity));
    }
    Ok(())
}

#[derive(Debug)]
struct AppendLogStateFile {
    directory: CapDir,
    directory_sync: File,
    state_name: PathBuf,
    temporary_name: PathBuf,
    lock_name: PathBuf,
    lock: RecorderLeaseFile,
    path_leases: Vec<RecorderPathLease>,
    #[cfg(test)]
    fail_after_rename: std::sync::atomic::AtomicBool,
}

impl AppendLogStateFile {
    fn open(path: &Path) -> std::result::Result<Self, RecorderStorageError> {
        let (directory, state_name) = recorder_parent(path)?;
        // Fail closed before creating a lock or staging file on platforms
        // without a qualified directory-sync primitive.
        let directory_sync = open_directory_sync(&directory)?;
        let temporary_name = state_name.with_extension("tmp");
        let lock_name = recorder_state_lock_path(&state_name);
        let mut options = recorder_open_options();
        options.read(true).write(true);
        let mut lock = RecorderLeaseFile::new(
            crate::lock::open_or_create_exclusively(&directory, &lock_name, &options)?.into_std(),
        );
        let metadata = CapMetadata::from_file(&lock)?;
        if !metadata.is_file() || recorder_link_count(&metadata)? != 1 {
            return Err(invalid_recorder_path(
                "recorder state lock must be a uniquely linked regular file",
            ));
        }
        lock.acquire()?;
        let state_file = Self {
            directory,
            directory_sync,
            state_name,
            temporary_name,
            lock_name,
            lock,
            path_leases: Vec::new(),
            #[cfg(test)]
            fail_after_rename: std::sync::atomic::AtomicBool::new(false),
        };
        state_file.check_lock()?;
        Ok(state_file)
    }

    fn check_directory(&self) -> std::result::Result<(), RecorderStorageError> {
        let held = CapMetadata::from_file(&self.directory_sync)?;
        let directory = self.directory.dir_metadata()?;
        if !held.is_dir() || recorder_file_identity(&held)? != recorder_file_identity(&directory)? {
            return Err(std::io::Error::other("recorder directory identity changed").into());
        }
        Ok(())
    }

    fn check_lock(&self) -> std::result::Result<(), RecorderStorageError> {
        self.check_directory()?;
        for lease in &self.path_leases {
            lease.check()?;
        }
        let named = self.directory.symlink_metadata(&self.lock_name)?;
        let held = CapMetadata::from_file(&self.lock)?;
        if !named.is_file()
            || recorder_link_count(&named)? != 1
            || recorder_file_identity(&named)? != recorder_file_identity(&held)?
        {
            return Err(std::io::Error::other("recorder state lock identity changed").into());
        }
        Ok(())
    }

    fn load(&self) -> std::result::Result<PersistedState, RecorderStorageError> {
        self.check_lock()?;
        let mut options = recorder_open_options();
        options.read(true);
        let mut file = match self.directory.open_with(&self.state_name, &options) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PersistedState::default());
            }
            Err(err) => return Err(err.into()),
        };
        if !file.metadata()?.is_file() || recorder_link_count(&file.metadata()?)? != 1 {
            return Err(invalid_recorder_path(
                "recorder state path is not a uniquely linked regular file",
            ));
        }
        let metadata = file.metadata()?;
        if metadata.len() > RECORDER_STATE_MAX_BYTES_V1 as u64 {
            return Err(state_limit("serialized_bytes", RECORDER_STATE_MAX_BYTES_V1));
        }
        // Metadata is only an early refusal: cap the actual read as well so
        // concurrent growth cannot turn startup into an unbounded allocation.
        let mut bytes = Vec::new();
        (&mut file)
            .take(RECORDER_STATE_MAX_BYTES_V1 as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > RECORDER_STATE_MAX_BYTES_V1 {
            return Err(state_limit("serialized_bytes", RECORDER_STATE_MAX_BYTES_V1));
        }
        // Reopening after an interrupted publication must establish the visible
        // state's durability before exposing its checkpoints to callers.
        file.sync_all()?;
        self.check_published_identity(&file)?;
        self.directory_sync.sync_all()?;
        self.check_published_identity(&file)?;
        if bytes.is_empty() {
            return Ok(PersistedState::default());
        }
        let state: PersistedState = serde_json::from_slice(&bytes)?;
        // Also ensure that compact legacy JSON can be republished within the
        // canonical-size budget, before event-log recovery is allowed to run.
        state.canonical_bytes()?;
        Ok(state)
    }

    fn check_staging_identity(
        &self,
        file: &cap_std::fs::File,
    ) -> std::result::Result<(), RecorderStorageError> {
        let held = file.metadata()?;
        let named = self.directory.symlink_metadata(&self.temporary_name)?;
        if !held.is_file()
            || !named.is_file()
            || recorder_link_count(&held)? != 1
            || recorder_link_count(&named)? != 1
            || recorder_file_identity(&held)? != recorder_file_identity(&named)?
        {
            return Err(std::io::Error::other("recorder staging file identity changed").into());
        }
        Ok(())
    }

    fn write(&self, state: &PersistedState) -> std::result::Result<(), RecorderStorageError> {
        let bytes = state.canonical_bytes()?;
        let mut digest = Sha256::new();
        digest.update(b"frankenterm.recorder.state-publication.v1\0");
        digest.update(&bytes);
        let operation_id = hex::encode(digest.finalize());
        let mut phase = StatePublicationPhase::Prepare;
        let mut may_be_published = false;
        let result = (|| -> std::result::Result<(), RecorderStorageError> {
            self.check_lock()?;
            let mut options = recorder_open_options();
            // Do not truncate until the actual no-follow descriptor is validated.
            options.create(true).write(true);
            let mut file = self.directory.open_with(&self.temporary_name, &options)?;
            self.check_staging_identity(&file)?;
            phase = StatePublicationPhase::WriteCandidate;
            file.set_len(0)?;
            file.write_all(&bytes)?;
            phase = StatePublicationPhase::SyncCandidate;
            file.sync_all()?;
            self.check_lock()?;
            self.check_staging_identity(&file)?;
            let prior_final = self.published_name_identity()?;
            phase = StatePublicationPhase::Rename;
            // Even an error return can represent an uncertain namespace change
            // (for example a remote filesystem acknowledgement failure).
            may_be_published = true;
            let renamed =
                self.directory
                    .rename(&self.temporary_name, &self.directory, &self.state_name);
            if let Err(err) = renamed {
                // Under the held namespace lease, an unchanged final name and
                // still-named original candidate prove that replacement did
                // not occur. Otherwise preserve the conservative outcome.
                if self.check_lock().is_ok()
                    && self.check_staging_identity(&file).is_ok()
                    && self
                        .published_name_identity()
                        .is_ok_and(|now| now == prior_final)
                {
                    may_be_published = false;
                }
                // Best effort even on an ambiguous rename error; never promote
                // the result to success merely because directory sync worked.
                let _ = self.directory_sync.sync_all();
                return Err(err.into());
            }
            phase = StatePublicationPhase::VerifyPublished;
            let verified = self.check_published_identity(&file);
            // Always attempt directory sync after a successful rename, even if
            // the following identity check or acknowledgement reports failure.
            let synced = self.directory_sync.sync_all();
            verified?;
            phase = StatePublicationPhase::SyncDirectory;
            synced?;
            phase = StatePublicationPhase::Acknowledge;
            self.check_published_identity(&file)?;
            #[cfg(test)]
            if self.fail_after_rename.swap(false, Ordering::SeqCst) {
                return Err(
                    std::io::Error::other("injected publication acknowledgement loss").into(),
                );
            }
            Ok(())
        })();
        result.map_err(|err| RecorderStorageError::StatePublication {
            phase,
            may_be_published,
            operation_id,
            io_kind: match err {
                RecorderStorageError::Io(err) => Some(err.kind()),
                _ => None,
            },
        })
    }

    fn check_published_identity(
        &self,
        file: &cap_std::fs::File,
    ) -> std::result::Result<(), RecorderStorageError> {
        self.check_lock()?;
        let held = file.metadata()?;
        let named = self.directory.symlink_metadata(&self.state_name)?;
        if !held.is_file()
            || !named.is_file()
            || recorder_link_count(&held)? != 1
            || recorder_link_count(&named)? != 1
            || recorder_file_identity(&held)? != recorder_file_identity(&named)?
        {
            return Err(std::io::Error::other("recorder published state identity changed").into());
        }
        Ok(())
    }

    fn published_name_identity(
        &self,
    ) -> std::result::Result<Option<(u64, u64)>, RecorderStorageError> {
        match self.directory.symlink_metadata(&self.state_name) {
            Ok(metadata) => Ok(Some(recorder_file_identity(&metadata)?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}

fn scan_valid_prefix(file: &mut File) -> std::result::Result<ScanResult, RecorderStorageError> {
    file.seek(SeekFrom::Start(0))?;
    let file_len = file.metadata()?.len();

    let mut offset = 0u64;
    let mut records = 0u64;
    let mut latest_record_start = None;
    loop {
        if offset + 4 > file_len {
            break;
        }

        let mut len_buf = [0u8; 4];
        file.read_exact(&mut len_buf)?;
        let payload_len = u32::from_le_bytes(len_buf) as u64;
        let next_offset = offset + 4 + payload_len;

        if next_offset > file_len {
            break;
        }

        file.seek(SeekFrom::Current(
            i64::try_from(payload_len).unwrap_or(i64::MAX),
        ))?;
        latest_record_start = Some(offset);
        offset = next_offset;
        records += 1;
    }

    if offset < file_len {
        file.set_len(offset)?;
        file.sync_data()?;
    }

    file.seek(SeekFrom::End(0))?;
    Ok(ScanResult {
        valid_len: offset,
        valid_records: records,
        latest_record_start,
    })
}

// ---------------------------------------------------------------------------
// RecorderEventReader / RecorderEventCursor — backend-neutral event reading
// ---------------------------------------------------------------------------

/// Error during event cursor reading.
#[derive(Debug)]
pub enum EventCursorError {
    /// I/O or backend communication failure.
    Io(String),
    /// Data corruption or deserialization failure.
    Corrupt {
        offset: RecorderOffset,
        reason: String,
    },
    /// Backend is unavailable or shutting down.
    Unavailable(String),
}

impl std::fmt::Display for EventCursorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "event cursor I/O: {msg}"),
            Self::Corrupt { offset, reason } => {
                write!(
                    f,
                    "corrupt at segment={} byte={} ordinal={}: {reason}",
                    offset.segment_id, offset.byte_offset, offset.ordinal
                )
            }
            Self::Unavailable(msg) => write!(f, "event source unavailable: {msg}"),
        }
    }
}

impl std::error::Error for EventCursorError {}

/// A single record from a backend-neutral event cursor.
#[derive(Debug, Clone)]
pub struct CursorRecord {
    pub event: RecorderEvent,
    pub offset: RecorderOffset,
}

/// Backend-neutral sequential reader of recorder events.
///
/// Implementations wrap a concrete storage backend (append-log file,
/// rusqlite, etc.) and expose a cursor-based iteration interface
/// that the indexing pipeline consumes without knowing the backend.
pub trait RecorderEventReader: Send + Sync {
    /// Open a cursor positioned at `from`. Events with ordinal >= `from.ordinal`
    /// will be yielded by the cursor.
    fn open_cursor(
        &self,
        from: RecorderOffset,
    ) -> std::result::Result<Box<dyn RecorderEventCursor>, EventCursorError>;

    /// Open a cursor at the very beginning of the event stream.
    fn open_cursor_from_start(
        &self,
    ) -> std::result::Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        self.open_cursor(RecorderOffset {
            segment_id: 0,
            byte_offset: 0,
            ordinal: 0,
        })
    }

    /// Open a cursor positioned at the first event with ordinal >= `target_ordinal`.
    ///
    /// Backends may override for efficient seek. The default opens from start
    /// and scans forward, yielding the target event on the first `next_batch`.
    fn open_cursor_at_ordinal(
        &self,
        target_ordinal: u64,
    ) -> std::result::Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        // Default: use open_cursor with a synthetic offset. Backends that
        // support ordinal-based seeking (like AppendLogEventSource) should
        // override this for efficiency.
        self.open_cursor(RecorderOffset {
            segment_id: 0,
            byte_offset: 0,
            ordinal: target_ordinal,
        })
    }

    /// Return the current head offset (the next offset that would be written).
    fn head_offset(&self) -> std::result::Result<RecorderOffset, EventCursorError>;
}

/// Sequential cursor over recorder events.
///
/// Yields batches of [`CursorRecord`] (event + offset pairs). Advancing the
/// cursor is monotonic — calling `next_batch` moves the position forward.
pub trait RecorderEventCursor: Send {
    /// Read the next batch of up to `max` records. Returns an empty vec at EOF.
    fn next_batch(
        &mut self,
        max: usize,
    ) -> std::result::Result<Vec<CursorRecord>, EventCursorError>;

    /// Current cursor position (the offset of the *next* record to be read).
    fn current_offset(&self) -> RecorderOffset;
}

/// Finite admission bounds for a read-only append-log snapshot.
///
/// The source byte bound covers retained sealed segments and the captured active
/// prefix, not just the events selected by an export. Payloads are decoded only
/// when a cursor reads them; opening scans bounded frame headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendLogReadLimits {
    pub max_directory_entries: usize,
    /// Includes the active segment, even when it is empty.
    pub max_segments: usize,
    pub max_record_payload_bytes: u64,
    pub max_snapshot_bytes: u64,
    pub max_records: u64,
}

impl Default for AppendLogReadLimits {
    fn default() -> Self {
        Self {
            max_directory_entries: 4096,
            max_segments: 64,
            max_record_payload_bytes:
                crate::tuning_config::IngestTuning::DEFAULT_MAX_RECORD_PAYLOAD_BYTES as u64,
            max_snapshot_bytes: 4 * 1024 * 1024 * 1024,
            max_records: 1_000_000,
        }
    }
}

impl AppendLogReadLimits {
    /// The bounded retained recorder can have more segments than a generic
    /// 64-file snapshot when duration rolling is enabled. Recovery and export
    /// admit the full durable clock registry plus the active log, with room
    /// for the recorder's state/lease/staging directory entries. Byte, record
    /// and individual payload limits remain unchanged and independently apply.
    #[must_use]
    pub fn retained_recorder() -> Self {
        Self {
            max_segments: RECORDER_STATE_MAX_SEGMENTS_V1 + 1,
            max_directory_entries: RECORDER_STATE_MAX_SEGMENTS_V1 + 32,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppendSnapshotEntry {
    name: PathBuf,
    segment_id: u64,
    first_ordinal: u64,
    sealed_end: Option<u64>,
    bytes: u64,
    identity: (u64, u64),
}

struct AppendSnapshotFile {
    entry: AppendSnapshotEntry,
    end_ordinal: u64,
    // A cloned File shares its seek position on Unix. Serialize each complete
    // seek/read instead, so independent cursors cannot corrupt one another.
    file: std::sync::Mutex<File>,
}

#[cfg(test)]
thread_local! {
    static APPEND_SNAPSHOT_ADMISSION_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// A bounded, read-only cut of the retained append-log event stream.
///
/// This opens existing regular files without writer leases, state publication,
/// recovery, or truncation. Sealed filenames supply segment/ordinal authority;
/// their frame counts and continuity are checked before any cursor is exposed.
/// Handles pin the selected files across later rotation or retention. Later
/// appends are outside the frozen head. An incomplete active tail is a typed
/// error, never silently accepted as a complete export.
///
/// The format is append-only, not an authenticated archive: this reader does
/// not establish provenance against an actor rewriting bytes in an open inode.
#[derive(Clone)]
pub struct AppendLogEventReader {
    files: Arc<Vec<AppendSnapshotFile>>,
    head: RecorderOffset,
    snapshot_bytes: u64,
    limits: AppendLogReadLimits,
    cx: Option<crate::cx::Cx>,
}

impl AppendLogEventReader {
    /// Capture existing retained segments without changing the recorder.
    pub fn open(data_path: &Path, limits: AppendLogReadLimits) -> Result<Self, EventCursorError> {
        Self::open_inner(None, data_path, limits)
    }

    /// Cancellation-aware snapshot admission and cursor reads.
    ///
    /// This is synchronous filesystem work; async callers must run it on their
    /// owned blocking worker. Cancellation is checked per directory entry and
    /// record header, including ordinal seeks.
    pub fn open_with_cx(
        cx: &crate::cx::Cx,
        data_path: &Path,
        limits: AppendLogReadLimits,
    ) -> Result<Self, EventCursorError> {
        Self::open_inner(Some(cx), data_path, limits)
    }

    fn open_inner(
        cx: Option<&crate::cx::Cx>,
        data_path: &Path,
        limits: AppendLogReadLimits,
    ) -> Result<Self, EventCursorError> {
        append_snapshot_checkpoint(cx)?;
        if limits.max_directory_entries == 0
            || limits.max_segments == 0
            || limits.max_record_payload_bytes == 0
            || limits.max_record_payload_bytes > u64::from(u32::MAX)
            || limits.max_snapshot_bytes == 0
            || limits.max_records == 0
        {
            return Err(append_snapshot_unavailable(
                "append_log_invalid_read_limits",
            ));
        }
        let (directory, name) = recorder_parent(data_path)
            .map_err(|_| append_snapshot_unavailable("append_log_parent_unavailable"))?;
        let log_name = name
            .to_str()
            .ok_or_else(|| append_snapshot_unavailable("append_log_invalid_name"))?
            .to_string();
        let directory_identity = recorder_file_identity(
            &directory
                .dir_metadata()
                .map_err(|_| append_snapshot_unavailable("append_log_parent_unavailable"))?,
        )
        .map_err(|_| append_snapshot_unavailable("append_log_identity_unavailable"))?;
        let sealed = append_snapshot_catalog(&directory, &log_name, limits, cx)?;
        let (active_segment, active_first) = match sealed.last() {
            Some(last) => (
                last.segment_id.checked_add(1).ok_or_else(|| {
                    append_snapshot_unavailable("append_log_segment_identity_exhausted")
                })?,
                last.sealed_end.expect("catalog entries are sealed"),
            ),
            None => (0, 0),
        };
        let active_metadata = directory
            .symlink_metadata(&name)
            .map_err(|_| append_snapshot_unavailable("append_log_active_unavailable"))?;
        if !active_metadata.is_file() {
            return Err(append_snapshot_unavailable("append_log_nonregular_source"));
        }
        let active = AppendSnapshotEntry {
            name,
            segment_id: active_segment,
            first_ordinal: active_first,
            sealed_end: None,
            bytes: active_metadata.len(),
            identity: recorder_file_identity(&active_metadata)
                .map_err(|_| append_snapshot_unavailable("append_log_identity_unavailable"))?,
        };
        let mut files = Vec::with_capacity(sealed.len() + 1);
        let mut snapshot_bytes = 0u64;
        let mut records = 0u64;
        for entry in sealed.iter().chain(std::iter::once(&active)) {
            append_snapshot_checkpoint(cx)?;
            snapshot_bytes = snapshot_bytes
                .checked_add(entry.bytes)
                .filter(|bytes| *bytes <= limits.max_snapshot_bytes)
                .ok_or_else(|| append_snapshot_unavailable("append_log_snapshot_byte_limit"))?;
            if files
                .iter()
                .any(|prior: &AppendSnapshotFile| prior.entry.identity == entry.identity)
            {
                return Err(append_snapshot_unavailable("append_log_aliased_segments"));
            }
            let mut options = recorder_open_options();
            options.read(true);
            let mut file = directory
                .open_with(&entry.name, &options)
                .map_err(|_| append_snapshot_unavailable("append_log_source_changed"))?
                .into_std();
            check_append_snapshot_file(&file, entry)?;
            let mut position = RecorderOffset {
                segment_id: entry.segment_id,
                byte_offset: 0,
                ordinal: entry.first_ordinal,
            };
            while position.byte_offset < entry.bytes {
                append_snapshot_checkpoint(cx)?;
                if records == limits.max_records {
                    return Err(append_snapshot_unavailable(
                        "append_log_snapshot_record_limit",
                    ));
                }
                let payload = append_snapshot_record_length(
                    &mut file,
                    &position,
                    entry.bytes,
                    limits.max_record_payload_bytes,
                )?;
                position = append_snapshot_next_offset(&position, payload)?;
                records += 1;
            }
            if entry
                .sealed_end
                .is_some_and(|expected| position.ordinal != expected)
            {
                return Err(append_snapshot_corrupt(
                    position,
                    "append_log_sealed_range_mismatch",
                ));
            }
            check_append_snapshot_file(&file, entry)?;
            files.push(AppendSnapshotFile {
                entry: entry.clone(),
                end_ordinal: position.ordinal,
                file: std::sync::Mutex::new(file),
            });
        }
        // A rotation between inventory and open must not attribute a new active
        // inode to an old ordinal base. Pinning only the active path is not enough.
        #[cfg(test)]
        if let Some(hook) = APPEND_SNAPSHOT_ADMISSION_HOOK.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
        if append_snapshot_catalog(&directory, &log_name, limits, cx)? != sealed {
            return Err(append_snapshot_unavailable("append_log_source_changed"));
        }
        for snapshot in &files {
            let named = directory
                .symlink_metadata(&snapshot.entry.name)
                .map_err(|_| append_snapshot_unavailable("append_log_source_changed"))?;
            if !named.is_file()
                || named.len() < snapshot.entry.bytes
                || snapshot.entry.sealed_end.is_some() && named.len() != snapshot.entry.bytes
                || recorder_file_identity(&named)
                    .map_err(|_| append_snapshot_unavailable("append_log_identity_unavailable"))?
                    != snapshot.entry.identity
            {
                return Err(append_snapshot_unavailable("append_log_source_changed"));
            }
        }
        let (named_directory, _) = recorder_parent(data_path)
            .map_err(|_| append_snapshot_unavailable("append_log_source_changed"))?;
        if recorder_file_identity(
            &named_directory
                .dir_metadata()
                .map_err(|_| append_snapshot_unavailable("append_log_source_changed"))?,
        )
        .map_err(|_| append_snapshot_unavailable("append_log_identity_unavailable"))?
            != directory_identity
        {
            return Err(append_snapshot_unavailable("append_log_source_changed"));
        }
        append_snapshot_checkpoint(cx)?;
        let last = files.last().expect("snapshot always includes active file");
        let head = RecorderOffset {
            segment_id: last.entry.segment_id,
            byte_offset: last.entry.bytes,
            ordinal: last.end_ordinal,
        };
        Ok(Self {
            files: Arc::new(files),
            head,
            snapshot_bytes,
            limits,
            cx: cx.cloned(),
        })
    }

    /// Earliest retained position. An ordinal above zero is an explicit pruned
    /// prefix, not the beginning of the original recording.
    pub fn first_offset(&self) -> RecorderOffset {
        let first = &self.files[0].entry;
        RecorderOffset {
            segment_id: first.segment_id,
            byte_offset: 0,
            ordinal: first.first_ordinal,
        }
    }

    pub fn snapshot_bytes(&self) -> u64 {
        self.snapshot_bytes
    }
}

fn append_snapshot_unavailable(reason: &'static str) -> EventCursorError {
    EventCursorError::Unavailable(reason.to_string())
}

fn append_snapshot_corrupt(offset: RecorderOffset, reason: &'static str) -> EventCursorError {
    EventCursorError::Corrupt {
        offset,
        reason: reason.to_string(),
    }
}

fn append_snapshot_checkpoint(cx: Option<&crate::cx::Cx>) -> Result<(), EventCursorError> {
    if cx.is_some_and(|cx| cx.checkpoint().is_err()) {
        return Err(append_snapshot_unavailable("append_log_read_cancelled"));
    }
    Ok(())
}

fn append_snapshot_catalog(
    directory: &CapDir,
    log_name: &str,
    limits: AppendLogReadLimits,
    cx: Option<&crate::cx::Cx>,
) -> Result<Vec<AppendSnapshotEntry>, EventCursorError> {
    let mut sealed = Vec::new();
    let entries = directory
        .entries()
        .map_err(|_| append_snapshot_unavailable("append_log_directory_unavailable"))?;
    for (index, entry) in entries.enumerate() {
        append_snapshot_checkpoint(cx)?;
        if index >= limits.max_directory_entries {
            return Err(append_snapshot_unavailable(
                "append_log_directory_entry_limit",
            ));
        }
        let entry =
            entry.map_err(|_| append_snapshot_unavailable("append_log_directory_unavailable"))?;
        let name = entry.file_name();
        let Some(file_name) = name.to_str() else {
            continue;
        };
        if file_name == rolling_file_name(log_name) {
            return Err(append_snapshot_unavailable(
                "append_log_rotation_in_progress",
            ));
        }
        let Some((segment_id, first_ordinal, end_ordinal)) =
            parse_sealed_segment_file_name(log_name, file_name)
        else {
            continue;
        };
        if sealed.len() >= limits.max_segments - 1 {
            return Err(append_snapshot_unavailable("append_log_segment_limit"));
        }
        let metadata = directory
            .symlink_metadata(&name)
            .map_err(|_| append_snapshot_unavailable("append_log_source_changed"))?;
        if !metadata.is_file() || end_ordinal <= first_ordinal {
            return Err(append_snapshot_unavailable(
                "append_log_invalid_sealed_segment",
            ));
        }
        sealed.push(AppendSnapshotEntry {
            name: PathBuf::from(name),
            segment_id,
            first_ordinal,
            sealed_end: Some(end_ordinal),
            bytes: metadata.len(),
            identity: recorder_file_identity(&metadata)
                .map_err(|_| append_snapshot_unavailable("append_log_identity_unavailable"))?,
        });
    }
    sealed.sort_by_key(|entry| entry.segment_id);
    for pair in sealed.windows(2) {
        if pair[0].segment_id.checked_add(1) != Some(pair[1].segment_id)
            || pair[0].sealed_end != Some(pair[1].first_ordinal)
        {
            return Err(append_snapshot_unavailable(
                "append_log_noncontiguous_segments",
            ));
        }
    }
    Ok(sealed)
}

fn check_append_snapshot_file(
    file: &File,
    entry: &AppendSnapshotEntry,
) -> Result<(), EventCursorError> {
    let metadata = CapMetadata::from_file(file)
        .map_err(|_| append_snapshot_unavailable("append_log_source_changed"))?;
    if !metadata.is_file()
        || recorder_file_identity(&metadata)
            .map_err(|_| append_snapshot_unavailable("append_log_identity_unavailable"))?
            != entry.identity
        || metadata.len() < entry.bytes
        || entry.sealed_end.is_some() && metadata.len() != entry.bytes
    {
        return Err(append_snapshot_unavailable("append_log_source_changed"));
    }
    Ok(())
}

fn append_snapshot_record_length(
    file: &mut File,
    position: &RecorderOffset,
    captured_bytes: u64,
    payload_limit: u64,
) -> Result<u64, EventCursorError> {
    let remaining = captured_bytes.saturating_sub(position.byte_offset);
    if remaining < 4 {
        return Err(append_snapshot_corrupt(
            position.clone(),
            "append_log_torn_header",
        ));
    }
    let mut header = [0; 4];
    file.seek(SeekFrom::Start(position.byte_offset))
        .and_then(|_| file.read_exact(&mut header))
        .map_err(|_| append_snapshot_corrupt(position.clone(), "append_log_frame_read_failed"))?;
    let payload = u64::from(u32::from_le_bytes(header));
    if payload > payload_limit {
        return Err(append_snapshot_corrupt(
            position.clone(),
            "append_log_record_payload_limit",
        ));
    }
    if payload > remaining - 4 {
        return Err(append_snapshot_corrupt(
            position.clone(),
            "append_log_torn_payload",
        ));
    }
    Ok(payload)
}

fn append_snapshot_next_offset(
    position: &RecorderOffset,
    payload: u64,
) -> Result<RecorderOffset, EventCursorError> {
    Ok(RecorderOffset {
        segment_id: position.segment_id,
        byte_offset: position
            .byte_offset
            .checked_add(4)
            .and_then(|offset| offset.checked_add(payload))
            .ok_or_else(|| {
                append_snapshot_corrupt(position.clone(), "append_log_offset_exhausted")
            })?,
        ordinal: position.ordinal.checked_add(1).ok_or_else(|| {
            append_snapshot_corrupt(position.clone(), "append_log_ordinal_exhausted")
        })?,
    })
}

impl RecorderEventReader for AppendLogEventReader {
    fn open_cursor(
        &self,
        from: RecorderOffset,
    ) -> Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        // Only the ordinal is public seek authority. Reconstruct its frame
        // boundary instead of trusting a caller-supplied byte offset.
        self.open_cursor_at_ordinal(from.ordinal)
    }

    fn open_cursor_at_ordinal(
        &self,
        target: u64,
    ) -> Result<Box<dyn RecorderEventCursor>, EventCursorError> {
        append_snapshot_checkpoint(self.cx.as_ref())?;
        if target > self.head.ordinal {
            return Err(append_snapshot_unavailable(
                "append_log_ordinal_beyond_snapshot",
            ));
        }
        let segment_index = self
            .files
            .iter()
            .position(|file| file.end_ordinal > target)
            .unwrap_or(self.files.len() - 1);
        let segment = &self.files[segment_index];
        let mut position = RecorderOffset {
            segment_id: segment.entry.segment_id,
            byte_offset: 0,
            ordinal: segment.entry.first_ordinal,
        };
        let mut file = segment
            .file
            .lock()
            .map_err(|_| append_snapshot_unavailable("append_log_read_lock_poisoned"))?;
        check_append_snapshot_file(&file, &segment.entry)?;
        while position.ordinal < target {
            append_snapshot_checkpoint(self.cx.as_ref())?;
            let payload = append_snapshot_record_length(
                &mut file,
                &position,
                segment.entry.bytes,
                self.limits.max_record_payload_bytes,
            )?;
            position = append_snapshot_next_offset(&position, payload)?;
        }
        drop(file);
        Ok(Box::new(AppendSnapshotCursor {
            source: self.clone(),
            segment_index,
            position,
        }))
    }

    fn head_offset(&self) -> Result<RecorderOffset, EventCursorError> {
        append_snapshot_checkpoint(self.cx.as_ref())?;
        Ok(self.head.clone())
    }
}

struct AppendSnapshotCursor {
    source: AppendLogEventReader,
    segment_index: usize,
    position: RecorderOffset,
}

impl RecorderEventCursor for AppendSnapshotCursor {
    fn next_batch(&mut self, max: usize) -> Result<Vec<CursorRecord>, EventCursorError> {
        let mut batch = Vec::with_capacity(max.min(256));
        let mut batch_bytes = 0u64;
        // Bound one call independently of a caller's requested usize. Returning
        // fewer than max is permitted by RecorderEventCursor; EOF alone is empty.
        for _ in 0..max.min(256) {
            append_snapshot_checkpoint(self.source.cx.as_ref())?;
            let mut segment = &self.source.files[self.segment_index];
            if self.position.ordinal == segment.end_ordinal {
                if self.position.byte_offset != segment.entry.bytes {
                    return Err(append_snapshot_corrupt(
                        self.position.clone(),
                        "append_log_sealed_range_mismatch",
                    ));
                }
                if self.segment_index + 1 == self.source.files.len() {
                    break;
                }
                self.segment_index += 1;
                segment = &self.source.files[self.segment_index];
                self.position = RecorderOffset {
                    segment_id: segment.entry.segment_id,
                    byte_offset: 0,
                    ordinal: segment.entry.first_ordinal,
                };
                if self.position.ordinal == segment.end_ordinal {
                    break; // the captured active segment can be empty
                }
            }
            let mut file = segment
                .file
                .lock()
                .map_err(|_| append_snapshot_unavailable("append_log_read_lock_poisoned"))?;
            check_append_snapshot_file(&file, &segment.entry)?;
            let payload = append_snapshot_record_length(
                &mut file,
                &self.position,
                segment.entry.bytes,
                self.source.limits.max_record_payload_bytes,
            )?;
            if !batch.is_empty()
                && payload > self.source.limits.max_record_payload_bytes - batch_bytes
            {
                break;
            }
            let size = usize::try_from(payload).map_err(|_| {
                append_snapshot_corrupt(self.position.clone(), "append_log_record_payload_limit")
            })?;
            let mut bytes = vec![0; size];
            file.read_exact(&mut bytes).map_err(|_| {
                append_snapshot_corrupt(self.position.clone(), "append_log_frame_read_failed")
            })?;
            check_append_snapshot_file(&file, &segment.entry)?;
            append_snapshot_checkpoint(self.source.cx.as_ref())?;
            let event = serde_json::from_slice(&bytes).map_err(|_| {
                append_snapshot_corrupt(self.position.clone(), "append_log_invalid_event")
            })?;
            let offset = self.position.clone();
            self.position = append_snapshot_next_offset(&self.position, payload)?;
            batch_bytes += payload;
            batch.push(CursorRecord { event, offset });
        }
        Ok(batch)
    }

    fn current_offset(&self) -> RecorderOffset {
        self.position.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::{
        RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEvent, RecorderEventCausality,
        RecorderEventPayload, RecorderEventSource, RecorderIngressKind, RecorderRedactionLevel,
        RecorderTextEncoding,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex as StdMutex};
    use tempfile::tempdir;

    fn run_async_test<F>(future: F)
    where
        F: std::future::Future<Output = ()>,
    {
        use crate::runtime_async::CompatRuntime;
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .expect("failed to build recorder_storage test runtime");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runtime.block_on(future);
        }));
        // Still attempt TLS cleanup after teardown fails, but never hide a
        // runtime failure behind otherwise successful recorder assertions.
        let teardown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(runtime);
        }));
        // Clear handle from TLS so it doesn't panic during thread exit.
        let cleanup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::runtime_async::clear_runtime_handle();
        }));
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
        if let Err(payload) = teardown {
            std::panic::resume_unwind(payload);
        }
        if let Err(payload) = cleanup {
            std::panic::resume_unwind(payload);
        }
    }

    #[derive(Clone, Copy)]
    enum RecorderBlockingTestOperation {
        Append,
        Checkpoint,
        Flush,
    }

    async fn install_blocking_test_hook(
        storage: &RecorderStorageInstance,
        operation: RecorderBlockingTestOperation,
        hook: RecorderBlockingTestHook,
    ) {
        match storage {
            RecorderStorageInstance::AppendLog(storage) => {
                let mut inner = storage.inner.lock().await;
                match operation {
                    RecorderBlockingTestOperation::Append => inner.append_test_hook = Some(hook),
                    RecorderBlockingTestOperation::Checkpoint => {
                        inner.checkpoint_test_hook = Some(hook);
                    }
                    RecorderBlockingTestOperation::Flush => inner.flush_test_hook = Some(hook),
                }
            }
            RecorderStorageInstance::Rusqlite(storage) => {
                let mut inner = storage.inner.lock().await;
                match operation {
                    RecorderBlockingTestOperation::Append => inner.append_test_hook = Some(hook),
                    RecorderBlockingTestOperation::Checkpoint => {
                        inner.checkpoint_test_hook = Some(hook);
                    }
                    RecorderBlockingTestOperation::Flush => inner.flush_test_hook = Some(hook),
                }
            }
            #[cfg(feature = "frankensqlite-recorder")]
            RecorderStorageInstance::FrankenSqlite(_) => {}
        }
    }

    async fn clear_blocking_test_hook(
        storage: &RecorderStorageInstance,
        operation: RecorderBlockingTestOperation,
    ) {
        match storage {
            RecorderStorageInstance::AppendLog(storage) => {
                let mut inner = storage.inner.lock().await;
                match operation {
                    RecorderBlockingTestOperation::Append => inner.append_test_hook = None,
                    RecorderBlockingTestOperation::Checkpoint => {
                        inner.checkpoint_test_hook = None;
                    }
                    RecorderBlockingTestOperation::Flush => inner.flush_test_hook = None,
                }
            }
            RecorderStorageInstance::Rusqlite(storage) => {
                let mut inner = storage.inner.lock().await;
                match operation {
                    RecorderBlockingTestOperation::Append => inner.append_test_hook = None,
                    RecorderBlockingTestOperation::Checkpoint => {
                        inner.checkpoint_test_hook = None;
                    }
                    RecorderBlockingTestOperation::Flush => inner.flush_test_hook = None,
                }
            }
            #[cfg(feature = "frankensqlite-recorder")]
            RecorderStorageInstance::FrankenSqlite(_) => {}
        }
    }

    async fn install_flush_test_hook(
        storage: &RecorderStorageInstance,
        hook: RecorderBlockingTestHook,
    ) {
        install_blocking_test_hook(storage, RecorderBlockingTestOperation::Flush, hook).await;
    }

    async fn clear_flush_test_hook(storage: &RecorderStorageInstance) {
        clear_blocking_test_hook(storage, RecorderBlockingTestOperation::Flush).await;
    }

    async fn wait_for_test_flag(flag: &AtomicBool, description: &'static str) {
        crate::runtime_async::timeout(std::time::Duration::from_secs(5), async {
            while !flag.load(Ordering::Acquire) {
                crate::runtime_async::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|error| panic!("timed out waiting for {description}: {error}"));
    }

    fn blocking_admission_depth(
        storage: &RecorderStorageInstance,
        operation: RecorderBlockingTestOperation,
    ) -> usize {
        match (storage, operation) {
            (
                RecorderStorageInstance::AppendLog(storage),
                RecorderBlockingTestOperation::Append,
            ) => storage.in_flight.load(Ordering::Acquire),
            (
                RecorderStorageInstance::AppendLog(storage),
                RecorderBlockingTestOperation::Checkpoint,
            ) => storage.checkpoint_in_flight.load(Ordering::Acquire),
            (RecorderStorageInstance::AppendLog(storage), RecorderBlockingTestOperation::Flush) => {
                storage.flush_in_flight.load(Ordering::Acquire)
            }
            (RecorderStorageInstance::Rusqlite(storage), RecorderBlockingTestOperation::Append) => {
                storage.in_flight.load(Ordering::Acquire)
            }
            (
                RecorderStorageInstance::Rusqlite(storage),
                RecorderBlockingTestOperation::Checkpoint,
            ) => storage.checkpoint_in_flight.load(Ordering::Acquire),
            (RecorderStorageInstance::Rusqlite(storage), RecorderBlockingTestOperation::Flush) => {
                storage.flush_in_flight.load(Ordering::Acquire)
            }
            #[cfg(feature = "frankensqlite-recorder")]
            (
                RecorderStorageInstance::FrankenSqlite(storage),
                RecorderBlockingTestOperation::Append,
            ) => storage.in_flight_count(),
            #[cfg(feature = "frankensqlite-recorder")]
            (
                RecorderStorageInstance::FrankenSqlite(storage),
                RecorderBlockingTestOperation::Checkpoint,
            ) => storage.checkpoint_in_flight_count(),
            #[cfg(feature = "frankensqlite-recorder")]
            (
                RecorderStorageInstance::FrankenSqlite(storage),
                RecorderBlockingTestOperation::Flush,
            ) => storage.flush_in_flight_count(),
        }
    }

    async fn wait_for_blocking_admission_release(
        storage: &RecorderStorageInstance,
        operation: RecorderBlockingTestOperation,
        description: &'static str,
    ) {
        crate::runtime_async::timeout(std::time::Duration::from_secs(5), async {
            while blocking_admission_depth(storage, operation) != 0 {
                crate::runtime_async::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|error| panic!("timed out waiting for {description}: {error}"));
    }

    type BlockingReleaseGate = (StdMutex<bool>, Condvar);

    fn wait_for_blocking_test_release(
        gate: &BlockingReleaseGate,
        backend: RecorderBackendKind,
        operation: &'static str,
    ) {
        let released = gate.0.lock().unwrap();
        let (released, _) = gate
            .1
            .wait_timeout_while(released, std::time::Duration::from_secs(5), |released| {
                !*released
            })
            .unwrap();
        assert!(
            *released,
            "{backend} timed out waiting for the executor-side {operation} release"
        );
    }

    fn release_blocking_test_gate(gate: &BlockingReleaseGate) {
        let mut released = gate.0.lock().unwrap();
        *released = true;
        drop(released);
        gate.1.notify_all();
    }

    fn persisted_event_count(config: &RecorderStorageConfig) -> u64 {
        match config.backend {
            RecorderBackendKind::AppendLog => {
                let mut file = File::open(&config.append_log.data_path).unwrap();
                scan_valid_prefix(&mut file).unwrap().valid_records
            }
            RecorderBackendKind::Rusqlite => {
                let connection = Connection::open(&config.rusqlite.db_path).unwrap();
                let count = connection
                    .query_row("SELECT COUNT(*) FROM recorder_events", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap();
                u64::try_from(count).unwrap()
            }
            RecorderBackendKind::FrankenSqlite => {
                panic!("frankensqlite has no recorder storage implementation")
            }
        }
    }

    fn blocking_test_checkpoint(response: &AppendResponse) -> RecorderCheckpoint {
        RecorderCheckpoint {
            consumer: CheckpointConsumerId("blocking-mutation-consumer".to_string()),
            upto_offset: response.last_offset.clone(),
            schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
            committed_at_ms: 1_700_000_000_500,
        }
    }

    fn sample_event(event_id: &str, pane_id: u64, sequence: u64, text: &str) -> RecorderEvent {
        RecorderEvent {
            schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
            event_id: event_id.to_string(),
            pane_id,
            session_id: Some("sess-1".to_string()),
            workflow_id: None,
            correlation_id: Some("corr-1".to_string()),
            source: RecorderEventSource::RobotMode,
            occurred_at_ms: 1_700_000_000_000 + sequence,
            recorded_at_ms: 1_700_000_000_001 + sequence,
            sequence,
            causality: RecorderEventCausality {
                parent_event_id: None,
                trigger_event_id: None,
                root_event_id: None,
            },
            payload: RecorderEventPayload::IngressText {
                text: text.to_string(),
                encoding: RecorderTextEncoding::Utf8,
                redaction: RecorderRedactionLevel::None,
                ingress_kind: RecorderIngressKind::SendText,
            },
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct StubRecorderStorage {
        backend: RecorderBackendKind,
    }

    impl RecorderStorage for StubRecorderStorage {
        fn backend_kind(&self) -> RecorderBackendKind {
            self.backend
        }

        fn append_batch(
            &self,
            _req: AppendRequest,
        ) -> impl std::future::Future<Output = std::result::Result<AppendResponse, RecorderStorageError>>
        {
            std::future::ready(Err(RecorderStorageError::BackendUnavailable {
                backend: self.backend,
                message: "append_batch unused in StubRecorderStorage".to_string(),
            }))
        }

        fn flush(
            &self,
            _mode: FlushMode,
        ) -> impl std::future::Future<Output = std::result::Result<FlushStats, RecorderStorageError>>
        {
            std::future::ready(Ok(FlushStats {
                backend: self.backend,
                flushed_at_ms: 0,
                latest_offset: None,
            }))
        }

        fn read_checkpoint(
            &self,
            _consumer: &CheckpointConsumerId,
        ) -> impl std::future::Future<
            Output = std::result::Result<Option<RecorderCheckpoint>, RecorderStorageError>,
        > {
            std::future::ready(Ok(None))
        }

        fn commit_checkpoint(
            &self,
            _checkpoint: RecorderCheckpoint,
        ) -> impl std::future::Future<
            Output = std::result::Result<CheckpointCommitOutcome, RecorderStorageError>,
        > {
            std::future::ready(Ok(CheckpointCommitOutcome::NoopAlreadyAdvanced))
        }

        fn health(&self) -> impl std::future::Future<Output = RecorderStorageHealth> {
            std::future::ready(RecorderStorageHealth {
                backend: self.backend,
                degraded: false,
                queue_depth: 0,
                queue_capacity: 1,
                latest_offset: None,
                last_error: None,
            })
        }

        fn lag_metrics(
            &self,
        ) -> impl std::future::Future<
            Output = std::result::Result<RecorderStorageLag, RecorderStorageError>,
        > {
            std::future::ready(Ok(RecorderStorageLag {
                latest_offset: None,
                consumers: Vec::new(),
            }))
        }
    }

    fn test_config(path: &Path) -> AppendLogStorageConfig {
        AppendLogStorageConfig {
            data_path: path.join("events.log"),
            state_path: path.join("state.json"),
            queue_capacity: 4,
            max_batch_events: 16,
            max_batch_bytes: 128 * 1024,
            max_idempotency_entries: 8,
        }
    }

    fn recorder_test_config(path: &Path) -> RecorderStorageConfig {
        RecorderStorageConfig {
            backend: RecorderBackendKind::AppendLog,
            append_log: test_config(path),
            rusqlite: RusqliteStorageConfig {
                db_path: path.join("recorder.sqlite3"),
                queue_capacity: 4,
                max_batch_events: 256,
                max_batch_bytes: 128 * 1024,
                max_idempotency_entries: 8,
            },
        }
    }

    // AppendLogRecorderStorage::open refuses off Unix, so append-log tests are cfg(unix).
    #[cfg(unix)]
    #[test]
    fn bootstrap_selects_append_log_backend() {
        let dir = tempdir().unwrap();
        let config = recorder_test_config(dir.path());
        let storage = bootstrap_recorder_storage(config).unwrap();
        assert_eq!(storage.backend_kind(), RecorderBackendKind::AppendLog);
    }

    #[test]
    fn bootstrap_selects_rusqlite_backend_with_default_settings() {
        let dir = tempdir().unwrap();
        let mut config = recorder_test_config(dir.path());
        config.backend = RecorderBackendKind::Rusqlite;
        config.rusqlite = RusqliteStorageConfig {
            db_path: dir.path().join("recorder-defaults.sqlite3"),
            ..RusqliteStorageConfig::default()
        };

        let storage = bootstrap_recorder_storage(config).unwrap();
        assert_eq!(storage.backend_kind(), RecorderBackendKind::Rusqlite);
    }

    // An explicit append-log setting off Unix gets the refusal that names the
    // rusqlite setting, before any filesystem work: path admission used to run
    // first and failed natively on Windows with "Incorrect function".
    #[cfg(not(unix))]
    #[test]
    fn append_log_refuses_off_unix_before_touching_the_filesystem() {
        let dir = tempdir().unwrap();
        let nested = dir.path().join("nested");
        let Err(error) = AppendLogRecorderStorage::open(test_config(&nested)) else {
            panic!("the append log must not open off Unix");
        };
        let RecorderStorageError::Io(io) = &error else {
            panic!("expected the platform refusal, got {error}");
        };
        assert_eq!(io.kind(), std::io::ErrorKind::Unsupported, "{error}");
        assert!(
            error
                .to_string()
                .contains("set storage.recorder_backend = \"rusqlite\""),
            "{error}"
        );
        assert!(!nested.exists(), "the refusal must not create directories");
    }

    // `ft watch` bootstraps the configured backend and stops if it cannot open,
    // so the default must open on every platform this runs on. Before the
    // per-platform default, Windows defaulted to the append log, which refuses
    // to open there.
    #[test]
    fn platform_default_backend_opens_and_appends() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut config = recorder_test_config(dir.path());
            config.backend = RecorderBackendKind::platform_default();
            assert_eq!(
                config.backend,
                crate::config::StorageConfig::default().recorder_backend
            );
            #[cfg(unix)]
            assert_eq!(config.backend, RecorderBackendKind::AppendLog);
            #[cfg(not(unix))]
            assert_eq!(config.backend, RecorderBackendKind::Rusqlite);

            let storage = bootstrap_recorder_storage(config).unwrap();
            assert_eq!(
                storage.backend_kind(),
                RecorderBackendKind::platform_default()
            );
            storage
                .append_batch(AppendRequest {
                    batch_id: "platform-default".to_string(),
                    events: vec![sample_event("first", 1, 0, "one")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
        });
    }

    #[test]
    fn bootstrap_rusqlite_ignores_append_log_validation() {
        let dir = tempdir().unwrap();
        let mut config = recorder_test_config(dir.path());
        config.backend = RecorderBackendKind::Rusqlite;
        config.append_log.queue_capacity = 0; // invalid for append-log

        let storage = bootstrap_recorder_storage(config).unwrap();
        assert_eq!(storage.backend_kind(), RecorderBackendKind::Rusqlite);
    }

    #[cfg(not(feature = "frankensqlite-recorder"))]
    #[test]
    fn bootstrap_rejects_frankensqlite_before_creating_a_database() {
        let dir = tempdir().unwrap();
        let untouched_parent = dir.path().join("must-not-exist");
        let db_path = untouched_parent.join("recorder.sqlite3");
        let mut config = recorder_test_config(dir.path());
        config.backend = RecorderBackendKind::FrankenSqlite;
        config.rusqlite.db_path = db_path.clone();

        let expected = config.select_backend().unwrap_err();
        let high_level_config = crate::config::Config::from_toml_unvalidated(
            r#"
[storage]
recorder_backend = "frankensqlite"
"#,
        )
        .unwrap();
        assert_eq!(
            high_level_config.recorder_backend_selection().unwrap_err(),
            expected
        );
        assert_eq!(expected.requested(), RecorderBackendKind::FrankenSqlite);
        let error = bootstrap_recorder_storage(config).unwrap_err();
        assert!(matches!(
            error,
            RecorderStorageError::BackendSelection(actual) if actual == expected
        ));
        assert!(!untouched_parent.exists());
        assert!(!db_path.exists());
    }

    #[cfg(feature = "frankensqlite-recorder")]
    #[test]
    fn bootstrap_opens_live_frankensqlite_and_refuses_corrupt_file_without_mutation() {
        let dir = tempdir().unwrap();
        let mut config = recorder_test_config(dir.path());
        config.backend = RecorderBackendKind::FrankenSqlite;

        assert_eq!(
            config.select_backend().unwrap(),
            RecorderBackendSelection::FrankenSqlite
        );
        let storage = bootstrap_recorder_storage(config.clone()).unwrap();
        assert_eq!(storage.backend_kind(), RecorderBackendKind::FrankenSqlite);
        let expected_db = config.frankensqlite_config().db_path;
        assert!(expected_db.exists(), "live events.fsqlite3 must be created");

        // Corrupt existing file must fail closed without mutating its sentinel bytes.
        let corrupt_path = dir.path().join("corrupt.fsqlite3");
        let sentinel = b"not-a-database-and-must-remain-byte-identical";
        std::fs::write(&corrupt_path, sentinel).unwrap();
        let err = FrankenSqliteRecorderStorage::open(FrankenSqliteStorageConfig {
            db_path: corrupt_path.clone(),
            ..FrankenSqliteStorageConfig::default()
        })
        .unwrap_err();
        assert_eq!(err.class(), RecorderStorageErrorClass::Corruption);
        assert_eq!(std::fs::read(&corrupt_path).unwrap().as_slice(), sentinel);
    }

    #[cfg(not(feature = "frankensqlite-recorder"))]
    #[test]
    fn bootstrap_rejection_does_not_mutate_an_existing_database_path() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("existing.sqlite3");
        let sentinel = b"not-a-database-and-must-remain-byte-identical";
        std::fs::write(&db_path, sentinel).unwrap();

        let mut config = recorder_test_config(dir.path());
        config.backend = RecorderBackendKind::FrankenSqlite;
        config.rusqlite.db_path = db_path.clone();

        let error = bootstrap_recorder_storage(config).unwrap_err();
        assert!(matches!(
            error,
            RecorderStorageError::BackendSelection(selection)
                if selection.requested() == RecorderBackendKind::FrankenSqlite
        ));
        let after = std::fs::read(&db_path).unwrap();
        assert_eq!(after.as_slice(), sentinel);
        assert!(!db_path.with_extension("sqlite3-wal").exists());
        assert!(!db_path.with_extension("sqlite3-shm").exists());
    }

    #[cfg(unix)]
    #[test]
    fn append_log_slot_admission_is_atomic_at_capacity_one() {
        let dir = tempdir().unwrap();
        let mut cfg = test_config(dir.path());
        cfg.queue_capacity = 1;
        let storage = Arc::new(AppendLogRecorderStorage::open(cfg).unwrap());
        let attempts = 32usize;
        let start = Arc::new(Barrier::new(attempts));
        let release = Arc::new(Barrier::new(attempts));
        let successes = Arc::new(AtomicUsize::new(0));

        let handles = (0..attempts)
            .map(|_| {
                let storage = Arc::clone(&storage);
                let start = Arc::clone(&start);
                let release = Arc::clone(&release);
                let successes = Arc::clone(&successes);
                std::thread::spawn(move || {
                    start.wait();
                    let guard = storage.try_acquire_slot().ok();
                    if guard.is_some() {
                        successes.fetch_add(1, Ordering::AcqRel);
                    }
                    release.wait();
                    drop(guard);
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(successes.load(Ordering::Acquire), 1);
        assert_eq!(storage.in_flight.load(Ordering::Acquire), 0);
    }

    #[test]
    fn rusqlite_slot_admission_is_atomic_at_capacity_one() {
        let dir = tempdir().unwrap();
        let cfg = RusqliteStorageConfig {
            db_path: dir.path().join("recorder.sqlite3"),
            queue_capacity: 1,
            max_batch_events: 16,
            max_batch_bytes: 128 * 1024,
            max_idempotency_entries: 8,
        };
        let storage = Arc::new(RusqliteRecorderStorage::open(cfg).unwrap());
        let attempts = 32usize;
        let start = Arc::new(Barrier::new(attempts));
        let release = Arc::new(Barrier::new(attempts));
        let successes = Arc::new(AtomicUsize::new(0));

        let handles = (0..attempts)
            .map(|_| {
                let storage = Arc::clone(&storage);
                let start = Arc::clone(&start);
                let release = Arc::clone(&release);
                let successes = Arc::clone(&successes);
                std::thread::spawn(move || {
                    start.wait();
                    let guard = storage.try_acquire_slot().ok();
                    if guard.is_some() {
                        successes.fetch_add(1, Ordering::AcqRel);
                    }
                    release.wait();
                    drop(guard);
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(successes.load(Ordering::Acquire), 1);
        assert_eq!(storage.in_flight.load(Ordering::Acquire), 0);
    }

    #[test]
    fn recorder_storage_config_serde_roundtrip() {
        let dir = tempdir().unwrap();
        let config = recorder_test_config(dir.path());
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("\"rusqlite\""));
        assert!(!json.contains("\"frankensqlite\""));
        let back: RecorderStorageConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.backend, RecorderBackendKind::AppendLog);
        assert_eq!(
            back.append_log.queue_capacity,
            config.append_log.queue_capacity
        );
        assert_eq!(
            back.append_log.max_batch_events,
            config.append_log.max_batch_events
        );
        assert_eq!(back.rusqlite.db_path, config.rusqlite.db_path);
    }

    #[test]
    fn recorder_storage_config_rejects_legacy_franken_sqlite_names() {
        let value = serde_json::json!({
            "backend": "franken_sqlite",
            "append_log": AppendLogStorageConfig::default(),
            "rusqlite": RusqliteStorageConfig::default()
        });
        assert!(serde_json::from_value::<RecorderStorageConfig>(value).is_err());

        let value = serde_json::json!({
            "backend": "rusqlite",
            "append_log": AppendLogStorageConfig::default(),
            "frankensqlite": RusqliteStorageConfig::default()
        });
        assert!(serde_json::from_value::<RecorderStorageConfig>(value).is_err());
    }

    #[test]
    fn bounded_slot_admission_rejects_second_live_guard() {
        let counter = AtomicUsize::new(0);
        let first = try_acquire_bounded_slot(&counter, 1).unwrap();

        let second = try_acquire_bounded_slot(&counter, 1);
        assert!(matches!(
            second,
            Err(RecorderStorageError::QueueFull { capacity: 1 })
        ));
        assert_eq!(counter.load(Ordering::Acquire), 1);

        drop(first);
        assert_eq!(counter.load(Ordering::Acquire), 0);
        let reacquired = try_acquire_bounded_slot(&counter, 1).unwrap();
        assert_eq!(counter.load(Ordering::Acquire), 1);
        drop(reacquired);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bounded_slot_admission_stays_at_capacity_one_under_contention() {
        let attempts = 32;
        let counter = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(attempts));
        let attempted = Arc::new(Barrier::new(attempts));
        let successes = Arc::new(AtomicUsize::new(0));
        let queue_full = Arc::new(AtomicUsize::new(0));

        std::thread::scope(|scope| {
            for _ in 0..attempts {
                let counter = Arc::clone(&counter);
                let start = Arc::clone(&start);
                let attempted = Arc::clone(&attempted);
                let successes = Arc::clone(&successes);
                let queue_full = Arc::clone(&queue_full);

                scope.spawn(move || {
                    start.wait();
                    let acquired = match try_acquire_bounded_slot(&counter, 1) {
                        Ok(guard) => {
                            successes.fetch_add(1, Ordering::AcqRel);
                            Some(guard)
                        }
                        Err(RecorderStorageError::QueueFull { capacity: 1 }) => {
                            queue_full.fetch_add(1, Ordering::AcqRel);
                            None
                        }
                        Err(err) => panic!("unexpected bounded-slot admission error: {err}"),
                    };
                    attempted.wait();
                    drop(acquired);
                });
            }
        });

        assert_eq!(successes.load(Ordering::Acquire), 1);
        assert_eq!(queue_full.load(Ordering::Acquire), attempts - 1);
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    #[test]
    fn concrete_storage_slot_admission_guards_share_bounded_helper() {
        #[cfg(unix)]
        {
            let append_dir = tempdir().unwrap();
            let mut append_config = test_config(append_dir.path());
            append_config.queue_capacity = 1;
            let append_storage = AppendLogRecorderStorage::open(append_config).unwrap();
            let append_first = append_storage.try_acquire_slot().unwrap();
            assert!(matches!(
                append_storage.try_acquire_slot(),
                Err(RecorderStorageError::QueueFull { capacity: 1 })
            ));
            drop(append_first);
        }

        let sqlite_dir = tempdir().unwrap();
        let mut sqlite_config = recorder_test_config(sqlite_dir.path()).rusqlite;
        sqlite_config.queue_capacity = 1;
        let sqlite_storage = RusqliteRecorderStorage::open(sqlite_config).unwrap();
        let sqlite_first = sqlite_storage.try_acquire_slot().unwrap();
        assert!(matches!(
            sqlite_storage.try_acquire_slot(),
            Err(RecorderStorageError::QueueFull { capacity: 1 })
        ));
        drop(sqlite_first);
    }

    #[cfg(unix)]
    async fn append_one(storage: &AppendLogRecorderStorage, n: u64) -> AppendResponse {
        storage
            .append_batch(AppendRequest {
                batch_id: format!("roll-{n}"),
                events: vec![sample_event(&format!("roll-{n}"), 3, n, &"x".repeat(200))],
                required_durability: DurabilityLevel::Appended,
                producer_ts_ms: n,
            })
            .await
            .unwrap()
    }

    #[cfg(unix)]
    const TINY_RETENTION: AppendLogRetention = AppendLogRetention {
        roll_at_bytes: 2_000,
        max_total_bytes: 6_000,
        ..AppendLogRetention::WATCHER_DEFAULT
    };

    #[cfg(unix)]
    const AGE_RETENTION: AppendLogRetention = AppendLogRetention {
        roll_at_bytes: u64::MAX,
        max_total_bytes: u64::MAX,
        max_age_ms: Some(100),
        roll_after_ms: Some(50),
    };

    #[cfg(unix)]
    async fn seal_one_at(storage: &AppendLogRecorderStorage, ordinal: u64, now_ms: u64) {
        append_one(storage, ordinal).await;
        let mut inner = storage.inner.lock().await;
        let report = AppendLogRecorderStorage::roll_and_prune_with_clock(
            &mut inner,
            AppendLogRetention {
                roll_at_bytes: 1,
                max_total_bytes: u64::MAX,
                ..AppendLogRetention::WATCHER_DEFAULT
            },
            || now_ms,
        )
        .unwrap();
        assert_eq!(report.rolled_segments, 1);
    }

    #[cfg(unix)]
    #[test]
    fn append_log_maintenance_expires_durable_prefix_after_reopen() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            for ordinal in 0..3 {
                seal_one_at(&storage, ordinal, 10 + ordinal * 10).await;
            }
            drop(storage);
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            {
                let mut inner = storage.inner.lock().await;
                assert_eq!(inner.sealed_metadata.len(), 3);
                assert_eq!(inner.sealed_metadata[0].sealed_at_ms, 10);
                let before = AppendLogRecorderStorage::maintain_retention_with_clock(
                    &mut inner,
                    AGE_RETENTION,
                    || 109,
                )
                .unwrap();
                assert_eq!(before.deleted_segments, 0);
                let at_cutoff = AppendLogRecorderStorage::maintain_retention_with_clock(
                    &mut inner,
                    AGE_RETENTION,
                    || 110,
                )
                .unwrap();
                assert_eq!(at_cutoff.deleted_segments, 1);
                assert_eq!(inner.next_ordinal, 3);
            }
            let reader =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            assert_eq!(reader.first_offset().ordinal, 1);
            assert_eq!(
                reader
                    .open_cursor_from_start()
                    .unwrap()
                    .next_batch(8)
                    .unwrap()
                    .len(),
                2
            );
            drop(reader);
            drop(storage);
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            {
                let mut inner = storage.inner.lock().await;
                assert_eq!(inner.sealed_metadata.len(), 2);
                let report = AppendLogRecorderStorage::maintain_retention_with_clock(
                    &mut inner,
                    AGE_RETENTION,
                    || 10_000,
                )
                .unwrap();
                assert_eq!(report.deleted_segments, 1);
                assert_eq!(inner.sealed_metadata[0].segment_id, 2);
            }
            assert_eq!(storage.sealed_segments().unwrap().len(), 1);
            assert_eq!(append_one(&storage, 3).await.first_offset.ordinal, 3);
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_timer_rolls_without_further_output_and_preserves_empty_anchor() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            let response = append_one(&storage, 0).await;
            let mut inner = storage.inner.lock().await;
            let started = inner.active_started_at_ms.unwrap();
            let before = AppendLogRecorderStorage::maintain_retention_with_clock(
                &mut inner,
                AGE_RETENTION,
                || started + 49,
            )
            .unwrap();
            assert_eq!(before.rolled_segments, 0);
            let due = AppendLogRecorderStorage::maintain_retention_with_clock(
                &mut inner,
                AGE_RETENTION,
                || started + 50,
            )
            .unwrap();
            assert_eq!(due.rolled_segments, 1);
            assert_eq!(inner.next_offset, 0);
            assert_eq!(inner.active_started_at_ms, None);
            assert_eq!(inner.sealed_metadata[0].sealed_at_ms, started + 50);
            assert_eq!(
                AppendLogRecorderStorage::latest_offset(&inner),
                Some(response.last_offset)
            );
            let idle = AppendLogRecorderStorage::maintain_retention_with_clock(
                &mut inner,
                AGE_RETENTION,
                || started + 10_000,
            )
            .unwrap();
            assert_eq!(idle.rolled_segments, 0);
            assert_eq!(idle.deleted_segments, 0);
            drop(inner);
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config).unwrap();
            assert_eq!(reopened.sealed_segments().unwrap().len(), 1);
            assert_eq!(
                reopened.inner.lock().await.sealed_metadata[0].sealed_at_ms,
                started + 50
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_age_policy_holds_checkpoints_and_backward_clock() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            seal_one_at(&storage, 0, 1000).await;
            seal_one_at(&storage, 1, 1010).await;
            {
                let mut inner = storage.inner.lock().await;
                for now_ms in [0, 999, 1000, 1099] {
                    let report = AppendLogRecorderStorage::maintain_retention_with_clock(
                        &mut inner,
                        AGE_RETENTION,
                        || now_ms,
                    )
                    .unwrap();
                    assert_eq!(report.deleted_segments, 0);
                }
            }
            storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("held-reader".to_string()),
                    upto_offset: storage.health().await.latest_offset.unwrap(),
                    schema_version: "v1".to_string(),
                    committed_at_ms: 1050,
                })
                .await
                .unwrap();
            append_one(&storage, 2).await;
            let mut inner = storage.inner.lock().await;
            let now_ms = inner.active_started_at_ms.unwrap() + 1000;
            let report = AppendLogRecorderStorage::maintain_retention_with_clock(
                &mut inner,
                AGE_RETENTION,
                || now_ms,
            )
            .unwrap();
            assert!(report.checkpoint_held);
            assert_eq!(report.rolled_segments, 0);
            assert_eq!(report.deleted_segments, 0);
            assert_eq!(inner.segment_id, 2);
            assert!(inner.next_offset > 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_unknown_or_mismatched_seal_age_holds_contiguous_prefix() {
        run_async_test(async {
            for case in ["missing", "wrong_bytes", "wrong_range", "unavailable_clock"] {
                let dir = tempdir().unwrap();
                let config = test_config(dir.path());
                let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
                for ordinal in 0..3 {
                    seal_one_at(
                        &storage,
                        ordinal,
                        if case == "unavailable_clock" && ordinal == 0 {
                            0
                        } else {
                            10 + ordinal
                        },
                    )
                    .await;
                }
                drop(storage);
                let mut state: PersistedState =
                    serde_json::from_slice(&std::fs::read(&config.state_path).unwrap()).unwrap();
                match case {
                    "missing" => {
                        state.sealed_metadata.remove(0);
                    }
                    "wrong_bytes" => state.sealed_metadata[0].bytes += 1,
                    "unavailable_clock" => {}
                    _ => {
                        state.sealed_metadata[0].first_ordinal += 1;
                        state.sealed_metadata[0].end_ordinal += 1;
                    }
                }
                std::fs::write(&config.state_path, state.canonical_bytes().unwrap()).unwrap();
                let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
                {
                    let mut inner = storage.inner.lock().await;
                    assert_eq!(inner.sealed_metadata.len(), 2);
                    let report = AppendLogRecorderStorage::maintain_retention_with_clock(
                        &mut inner,
                        AGE_RETENTION,
                        || 1000,
                    )
                    .unwrap();
                    assert!(report.unknown_age_held, "{case}");
                    assert_eq!(report.deleted_segments, 0);
                    // Byte retention still frees the prefix; it does not need
                    // an invented age for the legacy or mismatched segment.
                    let report = AppendLogRecorderStorage::maintain_retention_with_clock(
                        &mut inner,
                        AppendLogRetention {
                            max_total_bytes: 1,
                            ..AGE_RETENTION
                        },
                        || 1000,
                    )
                    .unwrap();
                    assert_eq!(report.deleted_segments, 2);
                }
                let reader =
                    AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                        .unwrap();
                assert_eq!(reader.first_offset().ordinal, 2);
                assert_eq!(
                    reader
                        .open_cursor_from_start()
                        .unwrap()
                        .next_batch(8)
                        .unwrap()
                        .len(),
                    1
                );
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_unpublished_seal_never_authorizes_age_deletion() {
        run_async_test(async {
            for fail_directory in [false, true] {
                let dir = tempdir().unwrap();
                let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
                seal_one_at(&storage, 0, 10).await;
                seal_one_at(&storage, 1, 20).await;
                append_one(&storage, 2).await;
                let mut inner = storage.inner.lock().await;
                if fail_directory {
                    directory_sync_test_hook::start(Some(0));
                } else {
                    inner
                        .state_file
                        .fail_after_rename
                        .store(true, Ordering::SeqCst);
                }
                let failed = AppendLogRecorderStorage::roll_and_prune_with_clock(
                    &mut inner,
                    AppendLogRetention {
                        roll_at_bytes: 1,
                        ..AGE_RETENTION
                    },
                    || 1000,
                );
                if fail_directory {
                    assert_eq!(directory_sync_test_hook::take().len(), 1);
                    assert!(inner.pending_seal.is_some());
                }
                assert!(failed.is_err());
                assert!(inner.roll_pending);
                assert_eq!(
                    list_sealed_segments(&inner.data_directory, "events.log")
                        .unwrap()
                        .len(),
                    3
                );
                assert!(matches!(
                    AppendLogRecorderStorage::prune_sealed(&mut inner, AGE_RETENTION, 10_000),
                    Err(RecorderStorageError::AppendLogNeedsRecovery)
                ));
                AppendLogRecorderStorage::settle_pending_roll_with_clock(&mut inner, || 2000)
                    .unwrap();
                assert!(!inner.roll_pending);
                assert_eq!(
                    inner.sealed_metadata.last().unwrap().sealed_at_ms,
                    if fail_directory { 2000 } else { 1000 }
                );
                let report =
                    AppendLogRecorderStorage::prune_sealed(&mut inner, AGE_RETENTION, 10_000)
                        .unwrap();
                assert_eq!(report.deleted_segments, 2);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_age_prune_failure_retires_only_deleted_receipts_and_recovers() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            for ordinal in 0..3 {
                seal_one_at(&storage, ordinal, 10 + ordinal).await;
            }
            {
                let mut inner = storage.inner.lock().await;
                inner.prune_test_error_segment = Some(1);
                assert!(
                    AppendLogRecorderStorage::maintain_retention_with_clock(
                        &mut inner,
                        AGE_RETENTION,
                        || 1000,
                    )
                    .is_err()
                );
                assert!(!inner.idempotency_cache.contains_key("roll-0"));
                assert!(inner.idempotency_cache.contains_key("roll-1"));
                assert!(inner.idempotency_cache.contains_key("roll-2"));
                assert_eq!(inner.sealed_metadata[0].segment_id, 1);
            }
            drop(storage);
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            {
                let mut inner = storage.inner.lock().await;
                assert_eq!(inner.sealed_metadata[0].segment_id, 1);
                let report = AppendLogRecorderStorage::maintain_retention_with_clock(
                    &mut inner,
                    AGE_RETENTION,
                    || 1000,
                )
                .unwrap();
                assert_eq!(report.deleted_segments, 1);
            }
            assert_eq!(append_one(&storage, 0).await.first_offset.ordinal, 3);
            let reader =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            assert_eq!(reader.first_offset().ordinal, 2);
            assert_eq!(
                reader
                    .open_cursor_from_start()
                    .unwrap()
                    .next_batch(8)
                    .unwrap()
                    .len(),
                2
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_age_prune_turn_is_bounded_and_continues_without_new_records() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            for ordinal in 0..40 {
                seal_one_at(&storage, ordinal, 10 + ordinal).await;
            }
            let mut inner = storage.inner.lock().await;
            let first = AppendLogRecorderStorage::maintain_retention_with_clock(
                &mut inner,
                AGE_RETENTION,
                || 1000,
            )
            .unwrap();
            assert_eq!(first.deleted_segments, RECORDER_AGE_PRUNE_BATCH as u64);
            let second = AppendLogRecorderStorage::maintain_retention_with_clock(
                &mut inner,
                AGE_RETENTION,
                || 1000,
            )
            .unwrap();
            assert_eq!(second.deleted_segments, 7);
            assert_eq!(inner.next_ordinal, 40);
            assert_eq!(inner.sealed_metadata[0].segment_id, 39);
            drop(inner);
            let reader =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            assert_eq!(reader.first_offset().ordinal, 39);
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_retention_admission_is_cancel_correct_and_shares_flush_capacity() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            for ordinal in 0..3 {
                seal_one_at(&storage, ordinal, 10 + ordinal).await;
            }
            let storage = storage.with_retention(AGE_RETENTION);
            let cancelled = crate::cx::for_testing();
            cancelled.cancel_with(
                crate::outcome::CancelKind::User,
                Some("retention pre-cancel"),
            );
            assert!(matches!(
                storage.maintain_retention_with_cx(&cancelled).await,
                Err(RecorderStorageError::BlockingOperation {
                    operation: "retention",
                    ..
                })
            ));
            let slot = storage.try_acquire_flush_slot().unwrap();
            let cx = crate::cx::for_testing();
            assert!(matches!(
                storage.maintain_retention_with_cx(&cx).await,
                Err(RecorderStorageError::QueueFull { capacity: 1 })
            ));
            assert_eq!(storage.sealed_segments().unwrap().len(), 3);
            drop(slot);
            // Exercise the actual selected-backend API used by the runtime's
            // idle maintenance tick, including its owned blocking worker.
            let selected = RecorderStorageInstance::AppendLog(storage);
            let report = selected.maintain_retention_with_cx(&cx).await.unwrap();
            assert_eq!(report.deleted_segments, 2);
            assert_eq!(report.rolled_segments, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_full_clock_registry_refuses_roll_before_namespace_changes() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let count = RECORDER_STATE_MAX_SEGMENTS_V1 as u64;
            let mut state = PersistedState {
                segment_id: count,
                next_ordinal: count,
                ..PersistedState::default()
            };
            for ordinal in 0..count {
                let file_name =
                    sealed_segment_file_name("events.log", ordinal, ordinal, ordinal + 1);
                let bytes = write_append_snapshot_fixture(
                    &dir.path().join(file_name),
                    &[sample_event(
                        &format!("registry-{ordinal}"),
                        1,
                        ordinal,
                        "held",
                    )],
                );
                state.sealed_metadata.push(SealedAppendLogMetadata {
                    segment_id: ordinal,
                    first_ordinal: ordinal,
                    end_ordinal: ordinal + 1,
                    bytes,
                    sealed_at_ms: 1000,
                });
            }
            std::fs::write(&config.state_path, state.canonical_bytes().unwrap()).unwrap();
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            append_one(&storage, count).await;
            let before = std::fs::read(&config.data_path).unwrap();
            let mut inner = storage.inner.lock().await;
            let result = AppendLogRecorderStorage::roll_and_prune_with_clock(
                &mut inner,
                AppendLogRetention {
                    roll_at_bytes: 1,
                    ..AGE_RETENTION
                },
                || 1000,
            );
            assert!(matches!(
                result,
                Err(RecorderStorageError::StateResourceLimit {
                    resource: "sealed_segment_count",
                    ..
                })
            ));
            assert!(!inner.roll_pending);
            assert!(inner.pending_seal.is_none());
            assert_eq!(inner.segment_id, count);
            assert_eq!(inner.next_ordinal, count + 1);
            assert_eq!(inner.sealed_metadata.len(), RECORDER_STATE_MAX_SEGMENTS_V1);
            assert_eq!(std::fs::read(&config.data_path).unwrap(), before);
            assert!(!dir.path().join("events.log.rolling").exists());
            AppendLogRecorderStorage::check_active_writer_identity(&inner).unwrap();

            // Once the prefix expires, capacity reclamation and the post-roll
            // pass must share one 32-segment age budget, not each consume it.
            let report = AppendLogRecorderStorage::roll_and_prune_with_clock(
                &mut inner,
                AppendLogRetention {
                    roll_at_bytes: 1,
                    ..AGE_RETENTION
                },
                || 2000,
            )
            .unwrap();
            assert_eq!(report.rolled_segments, 1);
            assert_eq!(report.deleted_segments, RECORDER_AGE_PRUNE_BATCH as u64);
            assert_eq!(
                inner.sealed_metadata[0].segment_id,
                RECORDER_AGE_PRUNE_BATCH as u64
            );
            assert_eq!(
                inner.sealed_metadata.len(),
                RECORDER_STATE_MAX_SEGMENTS_V1 + 1 - RECORDER_AGE_PRUNE_BATCH
            );
            drop(inner);
            let retained = storage.sealed_segments().unwrap();
            assert_eq!(
                retained.len(),
                RECORDER_STATE_MAX_SEGMENTS_V1 + 1 - RECORDER_AGE_PRUNE_BATCH
            );
            assert_eq!(retained[0].first_ordinal, RECORDER_AGE_PRUNE_BATCH as u64);
            for pair in retained.windows(2) {
                assert_eq!(pair[0].end_ordinal, pair[1].first_ordinal);
            }
            assert_eq!(retained.last().unwrap().end_ordinal, count + 1);
        });
    }

    #[test]
    fn sealed_segment_names_round_trip_and_reject_lookalikes() {
        let name = sealed_segment_file_name("events.log", 3, 40, 57);
        assert_eq!(
            name,
            "events.log.00000000000000000003.00000000000000000040-00000000000000000057"
        );
        assert_eq!(
            parse_sealed_segment_file_name("events.log", &name),
            Some((3, 40, 57))
        );
        for other in [
            "events.log",
            "events.log.rolling",
            "events.log.3.40-57",
            "other.log.00000000000000000003.00000000000000000040-00000000000000000057",
            "events.log.00000000000000000003.00000000000000000057-00000000000000000040",
        ] {
            assert_eq!(
                parse_sealed_segment_file_name("events.log", other),
                None,
                "{other}"
            );
        }
    }

    fn write_append_snapshot_fixture(path: &Path, events: &[RecorderEvent]) -> u64 {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .unwrap();
        for event in events {
            let payload = serde_json::to_vec(event).unwrap();
            file.write_all(&u32::try_from(payload.len()).unwrap().to_le_bytes())
                .unwrap();
            file.write_all(&payload).unwrap();
        }
        file.metadata().unwrap().len()
    }

    #[test]
    fn append_snapshot_reads_retained_segments_with_absolute_ordinals() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("events.log");
        let retained = dir
            .path()
            .join(sealed_segment_file_name("events.log", 3, 9, 11));
        let sealed_bytes = write_append_snapshot_fixture(
            &retained,
            &[
                sample_event("a", 1, 9, "first"),
                sample_event("b", 1, 10, "second"),
            ],
        );
        let active_bytes =
            write_append_snapshot_fixture(&data, &[sample_event("c", 1, 11, "third")]);
        let source = AppendLogEventReader::open(&data, AppendLogReadLimits::default()).unwrap();
        assert_eq!(source.first_offset().ordinal, 9);
        assert_eq!(source.first_offset().segment_id, 3);
        assert_eq!(source.snapshot_bytes(), sealed_bytes + active_bytes);
        assert_eq!(
            source.head_offset().unwrap(),
            RecorderOffset {
                segment_id: 4,
                byte_offset: active_bytes,
                ordinal: 12,
            }
        );
        let mut cursor = source.open_cursor_from_start().unwrap();
        let rows = cursor.next_batch(20).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.offset.ordinal)
                .collect::<Vec<_>>(),
            [9, 10, 11]
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.offset.segment_id)
                .collect::<Vec<_>>(),
            [3, 3, 4]
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.event.event_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert!(cursor.next_batch(20).unwrap().is_empty());
        assert_eq!(cursor.current_offset(), source.head_offset().unwrap());
        // Byte positions supplied by a caller cannot jump inside a JSON body.
        let mut sought = source
            .open_cursor(RecorderOffset {
                segment_id: 999,
                byte_offset: 13,
                ordinal: 10,
            })
            .unwrap();
        assert_eq!(sought.next_batch(1).unwrap()[0].event.event_id, "b");
    }

    #[test]
    fn append_snapshot_cursors_are_independent_and_handles_survive_rename() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("events.log");
        write_append_snapshot_fixture(
            &data,
            &[
                sample_event("a", 1, 0, "first"),
                sample_event("b", 1, 1, "second"),
            ],
        );
        let source = AppendLogEventReader::open(&data, AppendLogReadLimits::default()).unwrap();
        let mut left = source.open_cursor_from_start().unwrap();
        let mut right = source.open_cursor_from_start().unwrap();
        std::fs::rename(&data, dir.path().join("retained-old-log")).unwrap();
        write_append_snapshot_fixture(&data, &[sample_event("replacement", 2, 0, "other inode")]);
        assert_eq!(left.next_batch(1).unwrap()[0].event.event_id, "a");
        assert_eq!(right.next_batch(1).unwrap()[0].event.event_id, "a");
        assert_eq!(left.next_batch(1).unwrap()[0].event.event_id, "b");
        assert_eq!(right.next_batch(1).unwrap()[0].event.event_id, "b");
        assert!(left.next_batch(1).unwrap().is_empty());
        assert!(right.next_batch(1).unwrap().is_empty());
    }

    #[test]
    fn append_snapshot_refuses_rotation_during_admission() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("events.log");
        write_append_snapshot_fixture(&data, &[sample_event("old", 1, 0, "old")]);
        let rotated_data = data.clone();
        let sealed = dir
            .path()
            .join(sealed_segment_file_name("events.log", 0, 0, 1));
        APPEND_SNAPSHOT_ADMISSION_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::rename(&rotated_data, &sealed).unwrap();
                write_append_snapshot_fixture(&rotated_data, &[sample_event("new", 1, 1, "new")]);
            }));
        });
        let error = AppendLogEventReader::open(&data, AppendLogReadLimits::default())
            .err()
            .unwrap();
        assert!(error.to_string().contains("append_log_source_changed"));
        let source = AppendLogEventReader::open(&data, AppendLogReadLimits::default()).unwrap();
        let rows = source
            .open_cursor_from_start()
            .unwrap()
            .next_batch(10)
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.event.event_id.as_str())
                .collect::<Vec<_>>(),
            ["old", "new"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn append_snapshot_coexists_with_live_writer_and_freezes_its_head() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone())
                .unwrap()
                .with_retention(TINY_RETENTION);
            for ordinal in 0..30 {
                append_one(&storage, ordinal).await;
            }
            let state_before = std::fs::read(&config.state_path).unwrap();
            let source =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            let first = source.first_offset().ordinal;
            assert!(first > 0, "writer retention must have pruned the prefix");
            assert_eq!(source.head_offset().unwrap().ordinal, 30);
            assert_eq!(std::fs::read(&config.state_path).unwrap(), state_before);
            for ordinal in 30..60 {
                append_one(&storage, ordinal).await;
            }
            let rows = source
                .open_cursor_from_start()
                .unwrap()
                .next_batch(256)
                .unwrap();
            assert_eq!(
                rows.iter()
                    .map(|row| row.offset.ordinal)
                    .collect::<Vec<_>>(),
                (first..30).collect::<Vec<_>>()
            );
            assert_eq!(source.head_offset().unwrap().ordinal, 30);
        });
    }

    #[test]
    fn append_snapshot_refuses_incomplete_frames_without_repair() {
        for bytes in [
            vec![1, 2],
            vec![10, 0, 0, 0, b'{'],
            u32::MAX.to_le_bytes().to_vec(),
        ] {
            let dir = tempdir().unwrap();
            let data = dir.path().join("events.log");
            std::fs::write(&data, &bytes).unwrap();
            let error = AppendLogEventReader::open(&data, AppendLogReadLimits::default())
                .err()
                .unwrap();
            assert!(matches!(error, EventCursorError::Corrupt { .. }));
            assert_eq!(std::fs::read(&data).unwrap(), bytes);
            assert!(!dir.path().join("state.json").exists());
        }
        let dir = tempdir().unwrap();
        let data = dir.path().join("events.log");
        std::fs::write(&data, [1, 0, 0, 0, b'{']).unwrap();
        let source = AppendLogEventReader::open(&data, AppendLogReadLimits::default()).unwrap();
        let error = source
            .open_cursor_from_start()
            .unwrap()
            .next_batch(1)
            .err()
            .unwrap();
        assert!(error.to_string().contains("append_log_invalid_event"));
    }

    #[test]
    fn append_snapshot_rejects_mismatched_and_noncontiguous_segment_ranges() {
        for (second_segment, second_first) in [(2, 1), (1, 2), (1, 0)] {
            let dir = tempdir().unwrap();
            let data = dir.path().join("events.log");
            write_append_snapshot_fixture(&data, &[]);
            write_append_snapshot_fixture(
                &dir.path()
                    .join(sealed_segment_file_name("events.log", 0, 0, 1)),
                &[sample_event("first", 1, 0, "first")],
            );
            write_append_snapshot_fixture(
                &dir.path().join(sealed_segment_file_name(
                    "events.log",
                    second_segment,
                    second_first,
                    second_first + 1,
                )),
                &[sample_event("next", 1, 1, "next")],
            );
            let error = AppendLogEventReader::open(&data, AppendLogReadLimits::default())
                .err()
                .unwrap();
            assert!(
                error
                    .to_string()
                    .contains("append_log_noncontiguous_segments")
            );
        }
        let dir = tempdir().unwrap();
        let data = dir.path().join("events.log");
        write_append_snapshot_fixture(&data, &[]);
        write_append_snapshot_fixture(
            &dir.path()
                .join(sealed_segment_file_name("events.log", 0, 0, 2)),
            &[sample_event("only-one", 1, 0, "one")],
        );
        let error = AppendLogEventReader::open(&data, AppendLogReadLimits::default())
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("append_log_sealed_range_mismatch")
        );
    }

    #[test]
    fn append_snapshot_enforces_byte_record_entry_and_segment_budgets() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("events.log");
        let bytes = write_append_snapshot_fixture(
            &data,
            &[
                sample_event("a", 1, 0, "first"),
                sample_event("b", 1, 1, "second"),
            ],
        );
        for (limits, reason) in [
            (
                AppendLogReadLimits {
                    max_snapshot_bytes: bytes - 1,
                    ..Default::default()
                },
                "append_log_snapshot_byte_limit",
            ),
            (
                AppendLogReadLimits {
                    max_records: 1,
                    ..Default::default()
                },
                "append_log_snapshot_record_limit",
            ),
            (
                AppendLogReadLimits {
                    max_record_payload_bytes: 1,
                    ..Default::default()
                },
                "append_log_record_payload_limit",
            ),
        ] {
            let error = AppendLogEventReader::open(&data, limits).err().unwrap();
            assert!(error.to_string().contains(reason), "{error}");
        }
        write_append_snapshot_fixture(&dir.path().join("unrelated"), &[]);
        let error = AppendLogEventReader::open(
            &data,
            AppendLogReadLimits {
                max_directory_entries: 1,
                ..Default::default()
            },
        )
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .contains("append_log_directory_entry_limit")
        );
        write_append_snapshot_fixture(
            &dir.path()
                .join(sealed_segment_file_name("events.log", 0, 0, 1)),
            &[sample_event("old", 1, 0, "old")],
        );
        let error = AppendLogEventReader::open(
            &data,
            AppendLogReadLimits {
                max_segments: 1,
                ..Default::default()
            },
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("append_log_segment_limit"));
    }

    #[test]
    fn append_snapshot_requires_existing_regular_source_and_honors_cancellation() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing").join("events.log");
        assert!(AppendLogEventReader::open(&missing, AppendLogReadLimits::default()).is_err());
        assert!(!missing.parent().unwrap().exists());
        let data = dir.path().join("events.log");
        write_append_snapshot_fixture(&data, &[sample_event("a", 1, 0, "first")]);
        let cx = crate::cx::Cx::for_testing();
        let source =
            AppendLogEventReader::open_with_cx(&cx, &data, AppendLogReadLimits::default()).unwrap();
        let mut cursor = source.open_cursor_from_start().unwrap();
        cx.cancel_with(
            crate::outcome::CancelKind::User,
            Some("read test cancellation"),
        );
        assert!(
            cursor
                .next_batch(1)
                .err()
                .unwrap()
                .to_string()
                .contains("append_log_read_cancelled")
        );
        assert!(
            AppendLogEventReader::open_with_cx(&cx, &data, AppendLogReadLimits::default())
                .err()
                .unwrap()
                .to_string()
                .contains("append_log_read_cancelled")
        );
        #[cfg(unix)]
        {
            let alias = dir.path().join("aliased.log");
            std::os::unix::fs::symlink(&data, &alias).unwrap();
            assert!(AppendLogEventReader::open(&alias, AppendLogReadLimits::default()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn append_log_rolls_into_sealed_segments_and_stays_under_budget() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path()))
                .unwrap()
                .with_retention(TINY_RETENTION);
            let mut last = None;
            for n in 0..200 {
                let response = append_one(&storage, n).await;
                // Ordinals never restart across rolls.
                assert_eq!(response.first_offset.ordinal, n);
                last = Some(response);
            }
            let sealed = storage.sealed_segments().unwrap();
            assert!(sealed.len() >= 2, "{sealed:?}");
            let sealed_bytes: u64 = sealed.iter().map(|segment| segment.bytes).sum();
            assert!(
                sealed_bytes <= TINY_RETENTION.max_total_bytes,
                "{sealed_bytes}"
            );
            // Retained segments are contiguous and end where the active log starts.
            for pair in sealed.windows(2) {
                assert_eq!(pair[0].end_ordinal, pair[1].first_ordinal);
                assert_eq!(pair[0].segment_id + 1, pair[1].segment_id);
            }
            assert!(sealed[0].first_ordinal > 0, "oldest segments were deleted");
            let active = std::fs::metadata(dir.path().join("events.log"))
                .unwrap()
                .len();
            assert!(active < TINY_RETENTION.roll_at_bytes + 1_000, "{active}");
            // The final record sits in the active log, or in the newest sealed
            // segment when that very append triggered the roll.
            let last = last.unwrap().last_offset;
            let newest = sealed.last().unwrap();
            if last.segment_id == newest.segment_id {
                assert!(
                    (newest.first_ordinal..newest.end_ordinal).contains(&last.ordinal),
                    "{last:?} vs {newest:?}"
                );
            } else {
                assert_eq!(last.segment_id, newest.segment_id + 1);
                assert!(last.ordinal >= newest.end_ordinal);
            }
            assert!(!dir.path().join("events.log.rolling").exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_retention_retires_pruned_receipts_and_reappends_retries() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone())
                .unwrap()
                .with_retention(AppendLogRetention {
                    roll_at_bytes: 1,
                    max_total_bytes: 1,
                    ..AppendLogRetention::WATCHER_DEFAULT
                });
            let first = append_one(&storage, 0).await;
            let retained = append_one(&storage, 1).await;
            let sealed = storage.sealed_segments().unwrap();
            assert_eq!(sealed.len(), 1);
            assert_eq!(sealed[0].segment_id, retained.first_offset.segment_id);

            let replay = append_one(&storage, 1).await;
            assert!(replay.was_idempotent_replay);
            assert_eq!(replay.first_offset, retained.first_offset);
            assert_eq!(replay.last_offset, retained.last_offset);

            // The first receipt's bytes are gone. Retrying must publish fresh
            // records, not return its obsolete segment/ordinal as a success.
            let retry = append_one(&storage, 0).await;
            assert!(!retry.was_idempotent_replay);
            assert_eq!(retry.first_offset.ordinal, 2);
            assert_ne!(retry.first_offset, first.first_offset);
            {
                let inner = storage.inner.lock().await;
                assert_eq!(inner.idempotency_cache.len(), 1);
                assert!(inner.idempotency_cache.contains_key("roll-0"));
                assert_eq!(
                    inner
                        .idempotency_order
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    ["roll-0"]
                );
            }

            // Use the production reader and ordinary reopen as the data oracle,
            // independently of the receipt cache being repaired.
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config.clone()).unwrap();
            assert_eq!(
                reopened.health().await.latest_offset,
                Some(retry.last_offset.clone())
            );
            let source =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            let rows = source
                .open_cursor_from_start()
                .unwrap()
                .next_batch(8)
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].offset, retry.first_offset);
            assert_eq!(rows[0].event.event_id, "roll-0");
            assert_eq!(source.head_offset().unwrap().ordinal, 3);
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_replay_does_not_prune_its_returned_receipt_from_a_pending_backlog() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let mut storage = AppendLogRecorderStorage::open(config.clone())
                .unwrap()
                .with_retention(AppendLogRetention {
                    roll_at_bytes: 1,
                    max_total_bytes: u64::MAX,
                    ..AppendLogRetention::WATCHER_DEFAULT
                });
            let first = append_one(&storage, 0).await;
            // Leave a full active log, as after a roll deferred before namespace
            // mutation. A retained old receipt must not trigger that maintenance.
            storage.retention = None;
            append_one(&storage, 1).await;
            let storage = storage.with_retention(AppendLogRetention {
                roll_at_bytes: 1,
                max_total_bytes: 1,
                ..AppendLogRetention::WATCHER_DEFAULT
            });

            let replay = append_one(&storage, 0).await;
            assert!(replay.was_idempotent_replay);
            assert_eq!(replay.first_offset, first.first_offset);
            let source =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            let rows = source
                .open_cursor_from_start()
                .unwrap()
                .next_batch(8)
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].offset, replay.first_offset);
            assert_eq!(rows[0].event.event_id, "roll-0");
            assert_eq!(rows[1].event.event_id, "roll-1");
            assert_eq!(source.head_offset().unwrap().ordinal, 2);

            // Fresh traffic still performs the deferred roll and reclamation.
            let fresh = append_one(&storage, 2).await;
            assert_eq!(fresh.first_offset.ordinal, 2);
            let sealed = storage.sealed_segments().unwrap();
            assert_eq!(sealed.len(), 1);
            assert_eq!(sealed[0].first_ordinal, 1);
            let inner = storage.inner.lock().await;
            assert!(!inner.idempotency_cache.contains_key("roll-0"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn append_log_partial_prune_retires_only_successfully_deleted_receipts() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone())
                .unwrap()
                .with_retention(AppendLogRetention {
                    roll_at_bytes: 1,
                    max_total_bytes: u64::MAX,
                    ..AppendLogRetention::WATCHER_DEFAULT
                });
            append_one(&storage, 0).await;
            let retained = append_one(&storage, 1).await;
            storage.inner.lock().await.prune_test_error_segment = Some(1);
            let storage = storage.with_retention(AppendLogRetention {
                roll_at_bytes: 1,
                max_total_bytes: 1,
                ..AppendLogRetention::WATCHER_DEFAULT
            });
            let fresh = append_one(&storage, 2).await;
            assert_eq!(fresh.first_offset.ordinal, 2);
            {
                let inner = storage.inner.lock().await;
                assert!(inner.last_error.is_some());
                assert!(!inner.idempotency_cache.contains_key("roll-0"));
                assert!(inner.idempotency_cache.contains_key("roll-1"));
                assert!(inner.idempotency_cache.contains_key("roll-2"));
                assert_eq!(
                    inner
                        .idempotency_order
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    ["roll-1", "roll-2"]
                );
            }
            assert_eq!(
                storage
                    .sealed_segments()
                    .unwrap()
                    .iter()
                    .map(|segment| segment.segment_id)
                    .collect::<Vec<_>>(),
                [1, 2]
            );
            let replay = append_one(&storage, 1).await;
            assert!(replay.was_idempotent_replay);
            assert_eq!(replay.first_offset, retained.first_offset);

            let retry = append_one(&storage, 0).await;
            assert!(!retry.was_idempotent_replay);
            assert_eq!(retry.first_offset.ordinal, 3);
            let source =
                AppendLogEventReader::open(&config.data_path, AppendLogReadLimits::default())
                    .unwrap();
            let rows = source
                .open_cursor_from_start()
                .unwrap()
                .next_batch(8)
                .unwrap();
            assert_eq!(
                rows.iter()
                    .map(|row| row.event.event_id.as_str())
                    .collect::<Vec<_>>(),
                ["roll-1", "roll-2", "roll-0"]
            );
            assert_eq!(rows[2].offset, retry.first_offset);
            let inner = storage.inner.lock().await;
            assert_eq!(inner.idempotency_cache.len(), 3);
            assert_eq!(
                inner
                    .idempotency_order
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["roll-1", "roll-2", "roll-0"]
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn reopen_after_rolls_continues_ordinals_even_with_stale_state() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            {
                let storage = AppendLogRecorderStorage::open(config.clone())
                    .unwrap()
                    .with_retention(TINY_RETENTION);
                for n in 0..40 {
                    append_one(&storage, n).await;
                }
                storage.flush(FlushMode::Durable).await.unwrap();
            }
            let reopened = AppendLogRecorderStorage::open(config.clone())
                .unwrap()
                .with_retention(TINY_RETENTION);
            assert_eq!(append_one(&reopened, 40).await.first_offset.ordinal, 40);
            drop(reopened);

            // A crash between the renames and the state save leaves state.json
            // behind the files; sealed names still place the active log.
            std::fs::remove_file(dir.path().join("state.json")).unwrap();
            std::fs::write(dir.path().join("events.log.rolling"), b"orphan").unwrap();
            let recovered = AppendLogRecorderStorage::open(config).unwrap();
            assert!(!dir.path().join("events.log.rolling").exists());
            let response = append_one(&recovered, 41).await;
            assert_eq!(response.first_offset.ordinal, 41);
            let sealed = recovered.sealed_segments().unwrap();
            assert_eq!(
                response.first_offset.segment_id,
                sealed.last().unwrap().segment_id + 1
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn roll_publication_failures_keep_new_writer_and_recover_exact_ordinals() {
        run_async_test(async {
            for fail_directory_sync in [true, false] {
                let dir = tempdir().unwrap();
                let config = test_config(dir.path());
                let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
                let first = append_one(&storage, 0).await;
                let before = std::fs::read(&config.data_path).unwrap();
                {
                    let mut inner = storage.inner.lock().await;
                    if fail_directory_sync {
                        directory_sync_test_hook::start(Some(0));
                    } else {
                        inner
                            .state_file
                            .fail_after_rename
                            .store(true, Ordering::SeqCst);
                    }
                    let result = AppendLogRecorderStorage::roll_and_prune(
                        &mut inner,
                        AppendLogRetention {
                            roll_at_bytes: 1,
                            max_total_bytes: u64::MAX,
                            ..AppendLogRetention::WATCHER_DEFAULT
                        },
                    );
                    if fail_directory_sync {
                        assert_eq!(directory_sync_test_hook::take().len(), 1);
                    }
                    assert!(result.is_err());
                    assert!(inner.roll_pending);
                    assert_eq!(inner.segment_id, first.last_offset.segment_id + 1);
                    assert_eq!(inner.next_offset, 0);

                    // Another failed sync must not clear the obligation, even
                    // though the writer itself has no partial data to repair.
                    directory_sync_test_hook::start(Some(0));
                    let repair = AppendLogRecorderStorage::repair_writer(&mut inner);
                    assert_eq!(directory_sync_test_hook::take().len(), 1);
                    assert!(repair.is_err());
                    assert!(inner.roll_pending);
                }
                let sealed = storage.sealed_segments().unwrap();
                assert_eq!(sealed.len(), 1);
                let sealed_path = dir.path().join(&sealed[0].file_name);
                assert_eq!(std::fs::read(&sealed_path).unwrap(), before);
                assert_eq!(std::fs::metadata(&config.data_path).unwrap().len(), 0);

                // Exercise the actual blocking-worker append path, not just the
                // rotation helper. It must settle the previous namespace first.
                let second = append_one(&storage, 1).await;
                assert_eq!(
                    second.first_offset.segment_id,
                    first.last_offset.segment_id + 1
                );
                assert_eq!(second.first_offset.byte_offset, 0);
                assert_eq!(second.first_offset.ordinal, 1);
                assert!(!storage.inner.lock().await.roll_pending);
                assert_eq!(std::fs::read(&sealed_path).unwrap(), before);
                storage.flush(FlushMode::Durable).await.unwrap();
                drop(storage);

                let reopened = AppendLogRecorderStorage::open(config).unwrap();
                assert_eq!(
                    reopened.health().await.latest_offset,
                    Some(second.last_offset)
                );
                assert_eq!(append_one(&reopened, 2).await.first_offset.ordinal, 2);
                assert_eq!(std::fs::read(sealed_path).unwrap(), before);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn uncertain_roll_namespace_cannot_be_cleared_by_data_writer_repair() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            let first = append_one(&storage, 0).await;
            let before = std::fs::read(&config.data_path).unwrap();
            let sealed_name = sealed_segment_file_name("events.log", 0, 0, 1);
            {
                let mut inner = storage.inner.lock().await;
                // The first rename happened, installing the successor failed,
                // and rollback failed too. The old descriptor still has exactly
                // next_offset bytes, so data-only repair would wrongly succeed.
                inner
                    .data_directory
                    .rename(&inner.data_name, &inner.data_directory, &sealed_name)
                    .unwrap();
                inner.roll_pending = true;
                inner.writer_failed = true;
                assert!(matches!(
                    AppendLogRecorderStorage::repair_writer(&mut inner),
                    Err(RecorderStorageError::AppendLogNeedsRecovery)
                ));
                assert!(inner.roll_pending);
                assert!(inner.writer_failed);
            }
            // A newly visible active name must not be mistaken for our writer.
            std::fs::write(&config.data_path, b"").unwrap();
            let retry = storage
                .append_batch(AppendRequest {
                    batch_id: "after-uncertain-namespace".to_string(),
                    events: vec![sample_event(
                        "not-written",
                        3,
                        1,
                        "must not reach sealed inode",
                    )],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 1,
                })
                .await;
            assert!(matches!(
                retry,
                Err(RecorderStorageError::AppendLogNeedsRecovery)
            ));
            assert!(matches!(
                storage.flush(FlushMode::Durable).await,
                Err(RecorderStorageError::AppendLogNeedsRecovery)
            ));
            assert!(matches!(
                storage
                    .commit_checkpoint(RecorderCheckpoint {
                        consumer: CheckpointConsumerId("reader".to_string()),
                        upto_offset: first.last_offset,
                        schema_version: "v1".to_string(),
                        committed_at_ms: 1,
                    })
                    .await,
                Err(RecorderStorageError::AppendLogNeedsRecovery)
            ));
            assert_eq!(
                std::fs::read(dir.path().join(&sealed_name)).unwrap(),
                before
            );
            assert_eq!(std::fs::metadata(&config.data_path).unwrap().len(), 0);
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config).unwrap();
            let second = append_one(&reopened, 1).await;
            assert_eq!(second.first_offset.ordinal, 1);
            assert_eq!(second.first_offset.segment_id, 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn pending_roll_settles_before_cached_receipts_flushes_and_checkpoints() {
        run_async_test(async {
            for operation in 0..3 {
                let dir = tempdir().unwrap();
                let config = test_config(dir.path());
                let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
                let first = append_one(&storage, 0).await;
                {
                    let mut inner = storage.inner.lock().await;
                    directory_sync_test_hook::start(Some(0));
                    let result = AppendLogRecorderStorage::roll_and_prune(
                        &mut inner,
                        AppendLogRetention {
                            roll_at_bytes: 1,
                            max_total_bytes: u64::MAX,
                            ..AppendLogRetention::WATCHER_DEFAULT
                        },
                    );
                    assert_eq!(directory_sync_test_hook::take().len(), 1);
                    assert!(result.is_err());
                    assert!(inner.roll_pending);
                }
                match operation {
                    0 => {
                        let replay = append_one(&storage, 0).await;
                        assert!(replay.was_idempotent_replay);
                        assert_eq!(replay.last_offset, first.last_offset);
                    }
                    1 => {
                        assert_eq!(
                            storage
                                .flush(FlushMode::Durable)
                                .await
                                .unwrap()
                                .latest_offset,
                            Some(first.last_offset),
                        );
                    }
                    _ => {
                        storage
                            .commit_checkpoint(RecorderCheckpoint {
                                consumer: CheckpointConsumerId("settled-reader".to_string()),
                                upto_offset: first.last_offset,
                                schema_version: "v1".to_string(),
                                committed_at_ms: 1,
                            })
                            .await
                            .unwrap();
                    }
                }
                assert!(!storage.inner.lock().await.roll_pending);
                assert_eq!(storage.sealed_segments().unwrap().len(), 1);
                assert_eq!(std::fs::metadata(&config.data_path).unwrap().len(), 0);
                drop(storage);
                let reopened = AppendLogRecorderStorage::open(config).unwrap();
                assert_eq!(append_one(&reopened, 1).await.first_offset.ordinal, 1);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn tiny_retention_budget_preserves_the_recovery_anchor_across_reopen() {
        run_async_test(async {
            for budget in [0, 1] {
                let dir = tempdir().unwrap();
                let config = test_config(dir.path());
                let retention = AppendLogRetention {
                    roll_at_bytes: 1,
                    max_total_bytes: budget,
                    ..AppendLogRetention::WATCHER_DEFAULT
                };
                for ordinal in 0..4 {
                    let storage = AppendLogRecorderStorage::open(config.clone())
                        .unwrap()
                        .with_retention(retention);
                    let receipt = append_one(&storage, ordinal).await;
                    assert_eq!(receipt.first_offset.ordinal, ordinal);
                    assert_eq!(receipt.first_offset.segment_id, ordinal);
                    let sealed = storage.sealed_segments().unwrap();
                    assert_eq!(sealed.len(), 1, "the newest recovery anchor must remain");
                    assert_eq!(sealed[0].segment_id, ordinal);
                    assert_eq!(sealed[0].end_ordinal, ordinal + 1);
                    assert_eq!(
                        storage.health().await.latest_offset,
                        Some(receipt.last_offset)
                    );
                }
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn exhausted_segment_identity_refuses_roll_before_namespace_mutation() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            append_one(&storage, 0).await;
            let before = std::fs::read(&config.data_path).unwrap();
            {
                let mut inner = storage.inner.lock().await;
                inner.segment_id = u64::MAX;
                assert!(matches!(
                    AppendLogRecorderStorage::roll_and_prune(
                        &mut inner,
                        AppendLogRetention {
                            roll_at_bytes: 1,
                            max_total_bytes: u64::MAX,
                            ..AppendLogRetention::WATCHER_DEFAULT
                        }
                    ),
                    Err(RecorderStorageError::InvalidRequest { .. })
                ));
                assert!(!inner.roll_pending);
            }
            assert_eq!(std::fs::read(&config.data_path).unwrap(), before);
            assert!(storage.sealed_segments().unwrap().is_empty());
            assert!(!dir.path().join("events.log.rolling").exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn reopen_refuses_exhausted_segment_and_ordinal_authority() {
        run_async_test(async {
            for exhaust_segment in [true, false] {
                let dir = tempdir().unwrap();
                let config = test_config(dir.path());
                let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
                append_one(&storage, 0).await;
                drop(storage);
                let before = std::fs::read(&config.data_path).unwrap();
                let (segment, first, end) = if exhaust_segment {
                    (u64::MAX, 0, 1)
                } else {
                    (0, u64::MAX - 1, u64::MAX)
                };
                let sealed =
                    dir.path()
                        .join(sealed_segment_file_name("events.log", segment, first, end));
                std::fs::write(&sealed, &before).unwrap();
                assert!(matches!(
                    AppendLogRecorderStorage::open(config.clone()),
                    Err(RecorderStorageError::InvalidRequest { .. })
                ));
                assert_eq!(std::fs::read(&config.data_path).unwrap(), before);
                assert_eq!(std::fs::read(sealed).unwrap(), before);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn latest_offset_survives_a_roll_that_empties_the_active_log() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone())
                .unwrap()
                .with_retention(AppendLogRetention {
                    roll_at_bytes: 1,
                    max_total_bytes: u64::MAX,
                    ..AppendLogRetention::WATCHER_DEFAULT
                });
            let response = append_one(&storage, 0).await;
            assert_eq!(
                std::fs::metadata(dir.path().join("events.log"))
                    .unwrap()
                    .len(),
                0
            );
            assert_eq!(
                storage.health().await.latest_offset,
                Some(response.last_offset.clone())
            );
            storage.flush(FlushMode::Durable).await.unwrap();
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config).unwrap();
            assert_eq!(
                reopened.health().await.latest_offset,
                Some(response.last_offset)
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_checkpointed_consumer_pins_the_log_against_rolling() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path()))
                .unwrap()
                .with_retention(TINY_RETENTION);
            let first = append_one(&storage, 0).await;
            storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("indexer".to_string()),
                    upto_offset: first.last_offset,
                    schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                    committed_at_ms: 1,
                })
                .await
                .unwrap();
            for n in 1..60 {
                append_one(&storage, n).await;
            }
            assert!(storage.sealed_segments().unwrap().is_empty());
            let active = std::fs::metadata(dir.path().join("events.log"))
                .unwrap()
                .len();
            assert!(active > TINY_RETENTION.max_total_bytes, "{active}");
        });
    }

    #[test]
    fn latest_offsets_identify_last_record_before_and_after_reopen() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                let mut storage = bootstrap_recorder_storage(config.clone()).unwrap();
                assert_eq!(storage.health().await.latest_offset, None);
                assert_eq!(storage.lag_metrics().await.unwrap().latest_offset, None);
                assert_eq!(
                    storage
                        .flush(FlushMode::Durable)
                        .await
                        .unwrap()
                        .latest_offset,
                    None
                );

                for batch in 0..3 {
                    let response = storage
                        .append_batch(AppendRequest {
                            batch_id: format!("latest-{batch}"),
                            events: vec![
                                sample_event(&format!("first-{batch}"), 7, batch * 2, "界面"),
                                sample_event(
                                    &format!("last-{batch}"),
                                    7,
                                    batch * 2 + 1,
                                    "longer 🚀 payload",
                                ),
                            ],
                            required_durability: DurabilityLevel::Fsync,
                            producer_ts_ms: batch,
                        })
                        .await
                        .unwrap();
                    let expected = Some(response.last_offset);
                    assert_eq!(
                        storage
                            .flush(FlushMode::Durable)
                            .await
                            .unwrap()
                            .latest_offset,
                        expected
                    );
                    assert_eq!(storage.health().await.latest_offset, expected);
                    assert_eq!(storage.lag_metrics().await.unwrap().latest_offset, expected);
                    drop(storage);

                    storage = bootstrap_recorder_storage(config.clone()).unwrap();
                    assert_eq!(
                        storage
                            .flush(FlushMode::Durable)
                            .await
                            .unwrap()
                            .latest_offset,
                        expected
                    );
                    assert_eq!(storage.health().await.latest_offset, expected);
                    assert_eq!(storage.lag_metrics().await.unwrap().latest_offset, expected);
                }
            }
        });
    }

    #[test]
    fn rusqlite_durability_policy_delete_roundtrip() {
        run_async_test(rusqlite_durability_policy_roundtrip(false));
    }

    #[test]
    fn rusqlite_durability_policy_wal_roundtrip() {
        run_async_test(rusqlite_durability_policy_roundtrip(true));
    }

    async fn rusqlite_durability_policy_roundtrip(wal: bool) {
        let dir = tempdir().unwrap();
        let config = recorder_test_config(dir.path()).rusqlite;
        let expected_mode = if wal { "wal" } else { "delete" };
        if wal {
            let seed = Connection::open(&config.db_path).unwrap();
            let mode: String = seed
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "wal");
            seed.execute_batch("PRAGMA synchronous = NORMAL; CREATE TABLE seed (id INTEGER);")
                .unwrap();
        }

        for ordinal in 0..2 {
            let storage = RusqliteRecorderStorage::open(config.clone()).unwrap();
            {
                let inner = storage.inner.lock().await;
                let mode: String = inner
                    .conn
                    .query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
                    .unwrap();
                let synchronous: i64 = inner
                    .conn
                    .query_row("PRAGMA main.synchronous", [], |row| row.get(0))
                    .unwrap();
                let fullfsync: i64 = inner
                    .conn
                    .query_row("PRAGMA fullfsync", [], |row| row.get(0))
                    .unwrap();
                eprintln!(
                    "recorder durability open: mode={mode}, reopen={ordinal}, synchronous={synchronous}, fullfsync={fullfsync}"
                );
                assert_eq!(mode, expected_mode, "opening must preserve journal mode");
                assert_eq!(
                    synchronous, 3,
                    "persistent recorder must explicitly use EXTRA"
                );
                assert_eq!(fullfsync, 1, "request fullfsync on supporting platforms");
            }
            let response = storage
                .append_batch(AppendRequest {
                    batch_id: format!("durability-{ordinal}"),
                    events: vec![sample_event(
                        &format!("durability-{ordinal}"),
                        7,
                        ordinal,
                        "payload",
                    )],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: ordinal,
                })
                .await
                .unwrap();
            assert_eq!(response.backend, RecorderBackendKind::Rusqlite);
            assert_eq!(response.accepted_count, 1);
            assert_eq!(response.committed_durability, DurabilityLevel::Fsync);
            assert_eq!(response.last_offset.ordinal, ordinal);
            let checkpoint = RecorderCheckpoint {
                consumer: CheckpointConsumerId("durability-reader".to_string()),
                upto_offset: response.last_offset.clone(),
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: ordinal,
            };
            assert_eq!(
                storage.commit_checkpoint(checkpoint).await.unwrap(),
                CheckpointCommitOutcome::Advanced
            );
            let flushed = storage.flush(FlushMode::Durable).await.unwrap();
            assert_eq!(flushed.backend, RecorderBackendKind::Rusqlite);
            assert_eq!(flushed.latest_offset, Some(response.last_offset));
            drop(storage);

            let reader = Connection::open_with_flags(
                &config.db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let count: i64 = reader
                .query_row("SELECT COUNT(*) FROM recorder_events", [], |row| row.get(0))
                .unwrap();
            let checkpoint: i64 = reader
                .query_row(
                    "SELECT ordinal FROM recorder_checkpoints WHERE consumer = 'durability-reader'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let integrity: String = reader
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, i64::try_from(ordinal + 1).unwrap());
            assert_eq!(checkpoint, i64::try_from(ordinal).unwrap());
            assert_eq!(integrity, "ok");
            eprintln!(
                "recorder durability reopen: mode={expected_mode}, events={count}, checkpoint={checkpoint}, integrity={integrity}"
            );
        }
    }

    #[test]
    fn rusqlite_durability_policy_rejects_volatile_public_storage() {
        let config = RusqliteStorageConfig {
            db_path: PathBuf::from(":memory:"),
            ..RusqliteStorageConfig::default()
        };
        let error = RusqliteRecorderStorage::open(config)
            .expect_err("a volatile database cannot acknowledge persistent recorder writes");
        assert!(
            matches!(error, RecorderStorageError::InvalidRequest { ref message }
            if message.contains("persistent journal")),
            "{error}"
        );
    }

    #[test]
    fn rusqlite_durability_policy_normalizes_weak_connections_without_changing_journal() {
        for mode in ["DELETE", "TRUNCATE", "PERSIST", "WAL"] {
            let dir = tempdir().unwrap();
            let conn = Connection::open(dir.path().join("policy.sqlite3")).unwrap();
            let actual: String = conn
                .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(actual, mode.to_ascii_lowercase());
            conn.execute_batch("PRAGMA synchronous = OFF; PRAGMA fullfsync = OFF;")
                .unwrap();
            configure_rusqlite_durability(&conn).unwrap();
            let settings: (String, i64, i64) = conn.query_row(
                "SELECT journal_mode, synchronous, fullfsync FROM pragma_journal_mode, pragma_synchronous, pragma_fullfsync",
                [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap();
            assert_eq!(settings, (actual, 3, 1));
            initialize_rusqlite_schema(&conn).unwrap();
            eprintln!("recorder policy normalized: mode={mode}, synchronous=3, fullfsync=1");
        }
    }

    #[test]
    fn rusqlite_durability_policy_rejects_unsafe_journals_before_schema_changes() {
        for mode in ["MEMORY", "OFF"] {
            let dir = tempdir().unwrap();
            let conn = Connection::open(dir.path().join("unsafe.sqlite3")).unwrap();
            let actual: String = conn
                .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(actual, mode.to_ascii_lowercase());
            let error = configure_rusqlite_durability(&conn).unwrap_err();
            assert!(matches!(error, RecorderStorageError::InvalidRequest { .. }));
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                count, 0,
                "reject unsafe storage before recorder schema writes"
            );
            eprintln!("recorder unsafe journal rejected: mode={mode}, schema_objects={count}");
        }
        let temporary = Connection::open("").unwrap();
        assert!(matches!(
            configure_rusqlite_durability(&temporary),
            Err(RecorderStorageError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn rusqlite_checkpoint_contention_never_rewinds_delete() {
        rusqlite_checkpoint_contention_never_rewinds("DELETE");
    }

    #[test]
    fn rusqlite_checkpoint_contention_never_rewinds_wal() {
        rusqlite_checkpoint_contention_never_rewinds("WAL");
    }

    fn rusqlite_checkpoint_contention_never_rewinds(mode: &str) {
        use std::cell::RefCell;
        use std::sync::mpsc::{Receiver, Sender, channel};
        use std::time::Duration;

        // Only SQLite's real lock-contention callback releases the coordinator.
        // TLS keeps concurrent test cases independent; no callback re-enters SQL.
        thread_local! {
            static BUSY_GATE: RefCell<Option<(Sender<()>, Receiver<()>)>> = const { RefCell::new(None) };
        }
        for iteration in 0..10 {
            let dir = tempdir().unwrap();
            let config = recorder_test_config(dir.path()).rusqlite;
            let mut blocker = Connection::open(&config.db_path).unwrap();
            let actual_mode: String = blocker
                .query_row(&format!("PRAGMA journal_mode = {mode}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(actual_mode, mode.to_ascii_lowercase());
            let storage = RusqliteRecorderStorage::open(config).unwrap();
            let initial = RecorderCheckpoint {
                consumer: CheckpointConsumerId("contended-reader".to_string()),
                upto_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: 0,
            };
            run_async_test(async {
                storage
                    .append_batch(AppendRequest {
                        batch_id: "checkpoint-contention".to_string(),
                        events: (0..3)
                            .map(|ordinal| {
                                sample_event(&format!("event-{ordinal}"), 7, ordinal, "data")
                            })
                            .collect(),
                        required_durability: DurabilityLevel::Fsync,
                        producer_ts_ms: 0,
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    storage.commit_checkpoint(initial.clone()).await.unwrap(),
                    CheckpointCommitOutcome::Advanced
                );
            });
            let mut newer = initial.clone();
            newer.upto_offset.ordinal = 2;
            newer.committed_at_ms = 2;
            let mut delayed = initial;
            delayed.upto_offset.ordinal = 1;
            delayed.committed_at_ms = 1;

            let transaction = blocker
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            assert_eq!(transaction.execute(
                "UPDATE recorder_checkpoints SET ordinal = 2, committed_at_ms = 2 WHERE consumer = ?1",
                [&newer.consumer.0],
            ).unwrap(), 1);
            let (busy_tx, busy_rx) = channel();
            let (resume_tx, resume_rx) = channel();
            std::thread::scope(|scope| {
                let writer = scope.spawn(move || {
                    let busy_gate = Arc::new(StdMutex::new(Some((busy_tx, resume_rx))));
                    run_async_test(async {
                        {
                            let mut inner = storage.inner.lock().await;
                            inner.conn.busy_handler(Some(|_| {
                                BUSY_GATE.with(|gate| {
                                    let Some((entered, resume)) = gate.borrow_mut().take() else {
                                        return false;
                                    };
                                    entered.send(()).is_ok()
                                        && resume.recv_timeout(Duration::from_secs(10)).is_ok()
                                })
                            })).unwrap();
                            inner.checkpoint_test_hook = Some(RecorderBlockingTestHook {
                                before: {
                                    let busy_gate = Arc::clone(&busy_gate);
                                    Arc::new(move || {
                                        let pair = busy_gate
                                            .lock()
                                            .unwrap()
                                            .take()
                                            .expect("checkpoint busy gate installed once");
                                        BUSY_GATE.with(|gate| *gate.borrow_mut() = Some(pair));
                                    })
                                },
                                after: Arc::new(|| {
                                    BUSY_GATE.with(|gate| *gate.borrow_mut() = None);
                                }),
                            });
                        }
                        let result = storage.commit_checkpoint(delayed).await;
                        storage.inner.lock().await.checkpoint_test_hook = None;
                        let persisted = storage.read_checkpoint(&newer.consumer).await.unwrap();
                        let outcome = match &result {
                            Err(RecorderStorageError::CheckpointRegression { .. }) => "regression",
                            Ok(CheckpointCommitOutcome::Advanced) => "advanced",
                            _ => "unexpected",
                        };
                        eprintln!("recorder checkpoint contention: mode={mode}, iteration={iteration}, outcome={outcome}, persisted_ordinal={:?}", persisted.as_ref().map(|cp| cp.upto_offset.ordinal));
                        assert_eq!(persisted, Some(newer.clone()), "delayed writer must not overwrite newer checkpoint");
                        assert!(matches!(result, Err(RecorderStorageError::CheckpointRegression {
                            current_ordinal: 2, attempted_ordinal: 1, ..
                        })));
                        assert_eq!(storage.commit_checkpoint(newer).await.unwrap(), CheckpointCommitOutcome::NoopAlreadyAdvanced);
                        assert!(!storage.health().await.degraded);
                    });
                });
                busy_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("writer must reach actual SQLite lock contention");
                transaction.commit().unwrap();
                resume_tx.send(()).unwrap();
                writer.join().unwrap();
            });
        }
    }

    #[test]
    fn rusqlite_append_reader_seek_head_and_checkpoints() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = recorder_test_config(dir.path()).rusqlite;
            let storage = RusqliteRecorderStorage::open(config).unwrap();
            let events = vec![
                sample_event("sql-0", 7, 0, "zero"),
                sample_event("sql-1", 7, 1, "one"),
                sample_event("sql-2", 9, 2, "two"),
            ];

            let response = storage
                .append_batch(AppendRequest {
                    batch_id: "sqlite-batch".to_string(),
                    events: events.clone(),
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            assert_eq!(response.backend, RecorderBackendKind::Rusqlite);
            assert_eq!(response.accepted_count, 3);
            assert_eq!(response.first_offset.ordinal, 0);
            assert_eq!(response.last_offset.ordinal, 2);
            assert!(!response.was_idempotent_replay);

            let idempotent = storage
                .append_batch(AppendRequest {
                    batch_id: "sqlite-batch".to_string(),
                    events,
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            assert_eq!(idempotent.accepted_count, 3);
            assert_eq!(idempotent.last_offset.ordinal, 2);
            assert_eq!(idempotent.committed_durability, DurabilityLevel::Fsync);
            assert!(idempotent.was_idempotent_replay);

            let reader = storage.event_reader();
            let head = reader.head_offset().unwrap();
            assert_eq!(head.ordinal, 3);
            assert!(head.byte_offset > response.last_offset.byte_offset);

            let mut cursor = reader.open_cursor_at_ordinal(1).unwrap();
            assert_eq!(cursor.current_offset().ordinal, 1);
            let batch = cursor.next_batch(8).unwrap();
            assert_eq!(batch.len(), 2);
            assert_eq!(batch[0].event.event_id, "sql-1");
            assert_eq!(batch[0].offset.ordinal, 1);
            assert_eq!(batch[1].event.event_id, "sql-2");
            assert_eq!(cursor.current_offset().ordinal, 3);
            assert!(cursor.next_batch(8).unwrap().is_empty());

            let checkpoint = RecorderCheckpoint {
                consumer: CheckpointConsumerId("sqlite-indexer".to_string()),
                upto_offset: batch[0].offset.clone(),
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: crate::recording::epoch_ms_now(),
            };
            let outcome = storage.commit_checkpoint(checkpoint.clone()).await.unwrap();
            assert_eq!(outcome, CheckpointCommitOutcome::Advanced);
            let reread = storage
                .read_checkpoint(&CheckpointConsumerId("sqlite-indexer".to_string()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reread.upto_offset.ordinal, 1);

            let regression = RecorderCheckpoint {
                upto_offset: response.first_offset,
                ..checkpoint
            };
            let err = storage.commit_checkpoint(regression).await.unwrap_err();
            assert!(matches!(
                err,
                RecorderStorageError::CheckpointRegression { .. }
            ));

            let lag = storage.lag_metrics().await.unwrap();
            assert_eq!(lag.latest_offset.unwrap().ordinal, 2);
            assert_eq!(lag.consumers[0].offsets_behind, 1);
        });
    }

    // ft-pod45o: batch `index` of `size` events, each about 1.3 KiB stored.
    fn retention_batch(index: u64, size: u64) -> AppendRequest {
        AppendRequest {
            batch_id: format!("retention-{index}"),
            events: (0..size)
                .map(|n| {
                    let sequence = index * size + n;
                    sample_event(&format!("ret-{sequence}"), 1, sequence, &"x".repeat(1024))
                })
                .collect(),
            required_durability: DurabilityLevel::Appended,
            producer_ts_ms: index,
        }
    }

    // (oldest ordinal, newest ordinal, event count) of a recorder database.
    fn retention_event_range(conn: &Connection) -> (i64, i64, i64) {
        conn.query_row(
            "SELECT MIN(ordinal), MAX(ordinal), COUNT(*) FROM recorder_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    }

    #[test]
    fn rusqlite_retention_deletes_the_oldest_events_and_returns_their_pages() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut config = recorder_test_config(dir.path()).rusqlite;
            // Keep every receipt, so only retention removes them.
            config.max_idempotency_entries = 4096;
            let db_path = config.db_path.clone();
            let budget = 256 * 1024;

            // 800 events of about 1.3 KiB, recorded without a budget: a backlog
            // over four times the budget below.
            let storage = RusqliteRecorderStorage::open(config.clone()).unwrap();
            for index in 0..200 {
                storage
                    .append_batch(retention_batch(index, 4))
                    .await
                    .unwrap();
            }
            drop(storage);
            let backlog_len = std::fs::metadata(&db_path).unwrap().len();
            assert!(backlog_len > 4 * budget, "{backlog_len} byte backlog");

            let storage = RusqliteRecorderStorage::open(config)
                .unwrap()
                .with_retention(RusqliteRetention {
                    max_total_bytes: budget,
                });
            let mut previous_last = 799;
            for index in 200..250 {
                let response = storage
                    .append_batch(retention_batch(index, 4))
                    .await
                    .unwrap();
                assert_eq!(response.first_offset.ordinal, previous_last + 1);
                previous_last = response.last_offset.ordinal;
            }
            assert!(storage.health().await.last_error.is_none());

            let conn = Connection::open(&db_path).unwrap();
            let usage = SqlitePageUsage::read(&conn).unwrap();
            assert!(usage.used_bytes() <= budget, "{usage:?}");
            let (oldest, newest, count) = retention_event_range(&conn);
            assert_eq!(newest, 999);
            assert!(oldest > 0, "the oldest events were deleted");
            assert_eq!(
                count,
                newest - oldest + 1,
                "retained ordinals are contiguous"
            );

            // The database was created for incremental vacuum, so the backlog's
            // pages went back to the filesystem. What stays free is at most an
            // eighth of the budget, for the appends that follow to reuse.
            let auto_vacuum: i64 = conn
                .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                .unwrap();
            assert_eq!(auto_vacuum, 2);
            assert!(
                usage.free_pages * usage.page_size <= budget / 8,
                "{usage:?}"
            );
            let file_len = std::fs::metadata(&db_path).unwrap().len();
            assert_eq!(file_len, usage.page_count * usage.page_size);
            assert!(file_len <= budget + budget / 16, "{file_len} byte file");

            // Each remaining receipt covers a whole batch, so it still verifies
            // and its retry replays.
            let partial_receipts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM recorder_batches AS batch
                     WHERE (SELECT COUNT(*) FROM recorder_events AS event
                            WHERE event.batch_id = batch.batch_id) <> 4",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(partial_receipts, 0);
            let replay = storage.append_batch(retention_batch(249, 4)).await.unwrap();
            assert!(replay.was_idempotent_replay);
            assert_eq!(replay.last_offset.ordinal, 999);
            // A pruned batch has no receipt left, so its retry appends again
            // rather than failing verification of a receipt whose events are
            // gone.
            let retry = storage.append_batch(retention_batch(0, 4)).await.unwrap();
            assert!(!retry.was_idempotent_replay);
            assert_eq!(retry.first_offset.ordinal, 1000);
            assert!(storage.health().await.last_error.is_none());
        });
    }

    #[test]
    fn rusqlite_retention_keeps_events_a_consumer_has_not_acknowledged() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = recorder_test_config(dir.path()).rusqlite;
            let db_path = config.db_path.clone();
            let storage = RusqliteRecorderStorage::open(config)
                .unwrap()
                .with_retention(RusqliteRetention {
                    max_total_bytes: 128 * 1024,
                });
            // 40 events fit the budget, so nothing is deleted before the
            // checkpoint at ordinal 20.
            let mut pinned = None;
            for index in 0..10 {
                let response = storage
                    .append_batch(retention_batch(index, 4))
                    .await
                    .unwrap();
                if index == 5 {
                    pinned = Some(response.first_offset);
                }
            }
            let pinned = pinned.unwrap();
            assert_eq!(pinned.ordinal, 20);
            let consumer = CheckpointConsumerId("retention-indexer".to_string());
            let checkpoint = |upto_offset| RecorderCheckpoint {
                consumer: consumer.clone(),
                upto_offset,
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: crate::recording::epoch_ms_now(),
            };
            storage
                .commit_checkpoint(checkpoint(pinned.clone()))
                .await
                .unwrap();

            let mut last = None;
            for index in 10..110 {
                last = Some(
                    storage
                        .append_batch(retention_batch(index, 4))
                        .await
                        .unwrap()
                        .last_offset,
                );
            }
            let conn = Connection::open(&db_path).unwrap();
            let (oldest, newest, count) = retention_event_range(&conn);
            assert_eq!(
                oldest, 20,
                "everything below the checkpoint went, nothing above"
            );
            assert_eq!(count, newest - oldest + 1);
            assert!(SqlitePageUsage::read(&conn).unwrap().used_bytes() > 128 * 1024);

            // Acknowledging releases the events, and the next append prunes.
            storage
                .commit_checkpoint(checkpoint(last.unwrap()))
                .await
                .unwrap();
            storage.append_batch(retention_batch(110, 4)).await.unwrap();
            let (oldest, _, _) = retention_event_range(&conn);
            assert!(oldest > 20, "oldest retained ordinal {oldest}");
        });
    }

    #[test]
    fn rusqlite_retention_never_deletes_the_batch_just_appended() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut config = recorder_test_config(dir.path());
            config.backend = RecorderBackendKind::Rusqlite;
            let db_path = config.rusqlite.db_path.clone();
            // Through the bootstrap instance, as the watcher enables it.
            let storage = bootstrap_recorder_storage(config)
                .unwrap()
                .with_rusqlite_retention(RusqliteRetention { max_total_bytes: 1 });
            let conn = Connection::open(&db_path).unwrap();
            for index in 0..5 {
                let response = storage
                    .append_batch(retention_batch(index, 4))
                    .await
                    .unwrap();
                let (oldest, newest, count) = retention_event_range(&conn);
                assert_eq!(
                    (oldest, newest, count),
                    (
                        i64::try_from(response.first_offset.ordinal).unwrap(),
                        i64::try_from(response.last_offset.ordinal).unwrap(),
                        4
                    )
                );
            }
            // The head still follows the newest event.
            let reader = RusqliteEventReader::new(db_path);
            assert_eq!(reader.head_offset().unwrap().ordinal, 20);
        });
    }

    #[test]
    fn rusqlite_rejects_cached_response_from_a_different_backend_without_inserting_events() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = recorder_test_config(dir.path()).rusqlite;
            let storage = RusqliteRecorderStorage::open(config).unwrap();
            let poisoned = AppendResponse {
                backend: RecorderBackendKind::FrankenSqlite,
                accepted_count: 1,
                first_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                last_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                committed_durability: DurabilityLevel::Appended,
                committed_at_ms: 1,
                was_idempotent_replay: false,
            };
            let poisoned = CachedAppendReceipt {
                request_digest_sha256: "0".repeat(64),
                response: poisoned,
            };
            {
                let inner = storage.inner.lock().await;
                inner
                    .conn
                    .execute(
                        "INSERT INTO recorder_batches (batch_id, response_json, committed_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![
                            "poisoned-backend",
                            serde_json::to_string(&poisoned).unwrap(),
                            1_i64,
                        ],
                    )
                    .unwrap();
            }

            let error = storage
                .append_batch(AppendRequest {
                    batch_id: "poisoned-backend".to_string(),
                    events: vec![sample_event("must-not-insert", 7, 0, "payload")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                &error,
                RecorderStorageError::CorruptCachedResponse {
                    batch_id,
                    expected_backend: RecorderBackendKind::Rusqlite,
                    actual_backend: RecorderBackendKind::FrankenSqlite,
                } if batch_id == "poisoned-backend"
            ));
            assert_eq!(error.class(), RecorderStorageErrorClass::Corruption);

            let inner = storage.inner.lock().await;
            let event_count: i64 = inner
                .conn
                .query_row("SELECT COUNT(*) FROM recorder_events", [], |row| row.get(0))
                .unwrap();
            assert_eq!(event_count, 0);
        });
    }

    #[test]
    fn rusqlite_rejects_persisted_replay_receipt_without_inserting_events() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage =
                RusqliteRecorderStorage::open(recorder_test_config(dir.path()).rusqlite).unwrap();
            let event = sample_event("must-not-insert", 7, 0, "payload");
            let payload = serde_json::to_string(&event).unwrap();
            let poisoned = CachedAppendReceipt {
                request_digest_sha256: digest_serialized_event_payloads([payload.as_bytes()]),
                response: AppendResponse {
                    backend: RecorderBackendKind::Rusqlite,
                    accepted_count: 1,
                    first_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    },
                    last_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    },
                    committed_durability: DurabilityLevel::Appended,
                    committed_at_ms: 1,
                    was_idempotent_replay: true,
                },
            };
            {
                let inner = storage.inner.lock().await;
                inner
                    .conn
                    .execute(
                        "INSERT INTO recorder_batches (batch_id, response_json, committed_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![
                            "poisoned-replay",
                            serde_json::to_string(&poisoned).unwrap(),
                            1_i64,
                        ],
                    )
                    .unwrap();
            }

            let error = storage
                .append_batch(AppendRequest {
                    batch_id: "poisoned-replay".to_string(),
                    events: vec![event],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                RecorderStorageError::CorruptCachedReplayReceipt { ref batch_id }
                    if batch_id == "poisoned-replay"
            ));
            let inner = storage.inner.lock().await;
            let event_count: i64 = inner
                .conn
                .query_row("SELECT COUNT(*) FROM recorder_events", [], |row| row.get(0))
                .unwrap();
            assert_eq!(event_count, 0);
        });
    }

    #[test]
    fn rusqlite_reads_legacy_bare_receipt_and_verifies_committed_content() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage =
                RusqliteRecorderStorage::open(recorder_test_config(dir.path()).rusqlite).unwrap();
            let event = sample_event("legacy-receipt-event", 7, 0, "payload");
            let first = storage
                .append_batch(AppendRequest {
                    batch_id: "legacy-receipt".to_string(),
                    events: vec![event.clone()],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            {
                let inner = storage.inner.lock().await;
                let mut legacy = serde_json::to_value(&first).unwrap();
                legacy
                    .as_object_mut()
                    .unwrap()
                    .remove("was_idempotent_replay");
                inner
                    .conn
                    .execute(
                        "UPDATE recorder_batches SET response_json = ?2 WHERE batch_id = ?1",
                        params!["legacy-receipt", serde_json::to_string(&legacy).unwrap()],
                    )
                    .unwrap();
            }

            let replay = storage
                .append_batch(AppendRequest {
                    batch_id: "legacy-receipt".to_string(),
                    events: vec![event],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            assert!(replay.was_idempotent_replay);
            assert_eq!(replay.first_offset, first.first_offset);
            assert_eq!(replay.last_offset, first.last_offset);
            let mut cursor = storage.event_reader().open_cursor_from_start().unwrap();
            assert_eq!(cursor.next_batch(8).unwrap().len(), 1);
        });
    }

    #[test]
    fn rusqlite_classifies_malformed_persisted_receipt_as_corruption() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage =
                RusqliteRecorderStorage::open(recorder_test_config(dir.path()).rusqlite).unwrap();
            let event = sample_event("malformed-receipt-event", 7, 0, "payload");
            storage
                .append_batch(AppendRequest {
                    batch_id: "malformed-receipt".to_string(),
                    events: vec![event.clone()],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            {
                let inner = storage.inner.lock().await;
                inner
                    .conn
                    .execute(
                        "UPDATE recorder_batches SET response_json = '{' WHERE batch_id = ?1",
                        params!["malformed-receipt"],
                    )
                    .unwrap();
            }

            let error = storage
                .append_batch(AppendRequest {
                    batch_id: "malformed-receipt".to_string(),
                    events: vec![event],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                RecorderStorageError::CorruptCachedReceiptEncoding { ref batch_id, .. }
                    if batch_id == "malformed-receipt"
            ));
            assert_eq!(error.class(), RecorderStorageErrorClass::Corruption);
            assert!(storage.health().await.degraded);
            let mut cursor = storage.event_reader().open_cursor_from_start().unwrap();
            assert_eq!(cursor.next_batch(8).unwrap().len(), 1);
        });
    }

    #[test]
    fn rusqlite_receipt_eviction_uses_insertion_order_when_timestamps_tie() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_rusqlite_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO recorder_batches (batch_id, response_json, committed_at_ms)
             VALUES ('z-old', '{}', 7), ('a-new', '{}', 7)",
            [],
        )
        .unwrap();

        evict_rusqlite_receipts(&conn, 1).unwrap();

        let remaining = conn
            .query_row("SELECT batch_id FROM recorder_batches", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap();
        assert_eq!(remaining, "a-new");
    }

    #[test]
    fn rusqlite_evicted_batch_id_can_be_reused_and_replayed_without_old_rows_leaking() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut config = recorder_test_config(dir.path()).rusqlite;
            config.max_idempotency_entries = 1;
            let storage = RusqliteRecorderStorage::open(config).unwrap();

            let same = sample_event("same-old", 1, 0, "same-content");
            storage
                .append_batch(AppendRequest {
                    batch_id: "reuse-same".to_string(),
                    events: vec![same.clone()],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            storage
                .append_batch(AppendRequest {
                    batch_id: "evict-same".to_string(),
                    events: vec![sample_event("evict-same", 1, 1, "evict")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            let same_reused = storage
                .append_batch(AppendRequest {
                    batch_id: "reuse-same".to_string(),
                    events: vec![same.clone()],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 3,
                })
                .await
                .unwrap();
            assert!(!same_reused.was_idempotent_replay);
            let same_replay = storage
                .append_batch(AppendRequest {
                    batch_id: "reuse-same".to_string(),
                    events: vec![same],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 4,
                })
                .await
                .unwrap();
            assert!(same_replay.was_idempotent_replay);
            assert_eq!(same_replay.first_offset, same_reused.first_offset);

            storage
                .append_batch(AppendRequest {
                    batch_id: "reuse-changed".to_string(),
                    events: vec![sample_event("changed-old", 1, 3, "old-content")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 5,
                })
                .await
                .unwrap();
            storage
                .append_batch(AppendRequest {
                    batch_id: "evict-changed".to_string(),
                    events: vec![sample_event("evict-changed", 1, 4, "evict")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 6,
                })
                .await
                .unwrap();
            let changed = sample_event("changed-new", 1, 5, "new-content");
            let changed_reused = storage
                .append_batch(AppendRequest {
                    batch_id: "reuse-changed".to_string(),
                    events: vec![changed.clone()],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 7,
                })
                .await
                .unwrap();
            assert!(!changed_reused.was_idempotent_replay);
            let changed_replay = storage
                .append_batch(AppendRequest {
                    batch_id: "reuse-changed".to_string(),
                    events: vec![changed],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 8,
                })
                .await
                .unwrap();
            assert!(changed_replay.was_idempotent_replay);
            assert_eq!(changed_replay.first_offset, changed_reused.first_offset);

            let mut cursor = storage.event_reader().open_cursor_from_start().unwrap();
            assert_eq!(cursor.next_batch(16).unwrap().len(), 6);
        });
    }

    #[test]
    fn rusqlite_reader_missing_path_fails_without_creating_database() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("missing-recorder.sqlite3");
        assert!(!db_path.exists());

        let reader = RusqliteEventReader::new(db_path.clone());
        let error = reader
            .open_cursor_from_start()
            .err()
            .expect("missing source path must be rejected");

        assert!(matches!(error, EventCursorError::Unavailable(_)));
        assert!(
            !db_path.exists(),
            "read-only recorder source discovery must never create a missing database"
        );
    }

    #[test]
    fn rusqlite_reader_rejects_database_without_required_schema() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("invalid-recorder.sqlite3");
        Connection::open(&db_path).unwrap();

        let reader = RusqliteEventReader::new(db_path.clone());
        let error = reader.head_offset().unwrap_err();

        assert!(matches!(error, EventCursorError::Unavailable(_)));
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let table_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 0, "reader must not initialize missing schema");
    }

    #[test]
    fn rusqlite_reader_reports_corrupt_payload_row() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("recorder.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        initialize_rusqlite_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO recorder_events (
                 ordinal, segment_id, byte_offset, payload_json, payload_bytes,
                 event_id, pane_id, schema_version, recorded_at_ms, batch_id, inserted_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                0_i64,
                0_i64,
                0_i64,
                "{not-json",
                9_i64,
                "bad-event",
                1_i64,
                RECORDER_EVENT_SCHEMA_VERSION_V1,
                1_i64,
                "bad-batch",
                1_i64,
            ],
        )
        .unwrap();
        drop(conn);

        let reader = RusqliteEventReader::new(db_path);
        let mut cursor = reader.open_cursor_from_start().unwrap();
        let err = cursor.next_batch(1).unwrap_err();
        assert!(matches!(
            err,
            EventCursorError::Corrupt {
                offset: RecorderOffset { ordinal: 0, .. },
                ..
            }
        ));
    }

    fn insert_sqlite_snapshot_fixture(
        conn: &Connection,
        ordinal: i64,
        payload_json: &str,
        declared_bytes: i64,
    ) {
        conn.execute(
            "INSERT INTO recorder_events (
                 ordinal, segment_id, byte_offset, payload_json, payload_bytes,
                 event_id, pane_id, schema_version, recorded_at_ms, batch_id, inserted_at_ms
             ) VALUES (?1, 0, ?2, ?3, ?4, ?5, 1, ?6, 1, ?7, 1)",
            params![
                ordinal,
                ordinal * 4096,
                payload_json,
                declared_bytes,
                format!("snapshot-{ordinal}"),
                RECORDER_EVENT_SCHEMA_VERSION_V1,
                format!("batch-{ordinal}"),
            ],
        )
        .unwrap();
    }

    #[test]
    fn bounded_rusqlite_reader_pins_wal_snapshot_and_independent_cursors() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("recorder.sqlite3");
        let writer = Connection::open(&db_path).unwrap();
        writer.execute_batch("PRAGMA journal_mode = WAL").unwrap();
        initialize_rusqlite_schema(&writer).unwrap();
        for ordinal in 0..2 {
            let payload = serde_json::to_string(&sample_event(
                &format!("event-{ordinal}"),
                1,
                ordinal as u64,
                "unicode café output",
            ))
            .unwrap();
            insert_sqlite_snapshot_fixture(&writer, ordinal, &payload, payload.len() as i64);
        }
        let cx = crate::cx::Cx::for_testing();
        let source = RusqliteEventReader::open_bounded_with_cx(&cx, db_path.clone(), 4096).unwrap();
        assert_eq!(source.head_offset().unwrap().ordinal, 2);
        let later = serde_json::to_string(&sample_event("later", 1, 2, "after capture")).unwrap();
        insert_sqlite_snapshot_fixture(&writer, 2, &later, later.len() as i64);
        let mut left = source.open_cursor_from_start().unwrap();
        let mut right = source.open_cursor_at_ordinal(1).unwrap();
        assert_eq!(left.next_batch(1).unwrap()[0].event.event_id, "event-0");
        assert_eq!(right.next_batch(20).unwrap()[0].event.event_id, "event-1");
        assert_eq!(left.next_batch(20).unwrap()[0].event.event_id, "event-1");
        assert!(left.next_batch(20).unwrap().is_empty());
        assert!(right.next_batch(20).unwrap().is_empty());
        assert_eq!(source.head_offset().unwrap().ordinal, 2);
        assert_eq!(
            RusqliteEventReader::new(db_path)
                .head_offset()
                .unwrap()
                .ordinal,
            3
        );
    }

    #[test]
    fn bounded_rusqlite_reader_checks_actual_bytes_before_decoding() {
        for (payload, declared, limit, expected) in [
            (
                "not-json".repeat(32),
                1,
                64,
                "rusqlite_record_payload_limit",
            ),
            (
                serde_json::to_string(&sample_event("valid", 1, 0, "café")).unwrap(),
                1,
                4096,
                "rusqlite_payload_length_mismatch",
            ),
            ("{broken".to_string(), 7, 4096, "rusqlite_invalid_event"),
        ] {
            let dir = tempdir().unwrap();
            let db_path = dir.path().join("recorder.sqlite3");
            let conn = Connection::open(&db_path).unwrap();
            initialize_rusqlite_schema(&conn).unwrap();
            insert_sqlite_snapshot_fixture(&conn, 0, &payload, declared);
            drop(conn);
            let cx = crate::cx::Cx::for_testing();
            let source = RusqliteEventReader::open_bounded_with_cx(&cx, db_path, limit).unwrap();
            let error = source
                .open_cursor_from_start()
                .unwrap()
                .next_batch(1)
                .err()
                .unwrap();
            assert!(error.to_string().contains(expected), "{error}");
        }
        // A forged row larger than SQLite's own value cap must fail without
        // constructing a Rust String or attempting event deserialization.
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("large.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        initialize_rusqlite_schema(&conn).unwrap();
        insert_sqlite_snapshot_fixture(&conn, 0, &"x".repeat(128 * 1024), 1);
        drop(conn);
        let cx = crate::cx::Cx::for_testing();
        let source = RusqliteEventReader::open_bounded_with_cx(&cx, db_path, 64).unwrap();
        assert!(
            source
                .open_cursor_from_start()
                .unwrap()
                .next_batch(1)
                .is_err()
        );
    }

    #[test]
    fn bounded_rusqlite_reader_rejects_unindexed_sources_and_cancellation() {
        let dir = tempdir().unwrap();
        let cx = crate::cx::Cx::for_testing();
        for (name, ordinal_schema, extra_constraint) in [
            ("unindexed", "INTEGER", ""),
            (
                "composite",
                "INTEGER",
                ", PRIMARY KEY (ordinal, segment_id)",
            ),
            ("nullable_pk", "INTEGER PRIMARY KEY DESC", ""),
        ] {
            let db_path = dir.path().join(format!("{name}.sqlite3"));
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "CREATE TABLE recorder_events (
                     ordinal {ordinal_schema}, segment_id INTEGER, byte_offset INTEGER,
                     payload_json TEXT, payload_bytes INTEGER {extra_constraint}
                 )"
            ))
            .unwrap();
            drop(conn);
            let error = RusqliteEventReader::open_bounded_with_cx(&cx, db_path, 4096).unwrap_err();
            assert!(error.to_string().contains("rusqlite_invalid_schema"));
        }
        let db_path = dir.path().join("valid.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        initialize_rusqlite_schema(&conn).unwrap();
        let payload = serde_json::to_string(&sample_event("valid", 1, 0, "first")).unwrap();
        insert_sqlite_snapshot_fixture(&conn, 0, &payload, payload.len() as i64);
        drop(conn);
        let source = RusqliteEventReader::open_bounded_with_cx(&cx, db_path.clone(), 4096).unwrap();
        assert!(
            RusqliteEventReader::open_bounded_with_cx(&cx, dir.path().to_path_buf(), 4096)
                .unwrap_err()
                .to_string()
                .contains("rusqlite_nonregular_source")
        );
        #[cfg(unix)]
        {
            let alias = dir.path().join("aliased.sqlite3");
            std::os::unix::fs::symlink(&db_path, &alias).unwrap();
            assert!(
                RusqliteEventReader::open_bounded_with_cx(&cx, alias, 4096)
                    .unwrap_err()
                    .to_string()
                    .contains("rusqlite_nonregular_source")
            );
            // An alias in the parent path (macOS's /tmp and /var, a symlinked
            // home) still names a regular leaf, so it is accepted.
            let parent_alias = dir.path().join("aliased-parent");
            std::os::unix::fs::symlink(dir.path(), &parent_alias).unwrap();
            let through_alias = RusqliteEventReader::open_bounded_with_cx(
                &cx,
                parent_alias.join("valid.sqlite3"),
                4096,
            )
            .unwrap();
            assert_eq!(through_alias.head_offset().unwrap().ordinal, 1);
        }
        let mut cursor = source.open_cursor_from_start().unwrap();
        cx.cancel_with(crate::outcome::CancelKind::User, Some("read cancelled"));
        assert!(
            cursor
                .next_batch(1)
                .unwrap_err()
                .to_string()
                .contains("rusqlite_read_cancelled")
        );
        assert!(
            RusqliteEventReader::open_bounded_with_cx(&cx, db_path, 4096)
                .unwrap_err()
                .to_string()
                .contains("rusqlite_read_cancelled")
        );
    }

    #[test]
    fn backend_kind_display_is_snake_case() {
        assert_eq!(
            RecorderBackendKind::AppendLog.to_string(),
            "append_log".to_string()
        );
        assert_eq!(
            RecorderBackendKind::Rusqlite.to_string(),
            "rusqlite".to_string()
        );
        assert_eq!(
            RecorderBackendKind::FrankenSqlite.to_string(),
            "frankensqlite".to_string()
        );
    }

    #[cfg(unix)]
    #[test]
    fn append_assigns_monotonic_offsets() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let r1 = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![
                        sample_event("e1", 1, 0, "first"),
                        sample_event("e2", 1, 1, "second"),
                    ],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let r2 = storage
                .append_batch(AppendRequest {
                    batch_id: "b2".to_string(),
                    events: vec![sample_event("e3", 2, 2, "third")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();

            assert_eq!(r1.first_offset.ordinal, 0);
            assert_eq!(r1.last_offset.ordinal, 1);
            assert_eq!(r2.first_offset.ordinal, 2);
            assert!(r2.first_offset.byte_offset > r1.first_offset.byte_offset);
            assert_eq!(r2.last_offset.ordinal, 2);
        });
    }

    /// The concrete Cx-first append path and legacy append path share the same
    /// owned blocking mutation body. For a live Cx they must retain one ordered
    /// offset stream and otherwise remain observationally equivalent.
    #[cfg(unix)]
    #[test]
    fn trait_append_batch_with_cx_matches_legacy() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let cx = crate::cx::for_request();

            let cx_response = storage
                .append_batch_with_cx(
                    &cx,
                    AppendRequest {
                        batch_id: "cx-b1".to_string(),
                        events: vec![sample_event("cx-e1", 1, 0, "first")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: 1,
                    },
                )
                .await
                .unwrap();

            let legacy_response = storage
                .append_batch(AppendRequest {
                    batch_id: "legacy-b1".to_string(),
                    events: vec![sample_event("legacy-e1", 1, 1, "second")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();

            assert_eq!(cx_response.first_offset.ordinal, 0);
            assert_eq!(cx_response.last_offset.ordinal, 0);
            assert_eq!(legacy_response.first_offset.ordinal, 1);
            assert_eq!(legacy_response.last_offset.ordinal, 1);
            // Byte offsets are monotonically increasing across
            // both cx and legacy append paths — proves the
            // Cx-first owned dispatch didn't accidentally re-order or skip the
            // write.
            assert!(
                legacy_response.first_offset.byte_offset > cx_response.first_offset.byte_offset,
                "legacy byte_offset must follow cx byte_offset in the same storage"
            );
        });
    }

    /// The concrete Cx-first checkpoint commit must round-trip through the
    /// existing Cx-first read boundary for a live caller context.
    #[cfg(unix)]
    #[test]
    fn trait_checkpoint_cx_variants_round_trip() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let cx = crate::cx::for_request();

            let append = storage
                .append_batch(AppendRequest {
                    batch_id: "cx-checkpoint-source".to_string(),
                    events: vec![sample_event("cx-checkpoint-event", 1, 0, "source")],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let consumer = CheckpointConsumerId("cx-test".to_string());
            let checkpoint = RecorderCheckpoint {
                consumer: consumer.clone(),
                upto_offset: append.last_offset,
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: 1_700_000_000,
            };

            let commit_outcome = storage
                .commit_checkpoint_with_cx(&cx, checkpoint.clone())
                .await
                .unwrap();
            assert_eq!(commit_outcome, CheckpointCommitOutcome::Advanced);

            let read_back = storage
                .read_checkpoint_with_cx(&cx, &consumer)
                .await
                .unwrap()
                .expect("read_checkpoint_with_cx must return the just-written checkpoint");

            assert_eq!(read_back, checkpoint);
        });
    }

    #[test]
    fn trait_health_with_cx_cancelled_preserves_backend_kind() {
        run_async_test(async {
            let storage = StubRecorderStorage {
                backend: RecorderBackendKind::Rusqlite,
            };
            let cx = crate::cx::Cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("pre-cancelled recorder health probe"),
            );

            let health = storage.health_with_cx(&cx).await;
            assert!(health.degraded);
            assert_eq!(health.backend, RecorderBackendKind::Rusqlite);
            assert_eq!(
                health.last_error.as_deref(),
                Some("health cancelled pre-start via Cx")
            );

            let health_json = serde_json::to_value(&health).expect("serialize recorder health");
            assert_eq!(
                health_json["backend"],
                serde_json::Value::String("rusqlite".to_string())
            );
            assert_eq!(health_json["degraded"], serde_json::Value::Bool(true));
            assert_eq!(
                health_json["last_error"],
                serde_json::Value::String("health cancelled pre-start via Cx".to_string())
            );
        });
    }

    #[test]
    fn trait_default_cx_cancellation_is_typed_and_content_free() {
        fn assert_cancelled(error: RecorderStorageError, expected_operation: &'static str) {
            let display = error.to_string();
            assert!(
                matches!(
                    error,
                    RecorderStorageError::BlockingOperation {
                        operation,
                        failure: RecorderBlockingFailure::CancelledBeforeStart {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    } if operation == expected_operation
                ),
                "unexpected default Cx cancellation for {expected_operation}: {display}"
            );
            assert!(
                !display.contains("secret cancellation reason"),
                "default Cx cancellation leaked its caller-provided reason"
            );
        }

        run_async_test(async {
            let storage = StubRecorderStorage {
                backend: RecorderBackendKind::AppendLog,
            };
            let cx = crate::cx::for_testing();
            cx.cancel_with(
                crate::outcome::CancelKind::User,
                Some("secret cancellation reason"),
            );

            assert_cancelled(
                storage
                    .append_batch_with_cx(
                        &cx,
                        AppendRequest {
                            batch_id: "unused".to_string(),
                            events: vec![sample_event("unused", 1, 0, "unused")],
                            required_durability: DurabilityLevel::Enqueued,
                            producer_ts_ms: 1,
                        },
                    )
                    .await
                    .unwrap_err(),
                "append_batch",
            );
            assert_cancelled(
                storage
                    .flush_with_cx(&cx, FlushMode::Buffered)
                    .await
                    .unwrap_err(),
                "flush",
            );
            assert_cancelled(
                storage
                    .read_checkpoint_with_cx(&cx, &CheckpointConsumerId("unused".to_string()))
                    .await
                    .unwrap_err(),
                "read_checkpoint",
            );
            assert_cancelled(
                storage
                    .commit_checkpoint_with_cx(
                        &cx,
                        RecorderCheckpoint {
                            consumer: CheckpointConsumerId("unused".to_string()),
                            upto_offset: RecorderOffset {
                                segment_id: 0,
                                byte_offset: 0,
                                ordinal: 0,
                            },
                            schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                            committed_at_ms: 1,
                        },
                    )
                    .await
                    .unwrap_err(),
                "commit_checkpoint",
            );
            assert_cancelled(
                storage.lag_metrics_with_cx(&cx).await.unwrap_err(),
                "lag_metrics",
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_batch_id_is_idempotent() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());
            let data_path = cfg.data_path.clone();
            let storage = AppendLogRecorderStorage::open(cfg).unwrap();
            let event = sample_event("e1", 1, 0, "one");

            let first = storage
                .append_batch(AppendRequest {
                    batch_id: "same-batch".to_string(),
                    events: vec![event.clone()],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let before_len = std::fs::metadata(&data_path).unwrap().len();
            let second = storage
                .append_batch(AppendRequest {
                    batch_id: "same-batch".to_string(),
                    events: vec![event],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            let after_len = std::fs::metadata(&data_path).unwrap().len();

            assert_eq!(first.first_offset, second.first_offset);
            assert_eq!(first.last_offset, second.last_offset);
            assert_eq!(first.accepted_count, second.accepted_count);
            assert!(!first.was_idempotent_replay);
            assert!(second.was_idempotent_replay);
            assert_eq!(before_len, after_len);
        });
    }

    #[test]
    fn conflicting_batch_id_content_is_rejected_without_mutation_by_both_backends() {
        run_async_test(async {
            #[cfg(unix)]
            {
                let append_dir = tempdir().unwrap();
                let append_config = test_config(append_dir.path());
                let append_path = append_config.data_path.clone();
                let append = AppendLogRecorderStorage::open(append_config).unwrap();
                append
                    .append_batch(AppendRequest {
                        batch_id: "content-bound".to_string(),
                        events: vec![sample_event("first", 1, 0, "one")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();
                let append_len = std::fs::metadata(&append_path).unwrap().len();
                let append_error = append
                    .append_batch(AppendRequest {
                        batch_id: "content-bound".to_string(),
                        events: vec![sample_event("second", 1, 1, "different")],
                        required_durability: DurabilityLevel::Fsync,
                        producer_ts_ms: 2,
                    })
                    .await
                    .unwrap_err();
                assert!(matches!(
                    append_error,
                    RecorderStorageError::IdempotencyConflict { ref batch_id }
                        if batch_id == "content-bound"
                ));
                assert_eq!(std::fs::metadata(&append_path).unwrap().len(), append_len);
                assert_eq!(
                    append
                        .health()
                        .await
                        .latest_offset
                        .map(|offset| offset.ordinal),
                    Some(0)
                );
                assert!(!append.health().await.degraded);
            }

            let sqlite_dir = tempdir().unwrap();
            let sqlite =
                RusqliteRecorderStorage::open(recorder_test_config(sqlite_dir.path()).rusqlite)
                    .unwrap();
            sqlite
                .append_batch(AppendRequest {
                    batch_id: "content-bound".to_string(),
                    events: vec![sample_event("first", 1, 0, "one")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            let sqlite_error = sqlite
                .append_batch(AppendRequest {
                    batch_id: "content-bound".to_string(),
                    events: vec![sample_event("second", 1, 1, "different")],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                sqlite_error,
                RecorderStorageError::IdempotencyConflict { ref batch_id }
                    if batch_id == "content-bound"
            ));
            assert_eq!(
                sqlite
                    .health()
                    .await
                    .latest_offset
                    .map(|offset| offset.ordinal),
                Some(0)
            );
            let mut cursor = sqlite.event_reader().open_cursor_from_start().unwrap();
            let records = cursor.next_batch(8).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].event.event_id, "first");
            assert!(!sqlite.health().await.degraded);
        });
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_batch_id_upgrades_requested_durability_without_duplication() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());
            let data_path = cfg.data_path.clone();
            let state_path = cfg.state_path.clone();
            let storage = AppendLogRecorderStorage::open(cfg).unwrap();
            let event = sample_event("e1", 1, 0, "one");

            let first = storage
                .append_batch(AppendRequest {
                    batch_id: "same-batch".to_string(),
                    events: vec![event.clone()],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            assert_eq!(first.committed_durability, DurabilityLevel::Enqueued);
            assert!(
                !state_path.exists(),
                "enqueued append should not persist state before a durability upgrade"
            );

            let upgraded = storage
                .append_batch(AppendRequest {
                    batch_id: "same-batch".to_string(),
                    events: vec![event.clone()],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();

            assert_eq!(upgraded.first_offset, first.first_offset);
            assert_eq!(upgraded.last_offset, first.last_offset);
            assert_eq!(upgraded.accepted_count, first.accepted_count);
            assert_eq!(upgraded.committed_durability, DurabilityLevel::Fsync);
            assert!(upgraded.was_idempotent_replay);
            assert!(
                state_path.exists(),
                "durability upgrade should persist recorder state"
            );
            let upgraded_len = std::fs::metadata(&data_path).unwrap().len();

            let cached = storage
                .append_batch(AppendRequest {
                    batch_id: "same-batch".to_string(),
                    events: vec![event],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 3,
                })
                .await
                .unwrap();
            let cached_len = std::fs::metadata(&data_path).unwrap().len();

            assert_eq!(cached.first_offset, first.first_offset);
            assert_eq!(cached.last_offset, first.last_offset);
            assert_eq!(cached.committed_durability, DurabilityLevel::Fsync);
            assert!(cached.was_idempotent_replay);
            assert_eq!(
                upgraded_len, cached_len,
                "cached duplicate must not append another copy of the batch"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_commit_is_monotonic_and_persisted() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());
            let state_path = cfg.state_path.clone();
            let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();

            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "one")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let cp = RecorderCheckpoint {
                consumer: CheckpointConsumerId("lexical".to_string()),
                upto_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                schema_version: "ft.recorder.event.v1".to_string(),
                committed_at_ms: 123,
            };

            let outcome = storage.commit_checkpoint(cp.clone()).await.unwrap();
            assert_eq!(outcome, CheckpointCommitOutcome::Advanced);

            let read_back = storage
                .read_checkpoint(&CheckpointConsumerId("lexical".to_string()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(read_back.upto_offset.ordinal, 0);

            let regression = RecorderCheckpoint {
                consumer: CheckpointConsumerId("lexical".to_string()),
                upto_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                schema_version: "ft.recorder.event.v1".to_string(),
                committed_at_ms: 124,
            };
            let no_op = storage.commit_checkpoint(regression).await.unwrap();
            assert_eq!(no_op, CheckpointCommitOutcome::NoopAlreadyAdvanced);

            drop(storage);

            let reopened = AppendLogRecorderStorage::open(cfg).unwrap();
            let persisted = reopened
                .read_checkpoint(&CheckpointConsumerId("lexical".to_string()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(persisted.upto_offset.ordinal, 0);
            assert!(state_path.exists());
        });
    }

    #[cfg(unix)]
    #[test]
    fn startup_truncates_torn_tail_and_recovers_ordinal() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            let event = sample_event("e1", 1, 0, "hello");
            let payload = serde_json::to_vec(&event).unwrap();
            let valid_len = 4 + payload.len() as u64;

            {
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&cfg.data_path)
                    .unwrap();
                file.write_all(&(payload.len() as u32).to_le_bytes())
                    .unwrap();
                file.write_all(&payload).unwrap();
                file.write_all(&(100u32).to_le_bytes()).unwrap();
                file.write_all(b"abc").unwrap();
                file.flush().unwrap();
            }

            let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
            let recovered_len = std::fs::metadata(&cfg.data_path).unwrap().len();
            assert_eq!(recovered_len, valid_len);

            let response = storage
                .append_batch(AppendRequest {
                    batch_id: "b2".to_string(),
                    events: vec![sample_event("e2", 1, 1, "world")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();

            assert_eq!(response.first_offset.ordinal, 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn rejects_batch_larger_than_configured_byte_limit() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut cfg = test_config(dir.path());
            cfg.max_batch_bytes = 32;
            let storage = AppendLogRecorderStorage::open(cfg).unwrap();

            let err = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event(
                        "e1",
                        1,
                        0,
                        "this event payload is intentionally too long",
                    )],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap_err();

            assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);
        });
    }

    // ── Config validation ────────────────────────────────────────────

    #[test]
    fn config_validate_rejects_zero_queue_capacity() {
        let cfg = AppendLogStorageConfig {
            queue_capacity: 0,
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
    }

    #[test]
    fn config_validate_rejects_zero_max_batch_events() {
        let cfg = AppendLogStorageConfig {
            max_batch_events: 0,
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
    }

    #[test]
    fn config_validate_rejects_zero_max_batch_bytes() {
        let cfg = AppendLogStorageConfig {
            max_batch_bytes: 0,
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
    }

    #[test]
    fn config_validate_rejects_zero_idempotency_entries() {
        let cfg = AppendLogStorageConfig {
            max_idempotency_entries: 0,
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
    }

    #[test]
    fn config_validate_accepts_valid_config() {
        let cfg = AppendLogStorageConfig::default();
        assert!(cfg.validate().is_ok());
    }

    // ── Request validation ───────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn rejects_empty_batch_id() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let err = storage
                .append_batch(AppendRequest {
                    batch_id: "  ".to_string(),
                    events: vec![sample_event("e1", 1, 0, "hello")],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap_err();

            assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
        });
    }

    #[cfg(unix)]
    #[test]
    fn rejects_empty_events_list() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let err = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap_err();

            assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
        });
    }

    #[cfg(unix)]
    #[test]
    fn rejects_batch_exceeding_event_count_limit() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut cfg = test_config(dir.path());
            cfg.max_batch_events = 2;
            let storage = AppendLogRecorderStorage::open(cfg).unwrap();

            let err = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![
                        sample_event("e1", 1, 0, "a"),
                        sample_event("e2", 1, 1, "b"),
                        sample_event("e3", 1, 2, "c"),
                    ],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap_err();

            assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));
        });
    }

    // ── Idempotency cache eviction ───────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn idempotency_cache_evicts_oldest_when_full() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut cfg = test_config(dir.path());
            cfg.max_idempotency_entries = 3;
            let storage = AppendLogRecorderStorage::open(cfg).unwrap();

            // Insert 4 batches (cache holds 3)
            for i in 0..4u64 {
                let _ = storage
                    .append_batch(AppendRequest {
                        batch_id: format!("b{i}"),
                        events: vec![sample_event(&format!("e{i}"), 1, i, "x")],
                        required_durability: DurabilityLevel::Enqueued,
                        producer_ts_ms: i,
                    })
                    .await
                    .unwrap();
            }

            // b0 should have been evicted — replaying it should write new data
            let data_len_before = std::fs::metadata(dir.path().join("events.log"))
                .unwrap()
                .len();

            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b0".to_string(),
                    events: vec![sample_event("e0-replay", 1, 100, "replay")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 100,
                })
                .await
                .unwrap();

            let data_len_after = std::fs::metadata(dir.path().join("events.log"))
                .unwrap()
                .len();

            // b0 was evicted from cache, so replay should write new data
            assert!(data_len_after > data_len_before);
            assert_eq!(resp.first_offset.ordinal, 4); // ordinal 4 (after 0,1,2,3)

            // b3 should still be cached — replay should be idempotent
            let data_len_before2 = std::fs::metadata(dir.path().join("events.log"))
                .unwrap()
                .len();

            let cached = storage
                .append_batch(AppendRequest {
                    batch_id: "b3".to_string(),
                    events: vec![sample_event("e3", 1, 3, "x")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 200,
                })
                .await
                .unwrap();

            let data_len_after2 = std::fs::metadata(dir.path().join("events.log"))
                .unwrap()
                .len();

            assert_eq!(data_len_before2, data_len_after2, "b3 should be cached");
            assert!(cached.was_idempotent_replay);
        });
    }

    // ── Health and lag metrics ────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn health_reports_correct_state() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            // Initial health: no data
            let h = storage.health().await;
            assert_eq!(h.backend, RecorderBackendKind::AppendLog);
            assert!(!h.degraded);
            assert_eq!(h.queue_depth, 0);
            assert_eq!(h.queue_capacity, 4);
            assert!(h.latest_offset.is_none());
            assert!(h.last_error.is_none());

            // After append: has data
            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "hi")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let h2 = storage.health().await;
            assert!(h2.latest_offset.is_some());
            assert_eq!(h2.latest_offset.unwrap().ordinal, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn lag_metrics_track_consumer_offsets() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            // Append 5 events
            for i in 0..5u64 {
                let _ = storage
                    .append_batch(AppendRequest {
                        batch_id: format!("b{i}"),
                        events: vec![sample_event(&format!("e{i}"), 1, i, "data")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: i,
                    })
                    .await
                    .unwrap();
            }

            // Register two consumers at different positions
            let _ = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("indexer".to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 2,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 100,
                })
                .await
                .unwrap();

            let _ = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("search".to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 4,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 100,
                })
                .await
                .unwrap();

            let lag = storage.lag_metrics().await.unwrap();
            assert!(lag.latest_offset.is_some());
            assert_eq!(lag.latest_offset.unwrap().ordinal, 4);
            assert_eq!(lag.consumers.len(), 2);

            // Consumers sorted by name
            assert_eq!(lag.consumers[0].consumer.0, "indexer");
            assert_eq!(lag.consumers[0].offsets_behind, 2); // 4 - 2
            assert_eq!(lag.consumers[1].consumer.0, "search");
            assert_eq!(lag.consumers[1].offsets_behind, 0); // 4 - 4
        });
    }

    // ── Checkpoint regression ────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn checkpoint_regression_returns_error() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            // Advance checkpoint to ordinal 5
            let _ = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("cons".to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 5,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 100,
                })
                .await
                .unwrap();

            // Try to regress to ordinal 3
            let err = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("cons".to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 3,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 200,
                })
                .await
                .unwrap_err();

            assert!(matches!(
                err,
                RecorderStorageError::CheckpointRegression { .. }
            ));
            assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);
        });
    }

    #[cfg(unix)]
    #[test]
    fn health_ignores_checkpoint_regression_from_caller_data() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let consumer = CheckpointConsumerId("diag-consumer".to_string());

            let _ = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: consumer.clone(),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 5,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 100,
                })
                .await
                .unwrap();

            let err = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: consumer.clone(),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 3,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 101,
                })
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                RecorderStorageError::CheckpointRegression { .. }
            ));

            let after_rejection = storage.health().await;
            assert!(
                !after_rejection.degraded,
                "a rejected caller checkpoint must not claim the storage backend is degraded"
            );
            assert!(after_rejection.last_error.is_none());

            let _ = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer,
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 8,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 102,
                })
                .await
                .unwrap();

            let healthy = storage.health().await;
            assert!(!healthy.degraded);
            assert!(healthy.last_error.is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn health_ignores_invalid_append_request_from_caller_data() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let mut cfg = test_config(dir.path());
            cfg.max_batch_bytes = 1200;
            let storage = AppendLogRecorderStorage::open(cfg).unwrap();

            let err = storage
                .append_batch(AppendRequest {
                    batch_id: "oversized".to_string(),
                    events: vec![sample_event("e-big", 1, 0, &"x".repeat(5000))],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 10,
                })
                .await
                .unwrap_err();
            assert!(matches!(err, RecorderStorageError::InvalidRequest { .. }));

            let after_rejection = storage.health().await;
            assert!(
                !after_rejection.degraded,
                "a rejected caller batch must not claim the storage backend is degraded"
            );
            assert!(after_rejection.last_error.is_none());

            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "small".to_string(),
                    events: vec![sample_event("e-small", 1, 1, "ok")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 11,
                })
                .await
                .unwrap();

            let healthy = storage.health().await;
            assert!(!healthy.degraded);
            assert!(healthy.last_error.is_none());
        });
    }

    // ── Read checkpoint for unknown consumer ─────────────────────────

    #[cfg(unix)]
    #[test]
    fn read_checkpoint_unknown_consumer_returns_none() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let result = storage
                .read_checkpoint(&CheckpointConsumerId("nonexistent".to_string()))
                .await
                .unwrap();

            assert!(result.is_none());
        });
    }

    // ── Flush modes ──────────────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn flush_buffered_and_durable() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Enqueued, // not flushed yet
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            // Flush buffered
            let stats_buf = storage.flush(FlushMode::Buffered).await.unwrap();
            assert_eq!(stats_buf.backend, RecorderBackendKind::AppendLog);
            assert!(stats_buf.latest_offset.is_some());

            // Flush durable
            let stats_dur = storage.flush(FlushMode::Durable).await.unwrap();
            assert_eq!(stats_dur.backend, RecorderBackendKind::AppendLog);
        });
    }

    // ── Durability levels ────────────────────────────────────────────

    #[test]
    fn checkpoint_busy_handler_does_not_pin_the_async_executor() {
        struct BusyGate {
            entered: AtomicBool,
            released: StdMutex<bool>,
            release: Condvar,
        }

        static ACTIVE_BUSY_GATE: StdMutex<Option<Arc<BusyGate>>> = StdMutex::new(None);
        static TEST_SERIALIZATION: StdMutex<()> = StdMutex::new(());

        fn wait_for_writer_release(_: i32) -> bool {
            let gate = ACTIVE_BUSY_GATE
                .lock()
                .unwrap()
                .as_ref()
                .cloned()
                .expect("checkpoint busy handler gate must be installed");
            gate.entered.store(true, Ordering::Release);
            let released = gate.released.lock().unwrap();
            let (released, _) = gate
                .release
                .wait_timeout_while(released, std::time::Duration::from_secs(10), |released| {
                    !*released
                })
                .unwrap();
            *released
        }

        let _serial = TEST_SERIALIZATION.lock().unwrap();
        let dir = tempdir().unwrap();
        let config = recorder_test_config(dir.path()).rusqlite;
        let storage = RusqliteRecorderStorage::open(config.clone()).unwrap();
        let gate = Arc::new(BusyGate {
            entered: AtomicBool::new(false),
            released: StdMutex::new(false),
            release: Condvar::new(),
        });
        *ACTIVE_BUSY_GATE.lock().unwrap() = Some(Arc::clone(&gate));
        run_async_test(async {
            storage
                .inner
                .lock()
                .await
                .conn
                .busy_handler(Some(wait_for_writer_release))
                .unwrap();
        });

        let (writer_locked_tx, writer_locked_rx) = std::sync::mpsc::channel();
        let (writer_release_tx, writer_release_rx) = std::sync::mpsc::channel();
        let writer_released = Arc::new(AtomicBool::new(false));
        let writer_released_by_thread = Arc::clone(&writer_released);
        let writer = std::thread::spawn(move || {
            let mut connection = Connection::open(config.db_path).unwrap();
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .unwrap();
            writer_locked_tx.send(()).unwrap();
            writer_release_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("executor sibling must release the SQLite writer");
            transaction.commit().unwrap();
            writer_released_by_thread.store(true, Ordering::Release);
        });
        writer_locked_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("external SQLite writer must acquire its transaction");

        run_async_test(async {
            let checkpoint = RecorderCheckpoint {
                consumer: CheckpointConsumerId("blocking-executor-proof".to_string()),
                upto_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: 1,
            };
            let cx = crate::cx::for_request();
            let sibling = async {
                wait_for_test_flag(&gate.entered, "real SQLite busy-handler entry").await;
                writer_release_tx.send(()).unwrap();
                wait_for_test_flag(&writer_released, "external SQLite writer release").await;
                let mut released = gate.released.lock().unwrap();
                *released = true;
                drop(released);
                gate.release.notify_all();
            };
            let (outcome, ()) =
                futures::join!(storage.commit_checkpoint_with_cx(&cx, checkpoint), sibling);
            assert_eq!(outcome.unwrap(), CheckpointCommitOutcome::Advanced);
        });

        writer.join().unwrap();
        *ACTIVE_BUSY_GATE.lock().unwrap() = None;
    }

    #[test]
    fn mutation_with_cx_pre_cancel_is_typed_and_never_enters_blocking_body() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                config.append_log.queue_capacity = 1;
                config.rusqlite.queue_capacity = 1;
                let storage = bootstrap_recorder_storage(config.clone()).unwrap();

                let append_entered = Arc::new(AtomicBool::new(false));
                install_blocking_test_hook(
                    &storage,
                    RecorderBlockingTestOperation::Append,
                    RecorderBlockingTestHook {
                        before: {
                            let append_entered = Arc::clone(&append_entered);
                            Arc::new(move || append_entered.store(true, Ordering::Release))
                        },
                        after: Arc::new(|| {}),
                    },
                )
                .await;
                let append_cx = crate::cx::for_testing();
                append_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("recorder append pre-cancel test"),
                );
                let append_error = storage
                    .append_batch_with_cx(
                        &append_cx,
                        AppendRequest {
                            batch_id: format!("pre-cancel-append-{backend}"),
                            events: vec![sample_event("pre-cancel-event", 1, 0, "unchanged")],
                            required_durability: DurabilityLevel::Fsync,
                            producer_ts_ms: 1,
                        },
                    )
                    .await
                    .expect_err("pre-cancelled append must not report success");
                assert!(matches!(
                    append_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "append_batch",
                        failure: RecorderBlockingFailure::CancelledBeforeStart {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                assert!(
                    !append_entered.load(Ordering::Acquire),
                    "{backend} pre-cancelled append entered its blocking body"
                );
                assert_eq!(persisted_event_count(&config), 0);
                clear_blocking_test_hook(&storage, RecorderBlockingTestOperation::Append).await;

                let checkpoint_entered = Arc::new(AtomicBool::new(false));
                install_blocking_test_hook(
                    &storage,
                    RecorderBlockingTestOperation::Checkpoint,
                    RecorderBlockingTestHook {
                        before: {
                            let checkpoint_entered = Arc::clone(&checkpoint_entered);
                            Arc::new(move || checkpoint_entered.store(true, Ordering::Release))
                        },
                        after: Arc::new(|| {}),
                    },
                )
                .await;
                let checkpoint = RecorderCheckpoint {
                    consumer: CheckpointConsumerId(format!("pre-cancel-checkpoint-{backend}")),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    },
                    schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                    committed_at_ms: 1,
                };
                let checkpoint_cx = crate::cx::for_testing();
                checkpoint_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("recorder checkpoint pre-cancel test"),
                );
                let checkpoint_error = storage
                    .commit_checkpoint_with_cx(&checkpoint_cx, checkpoint.clone())
                    .await
                    .expect_err("pre-cancelled checkpoint must not report success");
                assert!(matches!(
                    checkpoint_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "commit_checkpoint",
                        failure: RecorderBlockingFailure::CancelledBeforeStart {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                assert!(
                    !checkpoint_entered.load(Ordering::Acquire),
                    "{backend} pre-cancelled checkpoint entered its blocking body"
                );
                assert_eq!(
                    storage.read_checkpoint(&checkpoint.consumer).await.unwrap(),
                    None
                );
                clear_blocking_test_hook(&storage, RecorderBlockingTestOperation::Checkpoint).await;

                // Both pre-cancelled calls must release admission immediately.
                let appended = storage
                    .append_batch(AppendRequest {
                        batch_id: format!("post-pre-cancel-append-{backend}"),
                        events: vec![sample_event("post-pre-cancel-event", 1, 0, "written")],
                        required_durability: DurabilityLevel::Fsync,
                        producer_ts_ms: 2,
                    })
                    .await
                    .unwrap();
                assert_eq!(appended.backend, backend);
                let checkpoint = blocking_test_checkpoint(&appended);
                assert_eq!(
                    storage.commit_checkpoint(checkpoint).await.unwrap(),
                    CheckpointCommitOutcome::Advanced
                );
            }
        });
    }

    #[test]
    fn mutation_with_cx_cancelled_at_completion_never_delivers_success() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                config.append_log.queue_capacity = 1;
                config.rusqlite.queue_capacity = 1;
                let storage = bootstrap_recorder_storage(config.clone()).unwrap();

                let append_cx = crate::cx::for_testing();
                install_blocking_test_hook(
                    &storage,
                    RecorderBlockingTestOperation::Append,
                    RecorderBlockingTestHook {
                        before: Arc::new(|| {}),
                        after: {
                            let append_cx = append_cx.clone();
                            Arc::new(move || {
                                append_cx.cancel_with(
                                    crate::outcome::CancelKind::User,
                                    Some("recorder append completion delivery gate test"),
                                );
                            })
                        },
                    },
                )
                .await;
                let append_request = AppendRequest {
                    batch_id: format!("completion-gate-append-{backend}"),
                    events: vec![sample_event("completion-gate-event", 11, 0, "settled")],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 1,
                };
                let append_error = storage
                    .append_batch_with_cx(&append_cx, append_request.clone())
                    .await
                    .expect_err("an append cancelled before result delivery must not succeed");
                assert!(matches!(
                    append_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "append_batch",
                        failure: RecorderBlockingFailure::CancelledMidFlight {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                clear_blocking_test_hook(&storage, RecorderBlockingTestOperation::Append).await;
                wait_for_blocking_admission_release(
                    &storage,
                    RecorderBlockingTestOperation::Append,
                    "append completion-gate admission release",
                )
                .await;
                let replay = storage.append_batch(append_request).await.unwrap();
                assert_eq!(replay.backend, backend);
                assert!(replay.was_idempotent_replay);
                assert_eq!(persisted_event_count(&config), 1);

                let checkpoint = blocking_test_checkpoint(&replay);
                let checkpoint_cx = crate::cx::for_testing();
                install_blocking_test_hook(
                    &storage,
                    RecorderBlockingTestOperation::Checkpoint,
                    RecorderBlockingTestHook {
                        before: Arc::new(|| {}),
                        after: {
                            let checkpoint_cx = checkpoint_cx.clone();
                            Arc::new(move || {
                                checkpoint_cx.cancel_with(
                                    crate::outcome::CancelKind::User,
                                    Some("recorder checkpoint completion delivery gate test"),
                                );
                            })
                        },
                    },
                )
                .await;
                let checkpoint_error = storage
                    .commit_checkpoint_with_cx(&checkpoint_cx, checkpoint.clone())
                    .await
                    .expect_err("a checkpoint cancelled before result delivery must not succeed");
                assert!(matches!(
                    checkpoint_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "commit_checkpoint",
                        failure: RecorderBlockingFailure::CancelledMidFlight {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                clear_blocking_test_hook(&storage, RecorderBlockingTestOperation::Checkpoint).await;
                wait_for_blocking_admission_release(
                    &storage,
                    RecorderBlockingTestOperation::Checkpoint,
                    "checkpoint completion-gate admission release",
                )
                .await;
                assert_eq!(
                    storage.commit_checkpoint(checkpoint.clone()).await.unwrap(),
                    CheckpointCommitOutcome::NoopAlreadyAdvanced
                );
                assert_eq!(
                    storage.read_checkpoint(&checkpoint.consumer).await.unwrap(),
                    Some(checkpoint)
                );
            }
        });
    }

    #[test]
    fn mutation_with_cx_midflight_cancel_retains_owned_settlement_and_exact_retry() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                config.append_log.queue_capacity = 1;
                config.rusqlite.queue_capacity = 1;
                let storage = Arc::new(bootstrap_recorder_storage(config.clone()).unwrap());
                let polling_thread = std::thread::current().id();

                let append_started = Arc::new(AtomicBool::new(false));
                let append_completed = Arc::new(AtomicBool::new(false));
                let append_thread = Arc::new(StdMutex::new(None));
                let append_release = Arc::new((StdMutex::new(false), Condvar::new()));
                install_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Append,
                    RecorderBlockingTestHook {
                        before: {
                            let append_started = Arc::clone(&append_started);
                            let append_thread = Arc::clone(&append_thread);
                            let append_release = Arc::clone(&append_release);
                            Arc::new(move || {
                                *append_thread.lock().unwrap() = Some(std::thread::current().id());
                                append_started.store(true, Ordering::Release);
                                wait_for_blocking_test_release(&append_release, backend, "append");
                            })
                        },
                        after: {
                            let append_completed = Arc::clone(&append_completed);
                            Arc::new(move || append_completed.store(true, Ordering::Release))
                        },
                    },
                )
                .await;
                let append_request = AppendRequest {
                    batch_id: format!("midflight-append-{backend}"),
                    events: vec![sample_event("midflight-event", 7, 0, "settled-once")],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 1,
                };
                let append_cx = crate::cx::for_testing();
                let append_task_cx = append_cx.clone();
                let append_task_storage = Arc::clone(&storage);
                let append_task_request = append_request.clone();
                let (append_result_tx, append_result_rx) = crate::runtime_async::oneshot::channel();
                let append_task = crate::runtime_async::task::spawn(async move {
                    let result = append_task_storage
                        .append_batch_with_cx(&append_task_cx, append_task_request)
                        .await;
                    let _ = append_result_tx.send(result);
                });

                wait_for_test_flag(&append_started, "blocking recorder append admission").await;
                assert_ne!(
                    *append_thread.lock().unwrap(),
                    Some(polling_thread),
                    "{backend} append body ran inline on the executor thread"
                );
                let append_pre_cancel_cx = crate::cx::for_testing();
                append_pre_cancel_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("concurrent append pre-cancel test"),
                );
                let pre_cancel_error = storage
                    .append_batch_with_cx(&append_pre_cancel_cx, append_request.clone())
                    .await
                    .expect_err("pre-cancel must take precedence over append overload");
                assert!(matches!(
                    pre_cancel_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "append_batch",
                        failure: RecorderBlockingFailure::CancelledBeforeStart { .. }
                    }
                ));
                let append_overload = storage
                    .append_batch(AppendRequest {
                        batch_id: format!("overlapping-append-{backend}"),
                        events: vec![sample_event("overlapping-event", 7, 1, "must-not-write")],
                        required_durability: DurabilityLevel::Fsync,
                        producer_ts_ms: 2,
                    })
                    .await
                    .expect_err("admitted append must retain its configured capacity");
                assert!(matches!(
                    append_overload,
                    RecorderStorageError::QueueFull { capacity: 1 }
                ));
                append_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("recorder append mid-flight cancel test"),
                );
                let append_error = crate::runtime_async::timeout(
                    std::time::Duration::from_secs(5),
                    crate::runtime_async::oneshot_recv(append_result_rx),
                )
                .await
                .expect("mid-flight append cancellation did not settle within 5s")
                .expect("append task dropped its result sender")
                .expect_err("mid-flight append cancellation must not report success");
                assert!(matches!(
                    append_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "append_batch",
                        failure: RecorderBlockingFailure::CancelledMidFlight {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                assert!(
                    !append_completed.load(Ordering::Acquire),
                    "{backend} append cancellation waited for the held blocking body"
                );
                release_blocking_test_gate(&append_release);
                clear_blocking_test_hook(storage.as_ref(), RecorderBlockingTestOperation::Append)
                    .await;
                append_task.await.unwrap();
                assert!(append_completed.load(Ordering::Acquire));
                wait_for_blocking_admission_release(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Append,
                    "append admission release after late settlement",
                )
                .await;

                let reconciled_append = storage.append_batch(append_request).await.unwrap();
                assert_eq!(reconciled_append.backend, backend);
                assert!(reconciled_append.was_idempotent_replay);
                assert_eq!(reconciled_append.first_offset.ordinal, 0);
                assert_eq!(reconciled_append.last_offset.ordinal, 0);
                assert_eq!(persisted_event_count(&config), 1);
                assert_eq!(
                    storage.flush(FlushMode::Durable).await.unwrap().backend,
                    backend
                );

                let checkpoint = blocking_test_checkpoint(&reconciled_append);
                let checkpoint_started = Arc::new(AtomicBool::new(false));
                let checkpoint_completed = Arc::new(AtomicBool::new(false));
                let checkpoint_thread = Arc::new(StdMutex::new(None));
                let checkpoint_release = Arc::new((StdMutex::new(false), Condvar::new()));
                install_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Checkpoint,
                    RecorderBlockingTestHook {
                        before: {
                            let checkpoint_started = Arc::clone(&checkpoint_started);
                            let checkpoint_thread = Arc::clone(&checkpoint_thread);
                            let checkpoint_release = Arc::clone(&checkpoint_release);
                            Arc::new(move || {
                                *checkpoint_thread.lock().unwrap() =
                                    Some(std::thread::current().id());
                                checkpoint_started.store(true, Ordering::Release);
                                wait_for_blocking_test_release(
                                    &checkpoint_release,
                                    backend,
                                    "checkpoint",
                                );
                            })
                        },
                        after: {
                            let checkpoint_completed = Arc::clone(&checkpoint_completed);
                            Arc::new(move || checkpoint_completed.store(true, Ordering::Release))
                        },
                    },
                )
                .await;
                let checkpoint_cx = crate::cx::for_testing();
                let checkpoint_task_cx = checkpoint_cx.clone();
                let checkpoint_task_storage = Arc::clone(&storage);
                let checkpoint_task_value = checkpoint.clone();
                let (checkpoint_result_tx, checkpoint_result_rx) =
                    crate::runtime_async::oneshot::channel();
                let checkpoint_task = crate::runtime_async::task::spawn(async move {
                    let result = checkpoint_task_storage
                        .commit_checkpoint_with_cx(&checkpoint_task_cx, checkpoint_task_value)
                        .await;
                    let _ = checkpoint_result_tx.send(result);
                });

                wait_for_test_flag(
                    &checkpoint_started,
                    "blocking recorder checkpoint admission",
                )
                .await;
                assert_ne!(
                    *checkpoint_thread.lock().unwrap(),
                    Some(polling_thread),
                    "{backend} checkpoint body ran inline on the executor thread"
                );
                let checkpoint_pre_cancel_cx = crate::cx::for_testing();
                checkpoint_pre_cancel_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("concurrent checkpoint pre-cancel test"),
                );
                let pre_cancel_error = storage
                    .commit_checkpoint_with_cx(&checkpoint_pre_cancel_cx, checkpoint.clone())
                    .await
                    .expect_err("pre-cancel must take precedence over checkpoint overload");
                assert!(matches!(
                    pre_cancel_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "commit_checkpoint",
                        failure: RecorderBlockingFailure::CancelledBeforeStart { .. }
                    }
                ));
                let checkpoint_overload = storage
                    .commit_checkpoint(checkpoint.clone())
                    .await
                    .expect_err("checkpoint single-flight must reject overlapping work");
                assert!(matches!(
                    checkpoint_overload,
                    RecorderStorageError::QueueFull { capacity: 1 }
                ));
                checkpoint_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("recorder checkpoint mid-flight cancel test"),
                );
                let checkpoint_error = crate::runtime_async::timeout(
                    std::time::Duration::from_secs(5),
                    crate::runtime_async::oneshot_recv(checkpoint_result_rx),
                )
                .await
                .expect("mid-flight checkpoint cancellation did not settle within 5s")
                .expect("checkpoint task dropped its result sender")
                .expect_err("mid-flight checkpoint cancellation must not report success");
                assert!(matches!(
                    checkpoint_error,
                    RecorderStorageError::BlockingOperation {
                        operation: "commit_checkpoint",
                        failure: RecorderBlockingFailure::CancelledMidFlight {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                assert!(
                    !checkpoint_completed.load(Ordering::Acquire),
                    "{backend} checkpoint cancellation waited for the held blocking body"
                );
                release_blocking_test_gate(&checkpoint_release);
                clear_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Checkpoint,
                )
                .await;
                checkpoint_task.await.unwrap();
                assert!(checkpoint_completed.load(Ordering::Acquire));
                wait_for_blocking_admission_release(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Checkpoint,
                    "checkpoint admission release after late settlement",
                )
                .await;

                assert_eq!(
                    storage.commit_checkpoint(checkpoint.clone()).await.unwrap(),
                    CheckpointCommitOutcome::NoopAlreadyAdvanced
                );
                assert_eq!(
                    storage.read_checkpoint(&checkpoint.consumer).await.unwrap(),
                    Some(checkpoint.clone())
                );
                drop(storage);

                let reopened = bootstrap_recorder_storage(config.clone()).unwrap();
                assert_eq!(persisted_event_count(&config), 1);
                assert_eq!(
                    reopened
                        .read_checkpoint(&checkpoint.consumer)
                        .await
                        .unwrap(),
                    Some(checkpoint)
                );
                assert_eq!(
                    reopened
                        .health()
                        .await
                        .latest_offset
                        .map(|offset| offset.ordinal),
                    Some(0)
                );
            }
        });
    }

    #[test]
    fn cross_operation_blocking_bodies_share_one_serialization_authority() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                let storage = Arc::new(bootstrap_recorder_storage(config.clone()).unwrap());
                let active_bodies = Arc::new(AtomicUsize::new(0));
                let append_started = Arc::new(AtomicBool::new(false));
                let checkpoint_started = Arc::new(AtomicBool::new(false));
                let flush_started = Arc::new(AtomicBool::new(false));
                let append_release = Arc::new((StdMutex::new(false), Condvar::new()));

                install_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Append,
                    RecorderBlockingTestHook {
                        before: {
                            let active_bodies = Arc::clone(&active_bodies);
                            let append_started = Arc::clone(&append_started);
                            let append_release = Arc::clone(&append_release);
                            Arc::new(move || {
                                assert_eq!(
                                    active_bodies.fetch_add(1, Ordering::AcqRel),
                                    0,
                                    "{backend} append overlapped another mutation body"
                                );
                                append_started.store(true, Ordering::Release);
                                wait_for_blocking_test_release(
                                    &append_release,
                                    backend,
                                    "cross-operation append",
                                );
                            })
                        },
                        after: {
                            let active_bodies = Arc::clone(&active_bodies);
                            Arc::new(move || {
                                assert_eq!(active_bodies.fetch_sub(1, Ordering::AcqRel), 1);
                            })
                        },
                    },
                )
                .await;
                install_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Checkpoint,
                    RecorderBlockingTestHook {
                        before: {
                            let active_bodies = Arc::clone(&active_bodies);
                            let checkpoint_started = Arc::clone(&checkpoint_started);
                            Arc::new(move || {
                                assert_eq!(
                                    active_bodies.fetch_add(1, Ordering::AcqRel),
                                    0,
                                    "{backend} checkpoint overlapped another mutation body"
                                );
                                checkpoint_started.store(true, Ordering::Release);
                            })
                        },
                        after: {
                            let active_bodies = Arc::clone(&active_bodies);
                            Arc::new(move || {
                                assert_eq!(active_bodies.fetch_sub(1, Ordering::AcqRel), 1);
                            })
                        },
                    },
                )
                .await;
                install_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Flush,
                    RecorderBlockingTestHook {
                        before: {
                            let active_bodies = Arc::clone(&active_bodies);
                            let flush_started = Arc::clone(&flush_started);
                            Arc::new(move || {
                                assert_eq!(
                                    active_bodies.fetch_add(1, Ordering::AcqRel),
                                    0,
                                    "{backend} flush overlapped another mutation body"
                                );
                                flush_started.store(true, Ordering::Release);
                            })
                        },
                        after: {
                            let active_bodies = Arc::clone(&active_bodies);
                            Arc::new(move || {
                                assert_eq!(active_bodies.fetch_sub(1, Ordering::AcqRel), 1);
                            })
                        },
                    },
                )
                .await;

                let append_storage = Arc::clone(&storage);
                let append_task = crate::runtime_async::task::spawn(async move {
                    append_storage
                        .append_batch(AppendRequest {
                            batch_id: format!("cross-operation-{backend}"),
                            events: vec![sample_event("cross-operation-event", 13, 0, "ordered")],
                            required_durability: DurabilityLevel::Fsync,
                            producer_ts_ms: 1,
                        })
                        .await
                });
                wait_for_test_flag(&append_started, "cross-operation append body").await;

                let checkpoint = RecorderCheckpoint {
                    consumer: CheckpointConsumerId(format!("cross-operation-{backend}")),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    },
                    schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                    committed_at_ms: 2,
                };
                let checkpoint_storage = Arc::clone(&storage);
                let checkpoint_value = checkpoint.clone();
                let checkpoint_task = crate::runtime_async::task::spawn(async move {
                    checkpoint_storage.commit_checkpoint(checkpoint_value).await
                });
                let flush_storage = Arc::clone(&storage);
                let flush_task = crate::runtime_async::task::spawn(async move {
                    flush_storage.flush(FlushMode::Durable).await
                });
                crate::runtime_async::timeout(std::time::Duration::from_secs(5), async {
                    while blocking_admission_depth(
                        storage.as_ref(),
                        RecorderBlockingTestOperation::Checkpoint,
                    ) != 1
                        || blocking_admission_depth(
                            storage.as_ref(),
                            RecorderBlockingTestOperation::Flush,
                        ) != 1
                    {
                        crate::runtime_async::yield_now().await;
                    }
                })
                .await
                .expect("checkpoint and flush did not enter their bounded admissions");
                assert!(!checkpoint_started.load(Ordering::Acquire));
                assert!(!flush_started.load(Ordering::Acquire));

                release_blocking_test_gate(&append_release);
                let (append_result, checkpoint_result, flush_result) =
                    crate::runtime_async::timeout(std::time::Duration::from_secs(5), async {
                        (append_task.await, checkpoint_task.await, flush_task.await)
                    })
                    .await
                    .expect("serialized recorder mutations did not all settle within 5s");
                let append = append_result.unwrap().unwrap();
                assert_eq!(append.backend, backend);
                assert_eq!(
                    checkpoint_result.unwrap().unwrap(),
                    CheckpointCommitOutcome::Advanced
                );
                assert_eq!(flush_result.unwrap().unwrap().backend, backend);
                assert!(checkpoint_started.load(Ordering::Acquire));
                assert!(flush_started.load(Ordering::Acquire));
                assert_eq!(active_bodies.load(Ordering::Acquire), 0);
                assert_eq!(persisted_event_count(&config), 1);
                assert_eq!(
                    storage.read_checkpoint(&checkpoint.consumer).await.unwrap(),
                    Some(checkpoint)
                );
                clear_blocking_test_hook(storage.as_ref(), RecorderBlockingTestOperation::Append)
                    .await;
                clear_blocking_test_hook(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Checkpoint,
                )
                .await;
                clear_blocking_test_hook(storage.as_ref(), RecorderBlockingTestOperation::Flush)
                    .await;
            }
        });
    }

    #[test]
    fn flush_with_cx_leaves_executor_responsive_and_reopens_for_both_backends() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                let storage = bootstrap_recorder_storage(config.clone()).unwrap();
                storage
                    .append_batch(AppendRequest {
                        batch_id: format!("blocking-flush-{backend}"),
                        events: vec![sample_event("blocking-flush-event", 1, 0, "durable")],
                        required_durability: DurabilityLevel::Enqueued,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();

                let polling_thread = std::thread::current().id();
                let blocking_thread = Arc::new(StdMutex::new(None));
                let started = Arc::new(AtomicBool::new(false));
                let completed = Arc::new(AtomicBool::new(false));
                let sibling_ran = Arc::new(AtomicBool::new(false));
                let release = Arc::new((StdMutex::new(false), Condvar::new()));
                let hook = RecorderBlockingTestHook {
                    before: {
                        let blocking_thread = Arc::clone(&blocking_thread);
                        let started = Arc::clone(&started);
                        let release = Arc::clone(&release);
                        Arc::new(move || {
                            *blocking_thread.lock().unwrap() = Some(std::thread::current().id());
                            started.store(true, Ordering::Release);
                            wait_for_blocking_test_release(&release, backend, "flush");
                        })
                    },
                    after: {
                        let completed = Arc::clone(&completed);
                        Arc::new(move || completed.store(true, Ordering::Release))
                    },
                };
                install_flush_test_hook(&storage, hook).await;

                let cx = crate::cx::for_request();
                let sibling = async {
                    wait_for_test_flag(&started, "blocking recorder flush admission").await;
                    sibling_ran.store(true, Ordering::Release);
                    release_blocking_test_gate(&release);
                };
                let (flush, ()) =
                    futures::join!(storage.flush_with_cx(&cx, FlushMode::Durable), sibling);
                let stats = flush.unwrap();

                assert_eq!(stats.backend, backend);
                assert_eq!(
                    stats.latest_offset.as_ref().map(|offset| offset.ordinal),
                    Some(0)
                );
                assert!(sibling_ran.load(Ordering::Acquire));
                assert!(completed.load(Ordering::Acquire));
                assert_ne!(
                    *blocking_thread.lock().unwrap(),
                    Some(polling_thread),
                    "{backend} flush body ran inline on the executor thread"
                );

                drop(storage);
                let reopened = bootstrap_recorder_storage(config).unwrap();
                assert_eq!(
                    reopened
                        .health()
                        .await
                        .latest_offset
                        .as_ref()
                        .map(|offset| offset.ordinal),
                    Some(0),
                    "{backend} durable flush did not survive reopen"
                );
            }
        });
    }

    #[test]
    fn flush_with_cx_pre_cancel_never_enters_blocking_body() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                let storage = bootstrap_recorder_storage(config).unwrap();
                let entered = Arc::new(AtomicBool::new(false));
                install_flush_test_hook(
                    &storage,
                    RecorderBlockingTestHook {
                        before: {
                            let entered = Arc::clone(&entered);
                            Arc::new(move || entered.store(true, Ordering::Release))
                        },
                        after: Arc::new(|| {}),
                    },
                )
                .await;

                let cx = crate::cx::for_testing();
                cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("recorder flush pre-cancel test"),
                );
                let error = storage
                    .flush_with_cx(&cx, FlushMode::Durable)
                    .await
                    .expect_err("pre-cancelled flush must not report success");
                assert!(matches!(
                    error,
                    RecorderStorageError::BlockingOperation {
                        operation: "flush",
                        failure: RecorderBlockingFailure::CancelledBeforeStart {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                assert!(
                    !entered.load(Ordering::Acquire),
                    "{backend} pre-cancelled flush entered the blocking body"
                );
                clear_flush_test_hook(&storage).await;
                assert_eq!(
                    storage.flush(FlushMode::Buffered).await.unwrap().backend,
                    backend,
                    "{backend} pre-cancellation leaked its exclusive flush admission"
                );
            }
        });
    }

    #[test]
    fn flush_with_cx_midflight_cancel_is_non_success_and_retry_reconciles() {
        run_async_test(async {
            for &backend in RecorderBackendKind::opening_on_this_platform() {
                let dir = tempdir().unwrap();
                let mut config = recorder_test_config(dir.path());
                config.backend = backend;
                let storage = Arc::new(bootstrap_recorder_storage(config.clone()).unwrap());
                storage
                    .append_batch(AppendRequest {
                        batch_id: format!("cancelled-flush-{backend}"),
                        events: vec![sample_event("cancelled-flush-event", 1, 0, "settle")],
                        required_durability: DurabilityLevel::Enqueued,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();

                let started = Arc::new(AtomicBool::new(false));
                let completed = Arc::new(AtomicBool::new(false));
                let release = Arc::new((StdMutex::new(false), Condvar::new()));
                install_flush_test_hook(
                    &storage,
                    RecorderBlockingTestHook {
                        before: {
                            let started = Arc::clone(&started);
                            let release = Arc::clone(&release);
                            Arc::new(move || {
                                started.store(true, Ordering::Release);
                                wait_for_blocking_test_release(&release, backend, "flush");
                            })
                        },
                        after: {
                            let completed = Arc::clone(&completed);
                            Arc::new(move || completed.store(true, Ordering::Release))
                        },
                    },
                )
                .await;

                let cx = crate::cx::for_testing();
                let task_cx = cx.clone();
                let task_storage = Arc::clone(&storage);
                let (result_tx, result_rx) = crate::runtime_async::oneshot::channel();
                let flush_task = crate::runtime_async::task::spawn(async move {
                    let result = task_storage
                        .flush_with_cx(&task_cx, FlushMode::Durable)
                        .await;
                    let _ = result_tx.send(result);
                });

                wait_for_test_flag(&started, "mid-flight recorder flush admission").await;
                let pre_cancelled_cx = crate::cx::for_testing();
                pre_cancelled_cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("concurrent recorder flush pre-cancel test"),
                );
                let pre_cancelled = storage
                    .flush_with_cx(&pre_cancelled_cx, FlushMode::Buffered)
                    .await
                    .expect_err("pre-cancellation must take precedence over overload");
                assert!(matches!(
                    pre_cancelled,
                    RecorderStorageError::BlockingOperation {
                        operation: "flush",
                        failure: RecorderBlockingFailure::CancelledBeforeStart {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                let overload = storage
                    .flush(FlushMode::Buffered)
                    .await
                    .expect_err("a second flush must not occupy another blocking worker");
                assert!(
                    matches!(overload, RecorderStorageError::QueueFull { capacity: 1 }),
                    "{backend} returned the wrong concurrent-flush admission error: {overload}"
                );
                cx.cancel_with(
                    crate::outcome::CancelKind::User,
                    Some("recorder flush mid-flight cancel test"),
                );
                let error = crate::runtime_async::timeout(
                    std::time::Duration::from_secs(5),
                    crate::runtime_async::oneshot_recv(result_rx),
                )
                .await
                .expect("mid-flight flush cancellation did not settle within 5s")
                .expect("flush task dropped its result sender")
                .expect_err("mid-flight cancellation must not report durable success");
                assert!(matches!(
                    error,
                    RecorderStorageError::BlockingOperation {
                        operation: "flush",
                        failure: RecorderBlockingFailure::CancelledMidFlight {
                            kind: Some(crate::outcome::CancelKind::User)
                        }
                    }
                ));
                assert!(
                    !completed.load(Ordering::Acquire),
                    "{backend} cancellation waited for the held flush body"
                );
                release_blocking_test_gate(&release);
                clear_flush_test_hook(storage.as_ref()).await;
                flush_task.await.unwrap();
                wait_for_blocking_admission_release(
                    storage.as_ref(),
                    RecorderBlockingTestOperation::Flush,
                    "flush admission release after late settlement",
                )
                .await;
                let reconciled = storage.flush(FlushMode::Durable).await.unwrap();
                assert_eq!(reconciled.backend, backend);
                assert!(completed.load(Ordering::Acquire));
                drop(storage);

                let reopened = bootstrap_recorder_storage(config).unwrap();
                assert_eq!(
                    reopened
                        .health()
                        .await
                        .latest_offset
                        .as_ref()
                        .map(|offset| offset.ordinal),
                    Some(0),
                    "{backend} retry did not reconcile the cancelled flush before reopen"
                );
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn enqueued_durability_does_not_fsync() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            assert_eq!(resp.committed_durability, DurabilityLevel::Enqueued);
            assert_eq!(resp.accepted_count, 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn fsync_durability_committed() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            assert_eq!(resp.committed_durability, DurabilityLevel::Fsync);
            // State should be persisted (fsync does persist_state)
            assert!(dir.path().join("state.json").exists());
        });
    }

    // ── Reopen persistence ───────────────────────────────────────────

    #[test]
    fn persisted_state_canonical_bytes_preserve_legacy_fields_and_sort_keys() {
        // Deliberately unsorted legacy JSON, independent of the serializer.
        let legacy = r#"{
            "segment_id": 7, "next_offset": 123, "next_ordinal": 2,
            "checkpoints": {
                "z-reader": {"consumer":"z-reader","upto_offset":{"segment_id":7,"byte_offset":80,"ordinal":1},"schema_version":"v1","committed_at_ms":22},
                "a-reader": {"consumer":"a-reader","upto_offset":{"segment_id":7,"byte_offset":0,"ordinal":0},"schema_version":"v1","committed_at_ms":11}
            }
        }"#;
        let state: PersistedState = serde_json::from_str(legacy).unwrap();
        let expected = state.canonical_bytes().unwrap();
        let text = std::str::from_utf8(&expected).unwrap();
        assert!(text.find("\"a-reader\":").unwrap() < text.find("\"z-reader\":").unwrap());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&expected).unwrap(),
            serde_json::from_str::<serde_json::Value>(legacy).unwrap(),
            "canonicalization must preserve every legacy field and value"
        );

        // Freshly seeded maps and alternating insertion order must produce
        // identical bytes, including after decoding a prior publication.
        for reverse in [false, true].into_iter().cycle().take(32) {
            let mut rebuilt = PersistedState {
                checkpoints: HashMap::new(),
                ..state.clone()
            };
            let keys = if reverse {
                ["z-reader", "a-reader"]
            } else {
                ["a-reader", "z-reader"]
            };
            for key in keys {
                rebuilt
                    .checkpoints
                    .insert(key.to_string(), state.checkpoints[key].clone());
            }
            assert_eq!(rebuilt.canonical_bytes().unwrap(), expected);
            let decoded: PersistedState = serde_json::from_slice(&expected).unwrap();
            assert_eq!(decoded.canonical_bytes().unwrap(), expected);
        }

        let mut advanced = state.clone();
        advanced.next_offset += 1;
        assert_ne!(advanced.canonical_bytes().unwrap(), expected);
        let mut changed_checkpoint = state;
        changed_checkpoint
            .checkpoints
            .get_mut("a-reader")
            .unwrap()
            .committed_at_ms += 1;
        assert_ne!(changed_checkpoint.canonical_bytes().unwrap(), expected);
    }

    #[test]
    fn sqlite_read_admission_and_cancel_precedence_reach_enum_dispatch() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage =
                RusqliteRecorderStorage::open(recorder_test_config(dir.path()).rusqlite).unwrap();
            let slot = try_acquire_owned_bounded_slot(&storage.read_in_flight, 1).unwrap();
            let storage = RecorderStorageInstance::Rusqlite(storage);
            let consumer = CheckpointConsumerId("reader".to_string());
            assert!(matches!(
                storage.read_checkpoint(&consumer).await,
                Err(RecorderStorageError::QueueFull { capacity: 1 })
            ));
            let cancelled = crate::cx::for_testing();
            cancelled.cancel_with(
                crate::outcome::CancelKind::User,
                Some("private-read-canary"),
            );
            assert!(matches!(
                storage.read_checkpoint_with_cx(&cancelled, &consumer).await,
                Err(RecorderStorageError::BlockingOperation { .. })
            ));
            let health = storage.health_with_cx(&cancelled).await;
            assert_eq!(health.backend, RecorderBackendKind::Rusqlite);
            assert!(health.degraded);
            assert!(!health.last_error.unwrap().contains("private-read-canary"));
            drop(slot);
            let cx = crate::cx::for_testing();
            assert!(
                storage
                    .read_checkpoint_with_cx(&cx, &consumer)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                storage
                    .lag_metrics_with_cx(&cx)
                    .await
                    .unwrap()
                    .consumers
                    .is_empty()
            );
            assert!(!storage.health_with_cx(&cx).await.degraded);
        });
    }

    #[cfg(unix)]
    #[test]
    fn writer_lease_handoff_flushes_before_unlock_with_inherited_descriptors() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            storage
                .append_batch(AppendRequest {
                    batch_id: "buffered-before-handoff".to_string(),
                    events: vec![sample_event("buffered", 1, 0, "retained")],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            let (inherited, expected_bytes) = {
                let inner = storage.inner.lock().await;
                let mut inherited = vec![
                    inner.writer.get_ref().try_clone().unwrap(),
                    inner.state_file.lock.try_clone().unwrap(),
                ];
                inherited.extend(
                    inner
                        .state_file
                        .path_leases
                        .iter()
                        .map(|lease| lease.file.try_clone().unwrap()),
                );
                assert_eq!(inherited.len(), 6);
                assert!(!inner.writer.buffer().is_empty());
                assert!(std::fs::read(&config.data_path).unwrap().is_empty());
                (inherited, inner.writer.buffer().to_vec())
            };
            assert_eq!(Arc::strong_count(&storage.inner), 1);
            drop(storage);
            assert_eq!(std::fs::read(&config.data_path).unwrap(), expected_bytes);
            // These descriptors model the OFDs inherited between fork and exec.
            // They stay open throughout handoff, without sleeps or fork timing.
            let successor = AppendLogRecorderStorage::open(config.clone()).unwrap();
            assert_eq!(successor.health().await.latest_offset.unwrap().ordinal, 0);
            for _ in 0..2 {
                let error = AppendLogRecorderStorage::open(config.clone()).unwrap_err();
                assert!(matches!(error, RecorderStorageError::Io(ref io)
                    if io.raw_os_error() == fs2::lock_contended_error().raw_os_error()));
            }
            drop(inherited);
            // Closing the old OFDs must not release the successor's new lease.
            assert!(AppendLogRecorderStorage::open(config.clone()).is_err());
            drop(successor);
            AppendLogRecorderStorage::open(config).unwrap();
        });
    }

    #[cfg(unix)]
    #[test]
    fn unacquired_writer_lease_guard_never_unlocks_a_shared_description() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("lease");
        let mut owner = RecorderLeaseFile::new(File::create(&path).unwrap());
        owner.acquire().unwrap();
        let inherited = owner.try_clone().unwrap();
        // Even a duplicate of the actual locked OFD conveys no guard authority.
        drop(RecorderLeaseFile::new(inherited.try_clone().unwrap()));
        let mut contender = RecorderLeaseFile::new(File::open(&path).unwrap());
        assert_eq!(
            contender.acquire().unwrap_err().raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        drop(contender);
        let mut successor = RecorderLeaseFile::new(File::open(&path).unwrap());
        assert!(successor.acquire().is_err());
        drop(owner);
        successor.acquire().unwrap();
        drop(inherited);
        let mut rejected = RecorderLeaseFile::new(File::open(&path).unwrap());
        assert!(rejected.acquire().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn owned_repair_preserves_buffered_receipts_and_removes_failed_batch_suffix() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            let mut request = AppendRequest {
                batch_id: "acknowledged".to_string(),
                events: vec![sample_event("acknowledged", 1, 0, "keep")],
                required_durability: DurabilityLevel::Enqueued,
                producer_ts_ms: 1,
            };
            storage.append_batch(request.clone()).await.unwrap();
            {
                let mut inner = storage.inner.lock().await;
                let boundary = AppendRepairBoundary {
                    next_offset: inner.next_offset,
                    next_ordinal: inner.next_ordinal,
                    latest_record_start: inner.latest_record_start,
                };
                // Reproduce a complete unreceipted record followed by a torn
                // next record, leaving the earlier acknowledged record buffered.
                let payload =
                    serde_json::to_vec(&sample_event("unreceipted", 1, 1, "discard")).unwrap();
                inner
                    .writer
                    .write_all(&(payload.len() as u32).to_le_bytes())
                    .unwrap();
                inner.writer.write_all(&payload).unwrap();
                inner.latest_record_start = Some(inner.next_offset);
                inner.next_offset += 4 + payload.len() as u64;
                inner.next_ordinal += 1;
                inner.writer.write_all(&100u32.to_le_bytes()).unwrap();
                inner.writer.write_all(b"torn").unwrap();
                inner.writer_failed = true;
                inner.repair_boundary = Some(boundary);
            }
            request.batch_id = "retry".to_string();
            request.events = vec![sample_event("retry", 1, 1, "keep too")];
            request.required_durability = DurabilityLevel::Fsync;
            let response = storage.append_batch(request.clone()).await.unwrap();
            assert_eq!(response.first_offset.ordinal, 1);
            let before_retry = std::fs::read(&config.data_path).unwrap();
            assert!(
                storage
                    .append_batch(request)
                    .await
                    .unwrap()
                    .was_idempotent_replay
            );
            assert_eq!(std::fs::read(&config.data_path).unwrap(), before_retry);
            let mut cursor = 0usize;
            let mut ids = Vec::new();
            while cursor < before_retry.len() {
                let size = u32::from_le_bytes(before_retry[cursor..cursor + 4].try_into().unwrap())
                    as usize;
                cursor += 4;
                let event: RecorderEvent =
                    serde_json::from_slice(&before_retry[cursor..cursor + size]).unwrap();
                ids.push(event.event_id);
                cursor += size;
            }
            assert_eq!(ids, ["acknowledged", "retry"]);
            assert!(!storage.health().await.degraded);
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config).unwrap();
            assert_eq!(reopened.health().await.latest_offset.unwrap().ordinal, 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn role_neutral_path_leases_reject_cross_role_opens_without_mutating_owner() {
        run_async_test(async {
            for collision in 0..4 {
                let root = tempdir().unwrap();
                let config = test_config(root.path());
                let owner = AppendLogRecorderStorage::open(config.clone()).unwrap();
                owner
                    .append_batch(AppendRequest {
                        batch_id: "owner".to_string(),
                        events: vec![sample_event("owner", 1, 0, "preserve")],
                        required_durability: DurabilityLevel::Fsync,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();
                let data = std::fs::read(&config.data_path).unwrap();
                let state = std::fs::read(&config.state_path).unwrap();
                let mut contender = AppendLogStorageConfig {
                    data_path: root.path().join("other-events.log"),
                    state_path: root.path().join("other-state.json"),
                    ..config.clone()
                };
                match collision {
                    0 => contender.data_path = config.state_path.clone(),
                    1 => contender.state_path = config.data_path.clone(),
                    2 => contender.data_path = config.state_path.with_extension("tmp"),
                    3 => contender.data_path = recorder_state_lock_path(&config.state_path),
                    _ => unreachable!(),
                }
                assert!(AppendLogRecorderStorage::open(contender).is_err());
                assert_eq!(std::fs::read(&config.data_path).unwrap(), data);
                assert_eq!(std::fs::read(&config.state_path).unwrap(), state);
                owner.flush(FlushMode::Durable).await.unwrap();
                // Failed-open rollback must release any earlier name leases.
                let independent = AppendLogRecorderStorage::open(AppendLogStorageConfig {
                    data_path: root.path().join("other-events.log"),
                    state_path: root.path().join("other-state.json"),
                    ..config.clone()
                })
                .unwrap();
                drop(independent);
                drop(owner);
                assert!(AppendLogRecorderStorage::open(config).is_ok());
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn recorder_paths_cannot_target_the_lease_namespace() {
        for name in [
            format!("{RECORDER_PATH_LEASE_PREFIX}reserved"),
            ".FT-RECORDER-LEASE-reserved".to_string(),
            RECORDER_PATH_LEASE_DIRECTORY.to_string(),
            ".FT-RECORDER-LEASES/child".to_string(),
        ] {
            let root = tempdir().unwrap();
            let mut config = test_config(root.path());
            config.data_path = root.path().join(name);
            assert!(matches!(
                AppendLogRecorderStorage::open(config),
                Err(RecorderStorageError::InvalidRequest { .. })
            ));
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_leases_preserve_filesystem_equivalence_for_absent_targets() {
        for (original, alias) in [
            ("State.json", "STATE.JSON"),
            ("caf\u{e9}.json", "cafe\u{301}.json"),
        ] {
            let root = tempdir().unwrap();
            // Probe the actual parent filesystem without creating either target.
            let probe = root.path().join("probe");
            std::fs::create_dir(&probe).unwrap();
            std::fs::write(probe.join(original), b"probe").unwrap();
            let equivalent = probe.join(alias).exists();
            let mut config = test_config(root.path());
            config.state_path = root.path().join(original);
            let owner = AppendLogRecorderStorage::open(config.clone()).unwrap();
            assert!(!config.state_path.exists());
            let data_before = std::fs::read(&config.data_path).unwrap();
            let contender = AppendLogRecorderStorage::open(AppendLogStorageConfig {
                data_path: root.path().join(alias),
                state_path: root.path().join("contender.json"),
                ..config.clone()
            });
            if equivalent {
                assert!(
                    contender.is_err(),
                    "equivalent missing target acquired twice"
                );
                assert!(!config.state_path.exists());
            } else {
                assert!(contender.is_ok(), "distinct names must remain independent");
                eprintln!(
                    "case/Unicode alias exclusion not exercised for {original:?}: filesystem distinguishes names"
                );
            }
            assert_eq!(std::fs::read(&config.data_path).unwrap(), data_before);
            drop(contender);
            drop(owner);
            assert!(AppendLogRecorderStorage::open(config).is_ok());
        }
    }

    // Lease admission runs only where the append log can open. Off Unix the
    // open refuses before any path work (see
    // append_log_refuses_off_unix_before_touching_the_filesystem).
    #[cfg(unix)]
    #[test]
    fn path_leases_reject_unicode_aliases_of_reserved_ancestors() {
        let root = tempdir().unwrap();
        let reserved = root.path().join(RECORDER_PATH_LEASE_DIRECTORY);
        let alias = root.path().join(".ft-recorder-lea\u{17f}es");
        // Store the non-ASCII spelling so canonicalization cannot make the
        // ASCII fast rejection hide a broken identity-based ancestor check.
        std::fs::create_dir(&alias).unwrap();
        if !reserved.exists() {
            eprintln!(
                "reserved Unicode alias exclusion not exercised: filesystem distinguishes long-s"
            );
            return;
        }
        let protected = reserved.join("protected.log");
        std::fs::write(&protected, b"lease bytes must survive").unwrap();
        let mut config = test_config(root.path());
        config.data_path = alias.join("protected.log");
        assert!(matches!(
            AppendLogRecorderStorage::open(config),
            Err(RecorderStorageError::InvalidRequest { .. })
        ));
        assert_eq!(
            std::fs::read(&protected).unwrap(),
            b"lease bytes must survive"
        );
        assert_eq!(std::fs::read_dir(&reserved).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn durable_flush_repairs_failed_writer_without_admitting_another_event() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            let request = AppendRequest {
                batch_id: "acknowledged-before-shutdown".to_string(),
                events: vec![sample_event("keep", 1, 0, "buffered")],
                required_durability: DurabilityLevel::Enqueued,
                producer_ts_ms: 1,
            };
            let receipt = storage.append_batch(request.clone()).await.unwrap();
            let acknowledged_end = {
                let mut inner = storage.inner.lock().await;
                let boundary = AppendRepairBoundary {
                    next_offset: inner.next_offset,
                    next_ordinal: inner.next_ordinal,
                    latest_record_start: inner.latest_record_start,
                };
                inner.writer.write_all(&100u32.to_le_bytes()).unwrap();
                inner.writer.write_all(b"torn").unwrap();
                inner.writer_failed = true;
                inner.repair_boundary = Some(boundary);
                boundary.next_offset
            };
            let cx = crate::cx::for_request();
            let flushed = storage
                .flush_with_cx(&cx, FlushMode::Durable)
                .await
                .unwrap();
            assert_eq!(flushed.latest_offset, Some(receipt.last_offset.clone()));
            assert_eq!(
                std::fs::metadata(&config.data_path).unwrap().len(),
                acknowledged_end
            );
            assert!(!storage.inner.lock().await.writer_failed);
            assert!(storage.inner.lock().await.repair_boundary.is_none());
            assert!(!storage.health().await.degraded);
            let bytes = std::fs::read(&config.data_path).unwrap();
            let mut retry = request;
            retry.required_durability = DurabilityLevel::Fsync;
            assert!(
                storage
                    .append_batch(retry)
                    .await
                    .unwrap()
                    .was_idempotent_replay
            );
            assert_eq!(std::fs::read(&config.data_path).unwrap(), bytes);
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config).unwrap();
            assert_eq!(
                reopened.health().await.latest_offset,
                Some(receipt.last_offset)
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn failed_data_writer_refuses_all_mutations_until_reopen() {
        run_async_test(async {
            for capacity in [1, 8192] {
                let dir = tempdir().unwrap();
                let config = test_config(dir.path());
                let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
                let request = |batch: &str| AppendRequest {
                    batch_id: batch.to_string(),
                    events: vec![sample_event(batch, 1, 0, "payload")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                };
                let initial = storage.append_batch(request("initial")).await.unwrap();
                storage.flush(FlushMode::Durable).await.unwrap();
                let before = std::fs::read(&config.data_path).unwrap();
                let state_before = std::fs::read(&config.state_path).unwrap();
                // A real read-only descriptor fails either the direct prefix
                // write (capacity 1) or the buffered flush (capacity 8192).
                storage.inner.lock().await.writer = std::io::BufWriter::with_capacity(
                    capacity,
                    RecorderLeaseFile::new(File::open(&config.data_path).unwrap()),
                );
                assert!(matches!(
                    storage.append_batch(request("failed")).await,
                    Err(RecorderStorageError::AppendLogNeedsRecovery)
                ));
                assert!(matches!(
                    storage.append_batch(request("later")).await,
                    Err(RecorderStorageError::AppendLogNeedsRecovery)
                ));
                assert!(matches!(
                    storage.flush(FlushMode::Durable).await,
                    Err(RecorderStorageError::AppendLogNeedsRecovery)
                ));
                assert!(matches!(
                    storage
                        .commit_checkpoint(RecorderCheckpoint {
                            consumer: CheckpointConsumerId("reader".to_string()),
                            upto_offset: initial.last_offset,
                            schema_version: "v1".to_string(),
                            committed_at_ms: 2,
                        })
                        .await,
                    Err(RecorderStorageError::AppendLogNeedsRecovery)
                ));
                assert!(storage.health().await.degraded);
                assert_eq!(std::fs::read(&config.data_path).unwrap(), before);
                assert_eq!(std::fs::read(&config.state_path).unwrap(), state_before);
                drop(storage);
                let reopened = AppendLogRecorderStorage::open(config).unwrap();
                let next = reopened
                    .append_batch(request("after-reopen"))
                    .await
                    .unwrap();
                assert_eq!(next.first_offset.ordinal, 1);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn oversized_state_refusal_preserves_event_log_before_recovery() {
        let dir = tempdir().unwrap();
        let config = test_config(dir.path());
        let sentinel = b"unscannable event log sentinel";
        std::fs::write(&config.data_path, sentinel).unwrap();
        let state = File::create(&config.state_path).unwrap();
        state
            .set_len(RECORDER_STATE_MAX_BYTES_V1 as u64 + 1)
            .unwrap();
        assert!(matches!(
            AppendLogRecorderStorage::open(config.clone()),
            Err(RecorderStorageError::StateResourceLimit {
                resource: "serialized_bytes",
                ..
            })
        ));
        assert_eq!(std::fs::read(config.data_path).unwrap(), sentinel);
    }

    #[test]
    fn checkpoint_identity_byte_budget_is_inclusive() {
        let mut checkpoint = RecorderCheckpoint {
            consumer: CheckpointConsumerId("a".repeat(RECORDER_STATE_MAX_CONSUMER_BYTES_V1)),
            upto_offset: RecorderOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 0,
            },
            schema_version: "s".repeat(RECORDER_STATE_MAX_SCHEMA_BYTES_V1),
            committed_at_ms: 0,
        };
        validate_checkpoint_state(&checkpoint).unwrap();
        checkpoint.consumer.0.push('a');
        assert!(matches!(
            validate_checkpoint_state(&checkpoint),
            Err(RecorderStorageError::StateResourceLimit {
                resource: "consumer_bytes",
                ..
            })
        ));
        checkpoint.consumer.0.pop();
        checkpoint.schema_version.push('s');
        assert!(matches!(
            validate_checkpoint_state(&checkpoint),
            Err(RecorderStorageError::StateResourceLimit {
                resource: "schema_bytes",
                ..
            })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn state_rename_refusal_with_unchanged_names_is_definitely_unpublished() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let state_file = AppendLogStateFile::open(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = state_file.write(&PersistedState::default()).unwrap_err();
        assert!(matches!(
            err,
            RecorderStorageError::StatePublication {
                phase: StatePublicationPhase::Rename,
                may_be_published: false,
                ..
            }
        ));
        assert!(path.is_dir());
        assert!(dir.path().join(&state_file.temporary_name).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_acknowledgement_loss_retains_progress_and_retries_durably() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let config = test_config(dir.path());
            let storage = AppendLogRecorderStorage::open(config.clone()).unwrap();
            let appended = storage
                .append_batch(AppendRequest {
                    batch_id: "publication-retry".to_string(),
                    events: vec![
                        sample_event("publication-0", 1, 0, "first"),
                        sample_event("publication-1", 1, 1, "second"),
                    ],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            let checkpoint = RecorderCheckpoint {
                consumer: CheckpointConsumerId("private-consumer-canary".to_string()),
                upto_offset: appended.last_offset,
                schema_version: "v1".to_string(),
                committed_at_ms: 2,
            };
            storage
                .inner
                .lock()
                .await
                .state_file
                .fail_after_rename
                .store(true, Ordering::SeqCst);
            let error = storage
                .commit_checkpoint(checkpoint.clone())
                .await
                .unwrap_err();
            assert!(matches!(
                &error,
                RecorderStorageError::StatePublication {
                    phase: StatePublicationPhase::Acknowledge,
                    may_be_published: true,
                    operation_id,
                    ..
                } if operation_id.len() == 64
            ));
            assert!(!error.to_string().contains("private-consumer-canary"));
            assert_eq!(
                storage.read_checkpoint(&checkpoint.consumer).await.unwrap(),
                Some(checkpoint.clone())
            );
            let regressed = RecorderCheckpoint {
                upto_offset: appended.first_offset,
                ..checkpoint.clone()
            };
            assert!(matches!(
                storage.commit_checkpoint(regressed).await,
                Err(RecorderStorageError::CheckpointRegression { .. })
            ));
            // Prove the equal retry really attempts publication: another lost
            // acknowledgement must still return non-success rather than noop.
            storage
                .inner
                .lock()
                .await
                .state_file
                .fail_after_rename
                .store(true, Ordering::SeqCst);
            assert!(matches!(
                storage.commit_checkpoint(checkpoint.clone()).await,
                Err(RecorderStorageError::StatePublication {
                    may_be_published: true,
                    ..
                })
            ));
            assert_eq!(
                storage.commit_checkpoint(checkpoint.clone()).await.unwrap(),
                CheckpointCommitOutcome::NoopAlreadyAdvanced
            );
            drop(storage);
            let reopened = AppendLogRecorderStorage::open(config).unwrap();
            assert_eq!(
                reopened
                    .read_checkpoint(&checkpoint.consumer)
                    .await
                    .unwrap(),
                Some(checkpoint)
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn persisted_state_staging_identity_rejects_replaced_name() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let state_file = AppendLogStateFile::open(&path).unwrap();
        let original = PersistedState::default();
        state_file.write(&original).unwrap();
        let published = std::fs::read(&path).unwrap();
        let mut options = recorder_open_options();
        options.create_new(true).write(true);
        let mut held = state_file
            .directory
            .open_with(&state_file.temporary_name, &options)
            .unwrap();
        held.write_all(b"held candidate").unwrap();
        state_file.check_staging_identity(&held).unwrap();
        let staging = dir.path().join(&state_file.temporary_name);
        std::fs::rename(&staging, dir.path().join("displaced-candidate")).unwrap();
        std::fs::write(&staging, b"replacement candidate").unwrap();
        assert!(state_file.check_staging_identity(&held).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), published);
        assert_eq!(std::fs::read(&staging).unwrap(), b"replacement candidate");
    }

    #[cfg(unix)]
    #[test]
    fn persisted_state_staging_alias_rejection_preserves_published_state() {
        for symlink in [false, true] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("state.json");
            let state_file = AppendLogStateFile::open(&path).unwrap();
            state_file.write(&PersistedState::default()).unwrap();
            let published = std::fs::read(&path).unwrap();
            let victim = dir.path().join("victim");
            std::fs::write(&victim, b"untouched sentinel").unwrap();
            let staging = dir.path().join(&state_file.temporary_name);
            if symlink {
                std::os::unix::fs::symlink(&victim, &staging).unwrap();
            } else {
                std::fs::hard_link(&victim, &staging).unwrap();
            }
            let advanced = PersistedState {
                next_offset: 42,
                ..PersistedState::default()
            };
            assert!(state_file.write(&advanced).is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"untouched sentinel");
            assert_eq!(std::fs::read(&path).unwrap(), published);
        }
    }

    #[cfg(unix)]
    #[test]
    fn persisted_state_publication_uses_canonical_bytes_on_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let state_file = AppendLogStateFile::open(&path).unwrap();
        let mut state = PersistedState::default();
        for consumer in ["z-reader", "a-reader"] {
            state.checkpoints.insert(
                consumer.to_string(),
                RecorderCheckpoint {
                    consumer: CheckpointConsumerId(consumer.to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 1,
                },
            );
        }
        state_file.write(&state).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.find("\"a-reader\":").unwrap() < text.find("\"z-reader\":").unwrap());
        drop(state_file);
        let reopened = AppendLogStateFile::open(&path).unwrap();
        let recovered = reopened.load().unwrap();
        assert_eq!(recovered.checkpoints, state.checkpoints);
        reopened.write(&recovered).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn reopen_continues_ordinals() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            {
                let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
                let _ = storage
                    .append_batch(AppendRequest {
                        batch_id: "b1".to_string(),
                        events: vec![
                            sample_event("e1", 1, 0, "a"),
                            sample_event("e2", 1, 1, "b"),
                            sample_event("e3", 1, 2, "c"),
                        ],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();
            }

            // Reopen and verify ordinals continue
            let storage2 = AppendLogRecorderStorage::open(cfg).unwrap();
            let resp = storage2
                .append_batch(AppendRequest {
                    batch_id: "b2".to_string(),
                    events: vec![sample_event("e4", 1, 3, "d")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();

            assert_eq!(resp.first_offset.ordinal, 3);
        });
    }

    #[cfg(unix)]
    #[test]
    fn reopen_uses_scanned_ordinal_when_state_ordinal_is_stale() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            {
                let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
                let _ = storage
                    .append_batch(AppendRequest {
                        batch_id: "b1".to_string(),
                        events: vec![sample_event("e1", 1, 0, "a"), sample_event("e2", 1, 1, "b")],
                        required_durability: DurabilityLevel::Fsync,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();
            }

            let state_file = AppendLogStateFile::open(&cfg.state_path).unwrap();
            let mut persisted = state_file.load().unwrap();
            let recovered_offset = persisted.next_offset;
            persisted.next_ordinal = 99;
            state_file.write(&persisted).unwrap();
            drop(state_file);

            let reopened = AppendLogRecorderStorage::open(cfg).unwrap();
            let resp = reopened
                .append_batch(AppendRequest {
                    batch_id: "b2".to_string(),
                    events: vec![sample_event("e3", 1, 2, "c")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();

            assert_eq!(resp.first_offset.byte_offset, recovered_offset);
            assert_eq!(resp.first_offset.ordinal, 2);
        });
    }

    #[cfg(unix)]
    #[test]
    fn reopen_drops_only_checkpoints_beyond_recovered_log_head() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());
            let keep_consumer = CheckpointConsumerId("keep".to_string());
            let drop_consumer = CheckpointConsumerId("drop".to_string());

            {
                let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
                let resp = storage
                    .append_batch(AppendRequest {
                        batch_id: "b1".to_string(),
                        events: vec![sample_event("e1", 1, 0, "a"), sample_event("e2", 1, 1, "b")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();

                storage
                    .commit_checkpoint(RecorderCheckpoint {
                        consumer: keep_consumer.clone(),
                        upto_offset: resp.first_offset,
                        schema_version: "v1".to_string(),
                        committed_at_ms: 10,
                    })
                    .await
                    .unwrap();
            }

            let actual_len = std::fs::metadata(&cfg.data_path).unwrap().len();
            let state_file = AppendLogStateFile::open(&cfg.state_path).unwrap();
            let mut persisted = state_file.load().unwrap();
            persisted.segment_id = 9;
            persisted.next_offset = actual_len + 32;
            persisted.next_ordinal = 3;
            persisted
                .checkpoints
                .get_mut(&keep_consumer.0)
                .unwrap()
                .upto_offset
                .segment_id = 9;
            persisted.checkpoints.insert(
                drop_consumer.0.clone(),
                RecorderCheckpoint {
                    consumer: drop_consumer.clone(),
                    upto_offset: RecorderOffset {
                        segment_id: 9,
                        byte_offset: actual_len + 16,
                        ordinal: 2,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 11,
                },
            );
            state_file.write(&persisted).unwrap();
            drop(state_file);

            let reopened = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
            let keep = reopened
                .read_checkpoint(&keep_consumer)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(keep.upto_offset.ordinal, 0);
            assert_eq!(keep.upto_offset.segment_id, 0);
            assert!(
                reopened
                    .read_checkpoint(&drop_consumer)
                    .await
                    .unwrap()
                    .is_none(),
                "checkpoint beyond recovered log head should be discarded"
            );

            let resp = reopened
                .append_batch(AppendRequest {
                    batch_id: "b2".to_string(),
                    events: vec![sample_event("e3", 1, 2, "c")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            assert_eq!(resp.first_offset.byte_offset, actual_len);
            assert_eq!(resp.first_offset.ordinal, 2);
            assert_eq!(resp.first_offset.segment_id, 0);
        });
    }

    // ── Error classification ─────────────────────────────────────────

    #[test]
    fn error_class_mapping() {
        let err = RecorderStorageError::QueueFull { capacity: 10 };
        assert_eq!(err.class(), RecorderStorageErrorClass::Overload);

        let err = RecorderStorageError::InvalidRequest {
            message: "bad".to_string(),
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);

        let err = RecorderStorageError::CheckpointRegression {
            consumer: "c".to_string(),
            current_ordinal: 5,
            attempted_ordinal: 3,
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);

        let err = RecorderStorageError::IdempotencyConflict {
            batch_id: "reused".to_string(),
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);

        let err = RecorderStorageError::CorruptRecord {
            offset: 100,
            reason: "bad crc".to_string(),
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::Corruption);

        let err = RecorderStorageError::CorruptCachedReceiptEncoding {
            batch_id: "corrupt".to_string(),
            reason: "invalid receipt JSON".to_string(),
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::Corruption);

        let err = RecorderStorageError::BackendSelection(RecorderBackendSelectionError {
            requested: RecorderBackendKind::FrankenSqlite,
        });
        assert_eq!(err.class(), RecorderStorageErrorClass::TerminalConfig);

        let err = RecorderStorageError::BackendUnavailable {
            backend: RecorderBackendKind::Rusqlite,
            message: "dependency is temporarily unavailable".to_string(),
        };
        assert_eq!(
            err.class(),
            RecorderStorageErrorClass::DependencyUnavailable
        );

        let err = RecorderStorageError::BackendIdentityMismatch {
            operation: "append_batch",
            expected_backend: RecorderBackendKind::Rusqlite,
            actual_backend: RecorderBackendKind::AppendLog,
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::Corruption);
    }

    #[test]
    fn blocking_failure_mapping_is_structured_and_classified() {
        use crate::runtime_async::SpawnBlockingWithCxError;

        let cases = [
            (
                SpawnBlockingWithCxError::CancelledBeforeSpawn {
                    kind: Some(crate::outcome::CancelKind::User),
                },
                RecorderBlockingFailure::CancelledBeforeStart {
                    kind: Some(crate::outcome::CancelKind::User),
                },
                RecorderStorageErrorClass::Retryable,
            ),
            (
                SpawnBlockingWithCxError::CancelledMidFlight {
                    kind: Some(crate::outcome::CancelKind::Deadline),
                },
                RecorderBlockingFailure::CancelledMidFlight {
                    kind: Some(crate::outcome::CancelKind::Deadline),
                },
                RecorderStorageErrorClass::Retryable,
            ),
            (
                SpawnBlockingWithCxError::RuntimeFailure,
                RecorderBlockingFailure::RuntimeFailure,
                RecorderStorageErrorClass::DependencyUnavailable,
            ),
            (
                SpawnBlockingWithCxError::CancellationWatcherTimerFailure,
                RecorderBlockingFailure::CancellationWatcherTimerFailure,
                RecorderStorageErrorClass::Retryable,
            ),
        ];

        for (source, expected_failure, expected_class) in cases {
            let error = recorder_blocking_error("flush", source);
            assert_eq!(error.class(), expected_class);
            let RecorderStorageError::BlockingOperation { operation, failure } = error else {
                panic!("blocking error mapping returned a non-blocking variant");
            };
            assert_eq!(operation, "flush");
            assert_eq!(failure, expected_failure);
            let json = serde_json::to_string(&failure).unwrap();
            assert_eq!(
                serde_json::from_str::<RecorderBlockingFailure>(&json).unwrap(),
                failure
            );
        }
    }

    #[test]
    fn owned_result_delivery_gate_rejects_success_for_cancelled_caller() {
        let cx = crate::cx::for_testing();
        cx.cancel_with(
            crate::outcome::CancelKind::User,
            Some("secret post-admission cancellation reason"),
        );

        for operation in ["append_batch", "commit_checkpoint", "flush"] {
            let error = deliver_owned_blocking_result(operation, &cx, Ok(7_u8))
                .expect_err("cancelled caller must not receive settled success");
            let display = error.to_string();
            assert!(matches!(
                error,
                RecorderStorageError::BlockingOperation {
                    operation: actual_operation,
                    failure: RecorderBlockingFailure::CancelledMidFlight {
                        kind: Some(crate::outcome::CancelKind::User)
                    }
                } if actual_operation == operation
            ));
            assert!(
                !display.contains("secret post-admission cancellation reason"),
                "delivery gate leaked its caller-provided cancellation reason"
            );
        }

        let storage_error = deliver_owned_blocking_result::<u8>(
            "append_batch",
            &cx,
            Err(RecorderStorageError::InvalidRequest {
                message: "specific storage failure".to_string(),
            }),
        )
        .expect_err("specific storage failure must remain non-success");
        assert!(matches!(
            storage_error,
            RecorderStorageError::InvalidRequest { message }
                if message == "specific storage failure"
        ));
    }

    // ── Backend kind ─────────────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn backend_kind_is_append_log() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            assert_eq!(storage.backend_kind(), RecorderBackendKind::AppendLog);
        });
    }

    // ── Serde roundtrips ─────────────────────────────────────────────

    #[test]
    fn recorder_offset_serde_roundtrip() {
        let offset = RecorderOffset {
            segment_id: 1,
            byte_offset: 1024,
            ordinal: 42,
        };
        let json = serde_json::to_string(&offset).unwrap();
        let back: RecorderOffset = serde_json::from_str(&json).unwrap();
        assert_eq!(back, offset);
    }

    #[test]
    fn health_serde_roundtrip() {
        let health = RecorderStorageHealth {
            backend: RecorderBackendKind::AppendLog,
            degraded: false,
            queue_depth: 2,
            queue_capacity: 16,
            latest_offset: Some(RecorderOffset {
                segment_id: 0,
                byte_offset: 512,
                ordinal: 10,
            }),
            last_error: None,
        };
        let json = serde_json::to_string(&health).unwrap();
        let back: RecorderStorageHealth = serde_json::from_str(&json).unwrap();
        assert_eq!(back, health);
    }

    #[test]
    fn lag_metrics_serde_roundtrip() {
        let lag = RecorderStorageLag {
            latest_offset: Some(RecorderOffset {
                segment_id: 0,
                byte_offset: 1000,
                ordinal: 50,
            }),
            consumers: vec![RecorderConsumerLag {
                consumer: CheckpointConsumerId("idx".to_string()),
                offsets_behind: 5,
            }],
        };
        let json = serde_json::to_string(&lag).unwrap();
        let back: RecorderStorageLag = serde_json::from_str(&json).unwrap();
        assert_eq!(back, lag);
    }

    #[test]
    fn flush_stats_serde_roundtrip() {
        let stats = FlushStats {
            backend: RecorderBackendKind::Rusqlite,
            flushed_at_ms: 123456,
            latest_offset: None,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let back: FlushStats = serde_json::from_str(&json).unwrap();
        assert_eq!(back, stats);
    }

    // ── Multi-batch ordering ─────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn multi_batch_accepted_count_correct() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![
                        sample_event("e1", 1, 0, "a"),
                        sample_event("e2", 1, 1, "b"),
                        sample_event("e3", 1, 2, "c"),
                        sample_event("e4", 1, 3, "d"),
                    ],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            assert_eq!(resp.accepted_count, 4);
            assert_eq!(resp.first_offset.ordinal, 0);
            assert_eq!(resp.last_offset.ordinal, 3);
        });
    }

    // ── Open with empty data file ────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn open_with_empty_data_file() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            // Create empty data file
            std::fs::create_dir_all(cfg.data_path.parent().unwrap()).unwrap();
            std::fs::write(&cfg.data_path, []).unwrap();

            let storage = AppendLogRecorderStorage::open(cfg).unwrap();
            let h = storage.health().await;
            assert!(h.latest_offset.is_none());
        });
    }

    // ── Lag with no consumers ────────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn lag_with_no_consumers() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let lag = storage.lag_metrics().await.unwrap();
            assert!(lag.consumers.is_empty());
            assert!(lag.latest_offset.is_some());
        });
    }

    // -----------------------------------------------------------------------
    // Batch — RubyBeaver wa-1u90p.7.1
    // -----------------------------------------------------------------------

    #[test]
    fn backend_kind_serde_roundtrip_all_variants() {
        for backend in RecorderBackendKind::ALL {
            let json = serde_json::to_string(&backend).unwrap();
            let back: RecorderBackendKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, backend);
        }
        assert_eq!(
            serde_json::to_string(&RecorderBackendKind::AppendLog).unwrap(),
            "\"append_log\""
        );
        assert_eq!(
            serde_json::to_string(&RecorderBackendKind::Rusqlite).unwrap(),
            "\"rusqlite\""
        );
        assert_eq!(
            serde_json::to_string(&RecorderBackendKind::FrankenSqlite).unwrap(),
            "\"frankensqlite\""
        );
    }

    #[test]
    fn durability_level_serde_roundtrip_all_variants() {
        for level in [
            DurabilityLevel::Enqueued,
            DurabilityLevel::Appended,
            DurabilityLevel::Fsync,
        ] {
            let json = serde_json::to_string(&level).unwrap();
            let back: DurabilityLevel = serde_json::from_str(&json).unwrap();
            assert_eq!(back, level);
        }
        // Verify snake_case rename
        assert!(
            serde_json::to_string(&DurabilityLevel::Enqueued)
                .unwrap()
                .contains("enqueued")
        );
        assert!(
            serde_json::to_string(&DurabilityLevel::Appended)
                .unwrap()
                .contains("appended")
        );
        assert!(
            serde_json::to_string(&DurabilityLevel::Fsync)
                .unwrap()
                .contains("fsync")
        );
    }

    #[test]
    fn flush_mode_serde_roundtrip_both_variants() {
        for mode in [FlushMode::Buffered, FlushMode::Durable] {
            let json = serde_json::to_string(&mode).unwrap();
            let back: FlushMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
        }
        assert!(
            serde_json::to_string(&FlushMode::Buffered)
                .unwrap()
                .contains("buffered")
        );
        assert!(
            serde_json::to_string(&FlushMode::Durable)
                .unwrap()
                .contains("durable")
        );
    }

    #[test]
    fn checkpoint_commit_outcome_serde_roundtrip() {
        for outcome in [
            CheckpointCommitOutcome::Advanced,
            CheckpointCommitOutcome::NoopAlreadyAdvanced,
            CheckpointCommitOutcome::RejectedOutOfOrder,
        ] {
            let json = serde_json::to_string(&outcome).unwrap();
            let back: CheckpointCommitOutcome = serde_json::from_str(&json).unwrap();
            assert_eq!(back, outcome);
        }
    }

    #[test]
    fn error_class_serde_roundtrip_all_variants() {
        for class in [
            RecorderStorageErrorClass::Retryable,
            RecorderStorageErrorClass::Overload,
            RecorderStorageErrorClass::TerminalConfig,
            RecorderStorageErrorClass::TerminalData,
            RecorderStorageErrorClass::Corruption,
            RecorderStorageErrorClass::DependencyUnavailable,
        ] {
            let json = serde_json::to_string(&class).unwrap();
            let back: RecorderStorageErrorClass = serde_json::from_str(&json).unwrap();
            assert_eq!(back, class);
        }
    }

    #[test]
    fn checkpoint_consumer_id_serde_roundtrip() {
        let id = CheckpointConsumerId("my-consumer-v2".to_string());
        let json = serde_json::to_string(&id).unwrap();
        let back: CheckpointConsumerId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, id);
    }

    #[test]
    fn recorder_checkpoint_serde_roundtrip() {
        let cp = RecorderCheckpoint {
            consumer: CheckpointConsumerId("indexer".to_string()),
            upto_offset: RecorderOffset {
                segment_id: 3,
                byte_offset: 8192,
                ordinal: 100,
            },
            schema_version: "ft.recorder.event.v1".to_string(),
            committed_at_ms: 1_700_000_000_000,
        };
        let json = serde_json::to_string(&cp).unwrap();
        let back: RecorderCheckpoint = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cp);
    }

    #[test]
    fn append_response_serde_roundtrip() {
        let resp = AppendResponse {
            backend: RecorderBackendKind::AppendLog,
            accepted_count: 3,
            first_offset: RecorderOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 0,
            },
            last_offset: RecorderOffset {
                segment_id: 0,
                byte_offset: 512,
                ordinal: 2,
            },
            committed_durability: DurabilityLevel::Appended,
            committed_at_ms: 1_700_000_000_000,
            was_idempotent_replay: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: AppendResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, resp);

        let mut legacy = serde_json::to_value(&resp).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("was_idempotent_replay");
        let legacy_back: AppendResponse = serde_json::from_value(legacy).unwrap();
        assert!(!legacy_back.was_idempotent_replay);
    }

    #[test]
    fn error_display_formatting() {
        let err = RecorderStorageError::QueueFull { capacity: 128 };
        let msg = format!("{}", err);
        assert!(msg.contains("128"), "expected capacity in message: {}", msg);

        let err = RecorderStorageError::InvalidRequest {
            message: "bad batch".to_string(),
        };
        let msg = format!("{}", err);
        assert!(
            msg.contains("bad batch"),
            "expected detail in message: {}",
            msg
        );

        let err = RecorderStorageError::CheckpointRegression {
            consumer: "idx".to_string(),
            current_ordinal: 10,
            attempted_ordinal: 5,
        };
        let msg = format!("{}", err);
        assert!(msg.contains("idx"), "expected consumer in message: {}", msg);
        assert!(
            msg.contains("10"),
            "expected current ordinal in message: {}",
            msg
        );
        assert!(
            msg.contains("5"),
            "expected attempted ordinal in message: {}",
            msg
        );

        let err = RecorderStorageError::CorruptRecord {
            offset: 42,
            reason: "truncated".to_string(),
        };
        let msg = format!("{}", err);
        assert!(msg.contains("42"), "expected offset in message: {}", msg);
        assert!(
            msg.contains("truncated"),
            "expected reason in message: {}",
            msg
        );
    }

    #[test]
    fn io_error_class_is_retryable() {
        let io_err = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe broken");
        let err = RecorderStorageError::Io(io_err);
        assert_eq!(err.class(), RecorderStorageErrorClass::Retryable);
    }

    #[test]
    fn json_error_class_is_terminal_data() {
        let json_err: serde_json::Error =
            serde_json::from_str::<RecorderOffset>("bad json").unwrap_err();
        let err = RecorderStorageError::Json(json_err);
        assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);
    }

    #[test]
    fn default_config_values() {
        let cfg = AppendLogStorageConfig::default();
        assert_eq!(cfg.queue_capacity, 1024);
        assert_eq!(cfg.max_batch_events, 256);
        assert_eq!(cfg.max_batch_bytes, 256 * 1024);
        assert_eq!(cfg.max_idempotency_entries, 4096);
        assert!(cfg.data_path.to_str().unwrap().contains("events.log"));
        assert!(cfg.state_path.to_str().unwrap().contains("state.json"));
    }

    #[cfg(unix)]
    #[test]
    fn multiple_consumers_checkpoint_advance() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            // Commit checkpoints for three consumers
            for (name, ordinal) in [("alpha", 2u64), ("beta", 5), ("gamma", 10)] {
                let outcome = storage
                    .commit_checkpoint(RecorderCheckpoint {
                        consumer: CheckpointConsumerId(name.to_string()),
                        upto_offset: RecorderOffset {
                            segment_id: 0,
                            byte_offset: 0,
                            ordinal,
                        },
                        schema_version: "v1".to_string(),
                        committed_at_ms: 100,
                    })
                    .await
                    .unwrap();
                assert_eq!(outcome, CheckpointCommitOutcome::Advanced);
            }

            // Advance beta from 5 to 8
            let outcome = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("beta".to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 8,
                    },
                    schema_version: "v1".to_string(),
                    committed_at_ms: 200,
                })
                .await
                .unwrap();
            assert_eq!(outcome, CheckpointCommitOutcome::Advanced);

            // Read back and verify
            let beta = storage
                .read_checkpoint(&CheckpointConsumerId("beta".to_string()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(beta.upto_offset.ordinal, 8);

            let alpha = storage
                .read_checkpoint(&CheckpointConsumerId("alpha".to_string()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(alpha.upto_offset.ordinal, 2);
        });
    }

    #[cfg(unix)]
    #[test]
    fn lag_metrics_empty_store() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let lag = storage.lag_metrics().await.unwrap();
            assert!(lag.latest_offset.is_none());
            assert!(lag.consumers.is_empty());
        });
    }

    #[cfg(unix)]
    #[test]
    fn flush_empty_store() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let stats = storage.flush(FlushMode::Buffered).await.unwrap();
            assert_eq!(stats.backend, RecorderBackendKind::AppendLog);
            assert!(stats.latest_offset.is_none());

            let stats_dur = storage.flush(FlushMode::Durable).await.unwrap();
            assert!(stats_dur.latest_offset.is_none());
        });
    }

    #[cfg(unix)]
    #[test]
    fn single_event_accepted_count_is_one() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "only-one")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            assert_eq!(resp.accepted_count, 1);
            assert_eq!(resp.first_offset, resp.last_offset);
        });
    }

    #[cfg(unix)]
    #[test]
    fn byte_offset_monotonicity_across_batches() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let mut offsets = Vec::new();
            for i in 0..5u64 {
                let resp = storage
                    .append_batch(AppendRequest {
                        batch_id: format!("b{}", i),
                        events: vec![sample_event(&format!("e{}", i), 1, i, "payload")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: i,
                    })
                    .await
                    .unwrap();
                offsets.push(resp.first_offset.byte_offset);
            }

            // Byte offsets must be strictly increasing
            for window in offsets.windows(2) {
                assert!(
                    window[1] > window[0],
                    "byte offsets not strictly increasing: {} <= {}",
                    window[1],
                    window[0]
                );
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn reopen_preserves_checkpoints_across_restart() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            {
                let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
                // Write some data
                let _ = storage
                    .append_batch(AppendRequest {
                        batch_id: "b1".to_string(),
                        events: vec![sample_event("e1", 1, 0, "data")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();
                // Commit a checkpoint
                let _ = storage
                    .commit_checkpoint(RecorderCheckpoint {
                        consumer: CheckpointConsumerId("persist-test".to_string()),
                        upto_offset: RecorderOffset {
                            segment_id: 0,
                            byte_offset: 0,
                            ordinal: 0,
                        },
                        schema_version: "v1".to_string(),
                        committed_at_ms: 500,
                    })
                    .await
                    .unwrap();
            }

            // Reopen and verify checkpoint is still there
            let storage2 = AppendLogRecorderStorage::open(cfg).unwrap();
            let cp = storage2
                .read_checkpoint(&CheckpointConsumerId("persist-test".to_string()))
                .await
                .unwrap();
            assert!(cp.is_some());
            let cp = cp.unwrap();
            assert_eq!(cp.upto_offset.ordinal, 0);
            assert_eq!(cp.schema_version, "v1");
            assert_eq!(cp.committed_at_ms, 500);
        });
    }

    #[cfg(unix)]
    #[test]
    fn health_with_latest_offset_after_multi_event_batch() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![
                        sample_event("e1", 1, 0, "a"),
                        sample_event("e2", 1, 1, "b"),
                        sample_event("e3", 1, 2, "c"),
                    ],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let h = storage.health().await;
            let latest = h.latest_offset.unwrap();
            // latest_offset reflects the last written ordinal
            assert_eq!(latest.ordinal, 2);
            assert!(!h.degraded);
            assert_eq!(h.queue_depth, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn appended_durability_defers_state_publication_and_recovers_from_log() {
        // Appended durability defers state publication to checkpoint/flush.
        // This test checkpoints an existing initial event, asserts that subsequent
        // Appended batches do not rewrite state.json, and verifies that reopen
        // recovers exact full event payloads from events.log while preserving
        // existing checkpoints.
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());
            let state_path = cfg.state_path.clone();
            let data_path = cfg.data_path.clone();
            let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();

            // 1. Append an existing initial event with Fsync durability
            let initial_event = sample_event("e0", 1, 0, "initial-event");
            let initial_resp = storage
                .append_batch(AppendRequest {
                    batch_id: "initial-batch".to_string(),
                    events: vec![initial_event.clone()],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 50,
                })
                .await
                .unwrap();
            assert_eq!(initial_resp.first_offset.ordinal, 0);

            // 2. Commit a durable checkpoint referencing the existing initial event
            let cp_consumer = CheckpointConsumerId("worker-1".to_string());
            let initial_cp = RecorderCheckpoint {
                consumer: cp_consumer.clone(),
                upto_offset: initial_resp.last_offset.clone(),
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: 100,
            };
            let outcome = storage.commit_checkpoint(initial_cp.clone()).await.unwrap();
            assert_eq!(outcome, CheckpointCommitOutcome::Advanced);

            // Verify state file exists and capture its exact contents before Appended batch
            assert!(state_path.exists());
            let state_before = std::fs::read(&state_path).unwrap();
            let state_before_json: serde_json::Value =
                serde_json::from_slice(&state_before).unwrap();
            assert_eq!(state_before_json["next_ordinal"], 1);

            // 3. Append further events with DurabilityLevel::Appended
            let further_events = vec![
                sample_event("e1", 1, 1, "further-record-1"),
                sample_event("e2", 1, 2, "further-record-2"),
            ];
            let batch = storage
                .append_batch(AppendRequest {
                    batch_id: "appended-batch-1".to_string(),
                    events: further_events.clone(),
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 200,
                })
                .await
                .unwrap();

            assert_eq!(batch.accepted_count, 2);
            assert_eq!(batch.committed_durability, DurabilityLevel::Appended);
            assert_eq!(batch.first_offset.ordinal, 1);
            assert_eq!(batch.last_offset.ordinal, 2);

            // State file on disk must NOT have been rewritten by Appended durability
            let state_after = std::fs::read(&state_path).unwrap();
            assert_eq!(
                state_after, state_before,
                "Appended durability must defer state publication and not rewrite state.json"
            );

            // 4. Drop storage without calling flush() to simulate restart without explicit state flush
            drop(storage);

            // 5. Reopen storage: must scan events.log, recover next_offset and next_ordinal,
            // and preserve the existing checkpoint from the stale state file.
            let reopened = AppendLogRecorderStorage::open(cfg).unwrap();
            let health = reopened.health().await;
            assert!(!health.degraded);
            let latest = health
                .latest_offset
                .expect("reopened storage must have latest_offset");
            assert_eq!(latest.ordinal, 2);
            assert_eq!(latest.byte_offset, batch.last_offset.byte_offset);

            // Existing checkpoint must be preserved
            let recovered_cp = reopened
                .read_checkpoint(&cp_consumer)
                .await
                .unwrap()
                .expect("existing checkpoint must be preserved across reopen");
            assert_eq!(recovered_cp, initial_cp);

            // 6. Decode all records from events.log and verify full events payload equality
            let data_bytes = std::fs::read(&data_path).unwrap();
            let mut remaining = data_bytes.as_slice();
            let mut recovered_events = Vec::new();
            while !remaining.is_empty() {
                assert!(remaining.len() >= 4, "incomplete frame length");
                let len = u32::from_le_bytes(remaining[..4].try_into().unwrap()) as usize;
                remaining = &remaining[4..];
                assert!(remaining.len() >= len, "incomplete frame payload");
                let event: RecorderEvent = serde_json::from_slice(&remaining[..len]).unwrap();
                recovered_events.push(event);
                remaining = &remaining[len..];
            }
            let mut expected_events = vec![initial_event];
            expected_events.extend(further_events);
            assert_eq!(recovered_events, expected_events);

            // 7. Appending another batch after reopen must continue monotonically
            let next_event = sample_event("e3", 1, 3, "third-record");
            let next_batch = reopened
                .append_batch(AppendRequest {
                    batch_id: "appended-batch-2".to_string(),
                    events: vec![next_event],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 300,
                })
                .await
                .unwrap();
            assert_eq!(next_batch.first_offset.ordinal, 3);
        });
    }

    #[cfg(unix)]
    #[test]
    fn response_backend_always_append_log() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            for i in 0..3u64 {
                let resp = storage
                    .append_batch(AppendRequest {
                        batch_id: format!("b{}", i),
                        events: vec![sample_event(&format!("e{}", i), 1, i, "data")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: i,
                    })
                    .await
                    .unwrap();
                assert_eq!(resp.backend, RecorderBackendKind::AppendLog);
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn committed_at_ms_is_nonzero() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            assert!(
                resp.committed_at_ms > 0,
                "committed_at_ms should be a valid epoch timestamp"
            );
        });
    }

    #[test]
    fn health_with_last_error_is_degraded() {
        // Construct a RecorderStorageHealth with last_error set, verify degraded semantics
        let h = RecorderStorageHealth {
            backend: RecorderBackendKind::AppendLog,
            degraded: true,
            queue_depth: 0,
            queue_capacity: 128,
            latest_offset: None,
            last_error: Some("disk full".to_string()),
        };
        assert!(h.degraded);
        assert_eq!(h.last_error.as_deref(), Some("disk full"));

        let h2 = RecorderStorageHealth {
            backend: RecorderBackendKind::AppendLog,
            degraded: false,
            queue_depth: 0,
            queue_capacity: 128,
            latest_offset: None,
            last_error: None,
        };
        assert!(!h2.degraded);
        assert!(h2.last_error.is_none());
    }

    #[test]
    fn health_serde_roundtrip_with_error() {
        let health = RecorderStorageHealth {
            backend: RecorderBackendKind::AppendLog,
            degraded: true,
            queue_depth: 5,
            queue_capacity: 128,
            latest_offset: Some(RecorderOffset {
                segment_id: 1,
                byte_offset: 4096,
                ordinal: 20,
            }),
            last_error: Some("disk full".to_string()),
        };
        let json = serde_json::to_string(&health).unwrap();
        let back: RecorderStorageHealth = serde_json::from_str(&json).unwrap();
        assert_eq!(back, health);
        assert!(back.degraded);
        assert_eq!(back.last_error.as_deref(), Some("disk full"));
    }

    #[test]
    fn consumer_lag_serde_roundtrip() {
        let lag = RecorderConsumerLag {
            consumer: CheckpointConsumerId("search-indexer".to_string()),
            offsets_behind: 42,
        };
        let json = serde_json::to_string(&lag).unwrap();
        let back: RecorderConsumerLag = serde_json::from_str(&json).unwrap();
        assert_eq!(back, lag);
    }

    #[cfg(unix)]
    #[test]
    fn torn_tail_with_only_length_prefix_no_payload() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            // Write just a 4-byte length prefix with no payload following
            std::fs::create_dir_all(cfg.data_path.parent().unwrap()).unwrap();
            {
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&cfg.data_path)
                    .unwrap();
                // Write length prefix claiming 100 bytes, but provide nothing
                file.write_all(&(100u32).to_le_bytes()).unwrap();
                file.flush().unwrap();
            }

            // Open should truncate the torn tail (incomplete record)
            let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
            let recovered_len = std::fs::metadata(&cfg.data_path).unwrap().len();
            assert_eq!(recovered_len, 0, "torn partial record should be truncated");

            // Should be able to append starting at ordinal 0
            let resp = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "fresh")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            assert_eq!(resp.first_offset.ordinal, 0);
            assert_eq!(resp.first_offset.byte_offset, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn segment_id_preserved_across_reopen() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let cfg = test_config(dir.path());

            {
                let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
                let resp = storage
                    .append_batch(AppendRequest {
                        batch_id: "b1".to_string(),
                        events: vec![sample_event("e1", 1, 0, "seg-test")],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: 1,
                    })
                    .await
                    .unwrap();
                // Default segment_id is 0
                assert_eq!(resp.first_offset.segment_id, 0);
            }

            // Reopen: segment_id from persisted state
            let storage2 = AppendLogRecorderStorage::open(cfg).unwrap();
            let resp2 = storage2
                .append_batch(AppendRequest {
                    batch_id: "b2".to_string(),
                    events: vec![sample_event("e2", 1, 1, "seg-test-2")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            assert_eq!(resp2.first_offset.segment_id, 0);
        });
    }

    #[cfg(unix)]
    #[test]
    fn flush_updates_flushed_at_ms() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();

            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Enqueued,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let stats = storage.flush(FlushMode::Buffered).await.unwrap();
            assert!(
                stats.flushed_at_ms > 0,
                "flushed_at_ms should be a valid epoch timestamp"
            );

            let stats2 = storage.flush(FlushMode::Durable).await.unwrap();
            assert!(
                stats2.flushed_at_ms >= stats.flushed_at_ms,
                "subsequent flush timestamp should be >= previous"
            );
        });
    }

    // ── DarkBadger wa-1u90p.7.1 ──────────────────────────────────────

    #[cfg(unix)]
    #[test]
    fn whitespace_only_batch_id_rejected() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let err = storage
                .append_batch(AppendRequest {
                    batch_id: "   \t  ".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, RecorderStorageError::InvalidRequest { .. }),
                "whitespace-only batch_id should be rejected"
            );
            assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);
        });
    }

    #[test]
    fn corrupt_record_error_class_is_corruption() {
        let err = RecorderStorageError::CorruptRecord {
            offset: 1024,
            reason: "bad CRC".to_string(),
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::Corruption);
        let msg = format!("{err}");
        assert!(msg.contains("1024"), "display should contain offset");
        assert!(msg.contains("bad CRC"), "display should contain reason");
    }

    #[test]
    fn queue_full_error_class_is_overload() {
        let err = RecorderStorageError::QueueFull { capacity: 64 };
        assert_eq!(err.class(), RecorderStorageErrorClass::Overload);
        let msg = format!("{err}");
        assert!(msg.contains("64"), "display should contain capacity");
    }

    #[test]
    fn checkpoint_regression_error_display() {
        let err = RecorderStorageError::CheckpointRegression {
            consumer: "indexer".to_string(),
            current_ordinal: 100,
            attempted_ordinal: 50,
        };
        assert_eq!(err.class(), RecorderStorageErrorClass::TerminalData);
        let msg = format!("{err}");
        assert!(msg.contains("indexer"));
        assert!(msg.contains("100"));
        assert!(msg.contains("50"));
    }

    #[test]
    fn default_config_has_expected_paths_and_limits() {
        let cfg = AppendLogStorageConfig::default();
        assert!(cfg.data_path.to_str().unwrap().contains("events.log"));
        assert!(cfg.state_path.to_str().unwrap().contains("state.json"));
        assert_eq!(cfg.queue_capacity, 1024);
        assert_eq!(cfg.max_batch_events, 256);
        assert_eq!(cfg.max_batch_bytes, 256 * 1024);
        assert_eq!(cfg.max_idempotency_entries, 4096);
        cfg.validate().expect("default config should be valid");
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_noop_when_same_ordinal() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            let checkpoint = RecorderCheckpoint {
                consumer: CheckpointConsumerId("c1".to_string()),
                upto_offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                },
                schema_version: "v1".to_string(),
                committed_at_ms: 100,
            };
            let outcome = storage.commit_checkpoint(checkpoint.clone()).await.unwrap();
            assert_eq!(outcome, CheckpointCommitOutcome::Advanced);

            // Same ordinal → noop
            let outcome2 = storage.commit_checkpoint(checkpoint).await.unwrap();
            assert_eq!(outcome2, CheckpointCommitOutcome::NoopAlreadyAdvanced);
        });
    }

    #[cfg(unix)]
    #[test]
    fn lag_consumers_sorted_alphabetically() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let _ = storage
                .append_batch(AppendRequest {
                    batch_id: "b1".to_string(),
                    events: vec![sample_event("e1", 1, 0, "data")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();

            // Commit checkpoints for consumers in non-alphabetical order
            for name in &["zebra", "alpha", "middle"] {
                storage
                    .commit_checkpoint(RecorderCheckpoint {
                        consumer: CheckpointConsumerId(name.to_string()),
                        upto_offset: RecorderOffset {
                            segment_id: 0,
                            byte_offset: 0,
                            ordinal: 0,
                        },
                        schema_version: "v1".to_string(),
                        committed_at_ms: 100,
                    })
                    .await
                    .unwrap();
            }

            let lag = storage.lag_metrics().await.unwrap();
            let names: Vec<&str> = lag
                .consumers
                .iter()
                .map(|c| c.consumer.0.as_str())
                .collect();
            assert_eq!(names, vec!["alpha", "middle", "zebra"]);
        });
    }

    #[test]
    fn recorder_offset_clone_eq() {
        let offset = RecorderOffset {
            segment_id: 3,
            byte_offset: 1024,
            ordinal: 42,
        };
        let cloned = offset.clone();
        assert_eq!(offset, cloned);
    }

    #[test]
    fn error_class_serde_all_variants() {
        let variants = [
            RecorderStorageErrorClass::Retryable,
            RecorderStorageErrorClass::Overload,
            RecorderStorageErrorClass::TerminalConfig,
            RecorderStorageErrorClass::TerminalData,
            RecorderStorageErrorClass::Corruption,
            RecorderStorageErrorClass::DependencyUnavailable,
        ];
        for v in &variants {
            let json = serde_json::to_string(v).unwrap();
            let back: RecorderStorageErrorClass = serde_json::from_str(&json).unwrap();
            assert_eq!(*v, back);
        }
    }

    #[test]
    fn checkpoint_commit_outcome_serde_all_variants() {
        let variants = [
            CheckpointCommitOutcome::Advanced,
            CheckpointCommitOutcome::NoopAlreadyAdvanced,
            CheckpointCommitOutcome::RejectedOutOfOrder,
        ];
        for v in &variants {
            let json = serde_json::to_string(v).unwrap();
            let back: CheckpointCommitOutcome = serde_json::from_str(&json).unwrap();
            assert_eq!(*v, back);
        }
    }

    #[cfg(unix)]
    #[test]
    fn health_queue_depth_reflects_zero_when_idle() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let storage = AppendLogRecorderStorage::open(test_config(dir.path())).unwrap();
            let health = storage.health().await;
            assert_eq!(health.queue_depth, 0);
            assert!(!health.degraded);
            assert!(health.last_error.is_none());
            assert!(health.latest_offset.is_none());
        });
    }

    #[test]
    fn recorder_storage_lag_serde_roundtrip() {
        let lag = RecorderStorageLag {
            latest_offset: Some(RecorderOffset {
                segment_id: 0,
                byte_offset: 500,
                ordinal: 10,
            }),
            consumers: vec![
                RecorderConsumerLag {
                    consumer: CheckpointConsumerId("a".to_string()),
                    offsets_behind: 3,
                },
                RecorderConsumerLag {
                    consumer: CheckpointConsumerId("b".to_string()),
                    offsets_behind: 7,
                },
            ],
        };
        let json = serde_json::to_string(&lag).unwrap();
        let back: RecorderStorageLag = serde_json::from_str(&json).unwrap();
        assert_eq!(back.consumers.len(), 2);
        assert_eq!(back.consumers[0].offsets_behind, 3);
        assert_eq!(back.consumers[1].offsets_behind, 7);
        assert_eq!(back.latest_offset.unwrap().ordinal, 10);
    }

    // =========================================================================
    // RecorderEventReader / RecorderEventCursor / CursorRecord trait tests
    // =========================================================================

    #[test]
    fn cursor_record_clone_and_debug() {
        let record = CursorRecord {
            event: sample_event("cr-1", 1, 0, "test"),
            offset: RecorderOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 0,
            },
        };
        let cloned = record.clone();
        assert_eq!(cloned.event.event_id, "cr-1");
        assert_eq!(cloned.offset.ordinal, 0);
        let dbg = format!("{:?}", record);
        assert!(dbg.contains("CursorRecord"));
    }

    #[test]
    fn event_cursor_error_display_io() {
        let err = EventCursorError::Io("disk full".to_string());
        let msg = err.to_string();
        assert!(msg.contains("disk full"));
        assert!(msg.contains("I/O"));
    }

    #[test]
    fn event_cursor_error_display_corrupt() {
        let err = EventCursorError::Corrupt {
            offset: RecorderOffset {
                segment_id: 0,
                byte_offset: 42,
                ordinal: 7,
            },
            reason: "bad CRC".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("42"));
        assert!(msg.contains("bad CRC"));
    }

    #[test]
    fn event_cursor_error_display_unavailable() {
        let err = EventCursorError::Unavailable("shutting down".to_string());
        let msg = err.to_string();
        assert!(msg.contains("shutting down"));
        assert!(msg.contains("unavailable"));
    }

    #[test]
    fn event_cursor_error_is_std_error() {
        let err = EventCursorError::Io("test".to_string());
        let _: &dyn std::error::Error = &err;
    }

    /// Mock event reader for testing the trait ergonomics.
    struct MockEventReader {
        records: Vec<CursorRecord>,
    }

    impl RecorderEventReader for MockEventReader {
        fn open_cursor(
            &self,
            from: RecorderOffset,
        ) -> std::result::Result<Box<dyn RecorderEventCursor>, EventCursorError> {
            let start = from.ordinal as usize;
            let remaining: Vec<_> = self
                .records
                .iter()
                .filter(|r| r.offset.ordinal >= start as u64)
                .cloned()
                .collect();
            Ok(Box::new(MockCursor {
                records: remaining,
                pos: 0,
            }))
        }

        fn head_offset(&self) -> std::result::Result<RecorderOffset, EventCursorError> {
            Ok(self
                .records
                .last()
                .map(|r| RecorderOffset {
                    segment_id: 0,
                    byte_offset: r.offset.byte_offset + 1,
                    ordinal: r.offset.ordinal + 1,
                })
                .unwrap_or(RecorderOffset {
                    segment_id: 0,
                    byte_offset: 0,
                    ordinal: 0,
                }))
        }
    }

    struct MockCursor {
        records: Vec<CursorRecord>,
        pos: usize,
    }

    impl RecorderEventCursor for MockCursor {
        fn next_batch(
            &mut self,
            max: usize,
        ) -> std::result::Result<Vec<CursorRecord>, EventCursorError> {
            let end = (self.pos + max).min(self.records.len());
            let batch = self.records[self.pos..end].to_vec();
            self.pos = end;
            Ok(batch)
        }

        fn current_offset(&self) -> RecorderOffset {
            if self.pos < self.records.len() {
                self.records[self.pos].offset.clone()
            } else {
                self.records
                    .last()
                    .map(|r| RecorderOffset {
                        segment_id: 0,
                        byte_offset: r.offset.byte_offset + 1,
                        ordinal: r.offset.ordinal + 1,
                    })
                    .unwrap_or(RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    })
            }
        }
    }

    #[test]
    fn mock_event_reader_open_cursor_from_start() {
        let records: Vec<CursorRecord> = (0..3)
            .map(|i| CursorRecord {
                event: sample_event(&format!("mock-{i}"), 1, i, "x"),
                offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: i * 100,
                    ordinal: i,
                },
            })
            .collect();
        let reader = MockEventReader { records };

        let mut cursor = reader.open_cursor_from_start().unwrap();
        let batch = cursor.next_batch(10).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].event.event_id, "mock-0");
    }

    #[test]
    fn mock_event_reader_open_cursor_at_offset() {
        let records: Vec<CursorRecord> = (0..5)
            .map(|i| CursorRecord {
                event: sample_event(&format!("mock-{i}"), 1, i, "x"),
                offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: i * 100,
                    ordinal: i,
                },
            })
            .collect();
        let reader = MockEventReader { records };

        let mut cursor = reader
            .open_cursor(RecorderOffset {
                segment_id: 0,
                byte_offset: 200,
                ordinal: 2,
            })
            .unwrap();
        let batch = cursor.next_batch(10).unwrap();
        assert_eq!(batch.len(), 3); // records 2, 3, 4
        assert_eq!(batch[0].event.event_id, "mock-2");
    }

    #[test]
    fn mock_cursor_batch_limits() {
        let records: Vec<CursorRecord> = (0..5)
            .map(|i| CursorRecord {
                event: sample_event(&format!("mock-{i}"), 1, i, "x"),
                offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: i * 100,
                    ordinal: i,
                },
            })
            .collect();
        let reader = MockEventReader { records };
        let mut cursor = reader.open_cursor_from_start().unwrap();

        let b1 = cursor.next_batch(2).unwrap();
        assert_eq!(b1.len(), 2);

        let b2 = cursor.next_batch(2).unwrap();
        assert_eq!(b2.len(), 2);

        let b3 = cursor.next_batch(2).unwrap();
        assert_eq!(b3.len(), 1);

        let b4 = cursor.next_batch(2).unwrap();
        assert!(b4.is_empty());
    }

    #[test]
    fn mock_cursor_offset_advances() {
        let records: Vec<CursorRecord> = (0..3)
            .map(|i| CursorRecord {
                event: sample_event(&format!("mock-{i}"), 1, i, "x"),
                offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: i * 100,
                    ordinal: i,
                },
            })
            .collect();
        let reader = MockEventReader { records };
        let mut cursor = reader.open_cursor_from_start().unwrap();

        assert_eq!(cursor.current_offset().ordinal, 0);
        let _ = cursor.next_batch(2).unwrap();
        assert_eq!(cursor.current_offset().ordinal, 2);
        let _ = cursor.next_batch(10).unwrap();
        assert_eq!(cursor.current_offset().ordinal, 3);
    }

    #[test]
    fn mock_head_offset_empty_reader() {
        let reader = MockEventReader { records: vec![] };
        let head = reader.head_offset().unwrap();
        assert_eq!(head.ordinal, 0);
        assert_eq!(head.byte_offset, 0);
    }

    #[test]
    fn mock_head_offset_with_records() {
        let records: Vec<CursorRecord> = (0..5)
            .map(|i| CursorRecord {
                event: sample_event(&format!("mock-{i}"), 1, i, "x"),
                offset: RecorderOffset {
                    segment_id: 0,
                    byte_offset: i * 100,
                    ordinal: i,
                },
            })
            .collect();
        let reader = MockEventReader { records };
        let head = reader.head_offset().unwrap();
        assert_eq!(head.ordinal, 5);
        assert_eq!(head.byte_offset, 401);
    }

    // =========================================================================
    // RecorderSourceDescriptor tests
    // =========================================================================

    #[test]
    fn source_descriptor_append_log_display() {
        let desc = RecorderSourceDescriptor::AppendLog {
            data_path: PathBuf::from("/tmp/events.log"),
        };
        let display = desc.to_string();
        assert!(display.contains("append_log"));
        assert!(display.contains("/tmp/events.log"));
    }

    #[test]
    fn source_descriptor_rusqlite_display() {
        let desc = RecorderSourceDescriptor::Rusqlite {
            db_path: PathBuf::from("/tmp/recorder.db"),
        };
        let display = desc.to_string();
        assert!(display.contains("rusqlite"));
        assert!(display.contains("/tmp/recorder.db"));
    }

    #[test]
    fn source_descriptor_backend_kind() {
        let al = RecorderSourceDescriptor::AppendLog {
            data_path: PathBuf::from("x"),
        };
        assert_eq!(al.backend_kind(), RecorderBackendKind::AppendLog);

        let sqlite = RecorderSourceDescriptor::Rusqlite {
            db_path: PathBuf::from("y"),
        };
        assert_eq!(sqlite.backend_kind(), RecorderBackendKind::Rusqlite);
    }

    #[test]
    fn source_descriptor_serde_roundtrip_append_log() {
        let desc = RecorderSourceDescriptor::AppendLog {
            data_path: PathBuf::from("/data/events.log"),
        };
        let json = serde_json::to_string(&desc).unwrap();
        assert!(json.contains("append_log"));
        let back: RecorderSourceDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(back, desc);
    }

    #[test]
    fn source_descriptor_serde_roundtrip_rusqlite() {
        let desc = RecorderSourceDescriptor::Rusqlite {
            db_path: PathBuf::from("/data/recorder.db"),
        };
        let json = serde_json::to_string(&desc).unwrap();
        assert!(json.contains("rusqlite"));
        let back: RecorderSourceDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(back, desc);
    }

    #[test]
    fn source_descriptor_clone_and_eq() {
        let desc = RecorderSourceDescriptor::AppendLog {
            data_path: PathBuf::from("events.log"),
        };
        let cloned = desc.clone();
        assert_eq!(desc, cloned);

        let other = RecorderSourceDescriptor::Rusqlite {
            db_path: PathBuf::from("db.sqlite"),
        };
        assert_ne!(desc, other);
    }

    #[test]
    fn source_descriptor_debug() {
        let desc = RecorderSourceDescriptor::AppendLog {
            data_path: PathBuf::from("events.log"),
        };
        let dbg = format!("{:?}", desc);
        assert!(dbg.contains("AppendLog"));
    }

    // =========================================================================
    // ft-tfxjg: Data namespace durability & ancestor chain tests
    // =========================================================================

    #[cfg(unix)]
    #[test]
    fn ensure_durable_parent_chain_creates_nested_and_is_idempotent() {
        let dir = tempdir().unwrap();
        let target = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("level1/level2/level3/events.log");

        assert!(!dir.path().join("level1/level2/level3").exists());

        ensure_durable_parent_chain(&target).unwrap();
        assert!(dir.path().join("level1/level2/level3").is_dir());

        // Existing directories are synced again; existence alone is not durability.
        ensure_durable_parent_chain(&target).unwrap();
        assert!(dir.path().join("level1/level2/level3").is_dir());
    }

    #[test]
    fn ensure_durable_parent_chain_rejects_non_directory_ancestor() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().canonicalize().unwrap().join("blocking_file");
        std::fs::write(&file_path, b"not a dir").unwrap();

        // Traversing through a regular file as a parent directory returns ENOTDIR Io error
        let target_nested = file_path.join("nested/events.log");
        let err = ensure_durable_parent_chain(&target_nested).unwrap_err();
        match err {
            RecorderStorageError::Io(io_err) => {
                // Windows reports its own code for a file used as a directory.
                #[cfg(unix)]
                assert_eq!(io_err.raw_os_error(), Some(libc::ENOTDIR));
                #[cfg(not(unix))]
                let _ = io_err;
            }
            RecorderStorageError::InvalidRequest { message } => {
                assert!(message.contains("not a directory"));
            }
            other => panic!("expected Io(ENOTDIR) or InvalidRequest, got {other:?}"),
        }

        // Parent path itself is a regular file
        let target_direct = file_path.join("events.log");
        let err = ensure_durable_parent_chain(&target_direct).unwrap_err();
        match err {
            RecorderStorageError::Io(io_err) => {
                #[cfg(unix)]
                assert_eq!(io_err.raw_os_error(), Some(libc::ENOTDIR));
                #[cfg(not(unix))]
                let _ = io_err;
            }
            RecorderStorageError::InvalidRequest { message } => {
                assert!(message.contains("not a directory"));
            }
            other => panic!("expected Io(ENOTDIR) or InvalidRequest, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn ensure_durable_parent_chain_sync_failure_retry_performs_sync() {
        let dir = tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for fail_at in [0, 2] {
            let target = base.join(format!("retry-{fail_at}/sub1/sub2/events.log"));
            directory_sync_test_hook::start(Some(fail_at));
            let error = ensure_durable_parent_chain(&target).unwrap_err();
            let failed_attempt = directory_sync_test_hook::take();
            assert!(
                error
                    .to_string()
                    .contains("injected directory sync failure")
            );
            assert!(target.parent().unwrap().is_dir());
            let expected: Vec<_> = target
                .parent()
                .unwrap()
                .ancestors()
                .map(|ancestor| {
                    let file = File::open(ancestor).unwrap();
                    recorder_file_identity(&CapMetadata::from_file(&file).unwrap()).unwrap()
                })
                .collect();
            assert_eq!(failed_attempt, expected[..=fail_at]);

            // Retry after both immediate and partial success must sync every
            // ancestor in leaf-to-root order, even though mkdir already succeeded.
            directory_sync_test_hook::start(None);
            ensure_durable_parent_chain(&target).unwrap();
            assert_eq!(directory_sync_test_hook::take(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn append_log_disjoint_nested_directories_open_and_durability() {
        run_async_test(async {
            let dir = tempdir().unwrap();
            let data_path = dir.path().join("data_tree/nested/events.log");
            let state_path = dir.path().join("state_tree/isolated/state.json");

            assert!(!dir.path().join("data_tree/nested").exists());
            assert!(!dir.path().join("state_tree/isolated").exists());

            let cfg = AppendLogStorageConfig {
                data_path: data_path.clone(),
                state_path: state_path.clone(),
                queue_capacity: 4,
                max_batch_events: 16,
                max_batch_bytes: 128 * 1024,
                max_idempotency_entries: 8,
            };

            // Open successfully creates both directory hierarchies and syncs inodes/dirs
            let storage = AppendLogRecorderStorage::open(cfg.clone()).unwrap();
            assert!(data_path.parent().unwrap().is_dir());
            assert!(state_path.parent().unwrap().is_dir());
            assert!(data_path.is_file());
            // Open does not publish state_path
            assert!(!state_path.exists());

            // Storage appends events with Appended durability
            let r1 = storage
                .append_batch(AppendRequest {
                    batch_id: "batch-appended".to_string(),
                    events: vec![sample_event("e1", 1, 0, "first")],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: 1,
                })
                .await
                .unwrap();
            assert_eq!(r1.first_offset.ordinal, 0);
            // Appended intentionally defers state publication
            assert!(!state_path.exists());

            // Storage appends events with Fsync durability
            let r2 = storage
                .append_batch(AppendRequest {
                    batch_id: "batch-fsync".to_string(),
                    events: vec![sample_event("e2", 1, 1, "second")],
                    required_durability: DurabilityLevel::Fsync,
                    producer_ts_ms: 2,
                })
                .await
                .unwrap();
            assert_eq!(r2.first_offset.ordinal, 1);
            // Fsync publishes state_path
            assert!(state_path.is_file());

            // Checkpoint commit publishes state
            let cp = storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("consumer-1".to_string()),
                    upto_offset: r2.last_offset.clone(),
                    schema_version: "v1".to_string(),
                    committed_at_ms: 100,
                })
                .await
                .unwrap();
            assert_eq!(cp, CheckpointCommitOutcome::Advanced);

            drop(storage);

            // Reopen verifies both disjoint directories and persistent state/events
            let reopened = AppendLogRecorderStorage::open(cfg).unwrap();
            assert_eq!(
                reopened.health().await.latest_offset,
                Some(r2.last_offset.clone())
            );
            let checkpoint = reopened
                .read_checkpoint(&CheckpointConsumerId("consumer-1".to_string()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(checkpoint.upto_offset, r2.last_offset);
        });
    }
}
