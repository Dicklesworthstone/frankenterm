//! Pure-Rust value, configuration, recovery-state, and error types for
//! [`crate::FrankenSqliteEngine`] and [`crate::FrankenSqliteRecorderStore`].

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum `PRAGMA user_version` supported by SQLite's signed 32-bit header field.
pub const SQLITE_USER_VERSION_MAX: u32 = i32::MAX as u32;

/// Canonical SQLite3 16-byte file magic header.
pub const SQLITE3_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Lossless SQLite storage-class value preserving NULL and arbitrary BLOB bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum FsqlCell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl FsqlCell {
    /// Render a lossy canonical string matching `StorageBackend`'s legacy
    /// string-projection helpers (NULL -> `""`, BLOB -> `"<blob:N bytes>"`).
    #[must_use]
    pub fn to_canonical_string(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Integer(i) => i.to_string(),
            Self::Real(f) => f.to_string(),
            Self::Text(s) => s.clone(),
            Self::Blob(b) => format!("<blob:{} bytes>", b.len()),
        }
    }

    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(v) => Some(*v),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Outer transaction state observed authoritatively from the live `fsqlite` connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsqlTransactionState {
    Autocommit,
    Transaction,
}

/// Configuration for opening a live on-disk FrankenSQLite store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsqlOpenConfig {
    /// Open strictly read-only (refuses missing databases and rejects writes).
    pub read_only: bool,
    /// Enable WAL journal mode on writable databases.
    pub wal_mode: bool,
    /// Optional page size hint in bytes.
    pub page_size_hint: Option<u32>,
    /// Busy timeout applied to the connection in milliseconds.
    pub busy_timeout_ms: u64,
    /// Optional hard storage cap in bytes (enforced deterministically on writes
    /// so full-storage recovery paths can be tested and enforced reliably).
    pub max_db_bytes: Option<u64>,
}

impl Default for FsqlOpenConfig {
    fn default() -> Self {
        Self {
            read_only: false,
            wal_mode: true,
            page_size_hint: None,
            busy_timeout_ms: 5_000,
            max_db_bytes: None,
        }
    }
}

/// Precise, machine-readable recovery state surfaced when inspecting or
/// opening a FrankenSQLite store or recovering from faults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FsqlRecoveryState {
    /// Store opened cleanly with verified header, schema, and reconciled state.
    Clean {
        backend: String,
        db_path: String,
        file_bytes: u64,
        user_version: u32,
        event_count: u64,
        checkpoint_count: u64,
    },
    /// An interrupted migration left a non-reconciled journal entry; the
    /// previous source store remains intact and migration can resume idempotently.
    InterruptedMigration {
        migration_id: String,
        stage: String,
        source_path: String,
        source_preserved: bool,
        migrated_count: u64,
        last_ordinal: Option<u64>,
    },
    /// File exists on disk but does not begin with a valid SQLite3 database header.
    CorruptDatabaseHeader { db_path: String, detail: String },
    /// Historical row payload or metadata failed structural/JSON/ordinal validation.
    MalformedHistoricalRow {
        db_path: String,
        ordinal: Option<u64>,
        detail: String,
    },
    /// Storage exhausted its configured byte ceiling or underlying filesystem quota.
    StorageFull {
        db_path: String,
        limit_bytes: Option<u64>,
        current_bytes: u64,
        detail: String,
    },
    /// Requested backend could not be opened (missing/unwritable/non-regular path).
    BackendUnavailable { db_path: String, reason: String },
}

/// Typed error returned by [`crate::FrankenSqliteEngine`],
/// [`crate::FrankenSqliteRecorderStore`], and [`crate::CrashSafeMigrator`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FsqlError {
    #[error("frankensqlite connect failed: {0}")]
    Connect(String),
    #[error("frankensqlite query failed: {0}")]
    Query(String),
    #[error("frankensqlite database is locked (SQLITE_BUSY)")]
    SqliteBusy,
    #[error(
        "frankensqlite storage full (limit={limit_bytes:?}, current={current_bytes}): {detail}"
    )]
    StorageFull {
        limit_bytes: Option<u64>,
        current_bytes: u64,
        detail: String,
    },
    #[error("frankensqlite transaction poisoned")]
    TxPoisoned,
    #[error("frankensqlite transaction already active (reentrant call rejected)")]
    TransactionBusy,
    #[error("frankensqlite transaction boundary lost before commit/rollback")]
    TransactionBoundaryLost,
    #[error("frankensqlite schema error: {0}")]
    Schema(String),
    #[error("frankensqlite malformed historical data (ordinal={ordinal:?}): {detail}")]
    MalformedData {
        ordinal: Option<u64>,
        detail: String,
    },
    #[error("frankensqlite idempotency conflict for batch '{batch_id}': payload digest mismatch")]
    IdempotencyConflict { batch_id: String },
    #[error(
        "frankensqlite checkpoint regression for consumer '{consumer_id}': current={current_ordinal}, attempted={attempted_ordinal}"
    )]
    CheckpointRegression {
        consumer_id: String,
        current_ordinal: u64,
        attempted_ordinal: u64,
    },
    #[error("frankensqlite backend unavailable: {0}")]
    Unavailable(String),
    #[error(
        "frankensqlite migration interrupted at stage '{stage}' after {migrated_count} items (source preserved)"
    )]
    MigrationInterrupted {
        migration_id: String,
        stage: String,
        migrated_count: u64,
    },
    #[error("frankensqlite reconciliation failed: {0}")]
    ReconciliationFailed(String),
    #[error("frankensqlite error: {0}")]
    Other(String),
}

/// Compute lowercase SHA-256 hex digest of arbitrary bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
