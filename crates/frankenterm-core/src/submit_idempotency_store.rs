//! Durable, fail-closed claim state machine for verified-submit idempotency.
//!
//! The caller nonce selects one stable row. A separately stored semantic
//! request digest makes nonce reuse with changed text or verification semantics
//! a typed conflict rather than a second effect. The owner state is split from
//! `effect_applied_receipt_pending` and `in_doubt`, so replay never treats a
//! successful injector call as an unperformed write merely because later wait,
//! audit, or receipt work was interrupted. This is an at-most-once automatic
//! effect contract. A bounded, content-free observation continuation can be
//! claimed after its observer lease expires, without granting another send.
//! Unqueryable outcomes still require explicit [`reconcile`] settlement.

use crate::robot_types::{SubmitGuaranteeLevel, SubmitReceipt, SubmitReceiptState};
use crate::verified_submit::{SubmitIdempotencyBinding, VerifiedSubmitBaseline};
use crate::wezterm::MuxPaneIdentity;
#[cfg(unix)]
use cap_fs_ext::MetadataExt as CapMetadataExt;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{
    Dir as CapDir, File as CapFile, Metadata as CapMetadata, OpenOptions as CapOpenOptions,
};
#[cfg(unix)]
use cap_std::fs::{OpenOptionsExt as _, PermissionsExt as _};
use rand::{TryRng, rngs::SysRng};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const STORE_FILENAME: &str = "submit_idempotency.sqlite3";
const STORE_ROLLBACK_JOURNAL_FILENAME: &str = "submit_idempotency.sqlite3-journal";
const STORE_WAL_FILENAME: &str = "submit_idempotency.sqlite3-wal";
const STORE_SHM_FILENAME: &str = "submit_idempotency.sqlite3-shm";
const STORE_AUXILIARY_FILENAMES: [&str; 3] = [
    STORE_ROLLBACK_JOURNAL_FILENAME,
    STORE_WAL_FILENAME,
    STORE_SHM_FILENAME,
];
const LEGACY_STORE_NAME: &str = "submit_idempotency";
const STORE_APPLICATION_ID: i64 = 0x4654_4944;
const STORE_SCHEMA_VERSION: i64 = 3;
const LEGACY_STORE_SCHEMA_VERSION: i64 = 2;
const RECORD_SCHEMA_VERSION: i64 = 2;
const RECEIPT_SCHEMA_VERSION: u16 = 1;
const OBSERVATION_SCHEMA_VERSION: u16 = 1;
const STATE_ACTIVE_OWNER: i64 = 1;
const STATE_EFFECT_APPLIED_RECEIPT_PENDING: i64 = 2;
const STATE_IN_DOUBT: i64 = 3;
const STATE_COMPLETED: i64 = 4;
const STATE_RETRYABLE: i64 = 5;
const RETRYABLE_POLICY_DENIED: i64 = 1;
const RETRYABLE_APPROVAL_REQUIRED: i64 = 2;
// MCP routes these synchronous SQLite calls through its detached blocking-pool
// bridge. Keep lock acquisition fail-fast so contention cannot consume scarce
// blocking workers for the former five-second timeout; callers receive `Busy`.
const BUSY_TIMEOUT: Duration = Duration::from_millis(25);
// Claim acquisition is pre-effect and therefore safe to retry as a whole when
// SQLite reports BUSY or a concurrent first-open sidecar transition produces a
// transient open failure. Keep retries store-local so direct and MCP callers
// obey the same one-owner contract instead of exposing scheduler-dependent
// failures. Twelve attempts cap SQLite busy-wait plus scheduled backoff below
// 550 ms; capability-path and schema validation time remains separately
// bounded by ordinary filesystem/SQLite calls.
const CLAIM_RETRY_MAX_ATTEMPTS: usize = 12;
const CLAIM_RETRY_INITIAL_BACKOFF_MS: u64 = 1;
const CLAIM_RETRY_MAX_BACKOFF_MS: u64 = 32;
const OWNER_NONCE_BYTES: usize = 32;
const OWNER_LEASE_DURATION_MS: i64 = 60_000;
const MAX_OWNER_LEASE_FUTURE_MS: i64 = OWNER_LEASE_DURATION_MS * 2;
const MAX_RECEIPT_JSON_BYTES: usize = 64 * 1024;
// A complete 256-zone baseline can exceed 64 KiB. Never truncate the negative
// evidence needed to distinguish an old command from this send. Admission
// reserves the larger continuation representation until atomic completion.
const MAX_OBSERVATION_JSON_BYTES: usize = 144 * 1024;
/// Maximum authority window for one observer, including the original sender.
pub const OBSERVATION_OWNER_LEASE_DURATION_MS: i64 = 15_000;
const MAX_OBSERVATION_DURATION_MS: i64 = 600_000;
const MAX_RECEIPT_EVIDENCE_ITEMS: usize = 64;
const MAX_RECEIPT_FIELD_BYTES: usize = 1024;
const MAX_RECEIPT_CURSOR_BYTES: usize = 512;
const MAX_CALLER_KEY_BYTES: usize = 256;
const MAX_STORE_RECORDS: i64 = 16_384;
const MAX_STORE_LOGICAL_BYTES: i64 = 128 * 1024 * 1024;
const LOGICAL_RECORD_OVERHEAD_BYTES: i64 = 128;
const UNRESOLVED_RESERVE_BYTES: i64 = MAX_OBSERVATION_JSON_BYTES as i64
    + 90
    + LOGICAL_RECORD_OVERHEAD_BYTES
    + std::mem::size_of::<i64>() as i64;
/// A completed receipt stays exactly replayable for at least this long. Under
/// capacity pressure an admission may evict older completed rows; the same
/// caller key is then admitted as a new request.
const COMPLETED_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
/// A proven pre-effect denial is re-claimable anyway; its row only pins the
/// request binding, so it is evictable sooner than a completed receipt.
const RETRYABLE_RETENTION_MS: i64 = 60 * 60 * 1000;
/// Rows one eviction statement deletes.
const EVICTION_BATCH_ROWS: i64 = 64;
/// Eviction statements one pressured admission may run. Under byte pressure a
/// single batch of small completed rows can free less than one reserved
/// record, so admission keeps evicting up to this bound.
const EVICTION_BATCHES_PER_ADMISSION: i64 = 16;

const CREATE_TABLE_SQL: &str = "CREATE TABLE verified_submit_idempotency (idempotency_key TEXT COLLATE BINARY PRIMARY KEY NOT NULL, schema_version INTEGER NOT NULL, pane_id TEXT COLLATE BINARY NOT NULL, request_sha256 TEXT COLLATE BINARY NOT NULL, effect_sha256 TEXT COLLATE BINARY NOT NULL, state INTEGER NOT NULL CHECK (state IN (1, 2, 3, 4, 5)), retryable_reason INTEGER, receipt_json TEXT COLLATE BINARY, generation INTEGER NOT NULL CHECK (generation >= 1), owner_nonce BLOB NOT NULL CHECK (typeof(owner_nonce) = 'blob' AND length(owner_nonce) = 32), lease_expires_unix_ms INTEGER CHECK (lease_expires_unix_ms IS NULL OR lease_expires_unix_ms >= 0), created_unix_ms INTEGER NOT NULL, updated_unix_ms INTEGER NOT NULL, CHECK (created_unix_ms >= 0 AND updated_unix_ms >= created_unix_ms), CHECK (length(CAST(idempotency_key AS BLOB)) BETWEEN 71 AND 90), CHECK (length(CAST(pane_id AS BLOB)) BETWEEN 1 AND 20), CHECK (length(CAST(request_sha256 AS BLOB)) = 64 AND request_sha256 NOT GLOB '*[^0-9a-f]*'), CHECK (length(CAST(effect_sha256 AS BLOB)) = 64 AND effect_sha256 NOT GLOB '*[^0-9a-f]*'), CHECK (receipt_json IS NULL OR length(CAST(receipt_json AS BLOB)) <= 65536), CHECK ((state = 1 AND retryable_reason IS NULL AND receipt_json IS NULL AND lease_expires_unix_ms IS NOT NULL) OR (state IN (2, 3) AND retryable_reason IS NULL AND receipt_json IS NULL AND lease_expires_unix_ms IS NULL) OR (state = 4 AND retryable_reason IS NULL AND receipt_json IS NOT NULL AND lease_expires_unix_ms IS NULL) OR (state = 5 AND retryable_reason IN (1, 2) AND receipt_json IS NULL AND lease_expires_unix_ms IS NULL))) STRICT, WITHOUT ROWID";
const CREATE_INDEX_SQL: &str = "CREATE INDEX verified_submit_idempotency_request_lookup ON verified_submit_idempotency (pane_id COLLATE BINARY, request_sha256 COLLATE BINARY)";
const CREATE_OBSERVATION_TABLE_SQL: &str = "CREATE TABLE verified_submit_observations (idempotency_key TEXT COLLATE BINARY PRIMARY KEY NOT NULL REFERENCES verified_submit_idempotency(idempotency_key) ON DELETE CASCADE, continuation_json TEXT COLLATE BINARY NOT NULL CHECK (length(CAST(continuation_json AS BLOB)) BETWEEN 1 AND 147456), lease_expires_unix_ms INTEGER NOT NULL CHECK (lease_expires_unix_ms >= 0)) STRICT, WITHOUT ROWID";

/// Finite failure taxonomy. No variant retains a filesystem path, SQL string,
/// serialized receipt, or backend error message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubmitIdempotencyError {
    #[error("submit idempotency binding is invalid")]
    InvalidBinding,
    #[error("submit idempotency caller key is empty")]
    EmptyCallerKey,
    #[error("submit idempotency database path or sidecar is a symbolic link")]
    SymlinkRejected,
    #[error("legacy submit idempotency storage is present")]
    LegacyStorePresent,
    #[error("submit idempotency database directory is unavailable")]
    DirectoryUnavailable,
    #[error("submit idempotency database open failed at {site}")]
    OpenFailed {
        site: SubmitIdempotencyOpenFailureSite,
    },
    #[error("submit idempotency database is busy")]
    Busy,
    #[error("submit idempotency database configuration failed")]
    ConfigurationFailed,
    #[error("submit idempotency schema is unsupported")]
    SchemaMismatch,
    #[error("submit idempotency request conflicts with the caller key")]
    RequestConflict,
    #[error("submit idempotency store capacity is exhausted")]
    CapacityExceeded,
    #[error("submit idempotency owner entropy is unavailable")]
    EntropyUnavailable,
    #[error("submit idempotency claim failed")]
    ClaimFailed,
    #[error("submit idempotency transition failed")]
    TransitionFailed,
    #[error("submit idempotency claim is missing")]
    MissingClaim,
    #[error("submit idempotency transition is invalid")]
    InvalidTransition,
    #[error("submit idempotency record is corrupt")]
    RecordCorrupt,
    #[error("submit idempotency receipt exceeds its storage bound")]
    ReceiptOversize,
    #[error("submit idempotency receipt is invalid")]
    ReceiptInvalid,
    #[error("submit observation continuation is invalid")]
    ObservationInvalid,
    #[error("submit observation continuation exceeds its storage bound")]
    ObservationOversize,
}

impl SubmitIdempotencyError {
    /// Stable, content-free class suitable for logs and external error mapping.
    #[must_use]
    pub const fn error_class(self) -> &'static str {
        match self {
            Self::InvalidBinding => "invalid_binding",
            Self::EmptyCallerKey => "empty_caller_key",
            Self::SymlinkRejected => "symlink_rejected",
            Self::LegacyStorePresent => "legacy_store_present",
            Self::DirectoryUnavailable => "directory_unavailable",
            Self::OpenFailed { .. } => "open_failed",
            Self::Busy => "busy",
            Self::ConfigurationFailed => "configuration_failed",
            Self::SchemaMismatch => "schema_mismatch",
            Self::RequestConflict => "request_conflict",
            Self::CapacityExceeded => "capacity_exceeded",
            Self::EntropyUnavailable => "entropy_unavailable",
            Self::ClaimFailed => "claim_failed",
            Self::TransitionFailed => "transition_failed",
            Self::MissingClaim => "missing_claim",
            Self::InvalidTransition => "invalid_transition",
            Self::RecordCorrupt => "record_corrupt",
            Self::ReceiptOversize => "receipt_oversize",
            Self::ReceiptInvalid => "receipt_invalid",
            Self::ObservationInvalid => "observation_invalid",
            Self::ObservationOversize => "observation_oversize",
        }
    }

    /// Only explicitly transient open sites or SQLite lock/busy results are
    /// retryable. Permission and path-authority failures fail immediately.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        match self {
            Self::OpenFailed { site } => site.is_retryable(),
            Self::Busy => true,
            _ => false,
        }
    }
}

/// Finite, content-free site label for open-path diagnosis. The label never
/// retains a caller path, filename, backend error, or SQL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitIdempotencyOpenFailureSite {
    LeafMetadata,
    LeafType,
    LeafLinkCount,
    OpenedLeafMetadata,
    OpenedLeafType,
    NamedLeafMissing,
    LeafOpen,
    AuxiliaryOpen,
    AuxiliaryMetadata,
    AuxiliaryType,
    DatabaseMissing,
    DatabaseIdentity,
    DatabaseCreate,
    DatabaseMetadata,
    DatabaseType,
    SqliteCannotOpen,
    SqliteCannotOpenNoTempDir,
    SqliteCannotOpenIsDir,
    SqliteCannotOpenFullPath,
    SqliteCannotOpenConvertPath,
    SqliteCannotOpenDirtyWal,
    SqliteCannotOpenSymlink,
    SqliteOpenPermission,
    SqliteOpenIo,
    SqliteOpenOther,
    FilesystemPermission,
    RusqliteOpenContract,
}

impl SubmitIdempotencyOpenFailureSite {
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::LeafMetadata
                | Self::OpenedLeafMetadata
                | Self::NamedLeafMissing
                | Self::LeafOpen
                | Self::AuxiliaryOpen
                | Self::AuxiliaryMetadata
                | Self::DatabaseMissing
                | Self::DatabaseIdentity
                | Self::DatabaseCreate
                | Self::DatabaseMetadata
                | Self::SqliteCannotOpen
                | Self::SqliteCannotOpenDirtyWal
                | Self::SqliteOpenIo
                | Self::SqliteOpenOther
        )
    }
}

impl fmt::Display for SubmitIdempotencyOpenFailureSite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::LeafMetadata => "leaf_metadata",
            Self::LeafType => "leaf_type",
            Self::LeafLinkCount => "leaf_link_count",
            Self::OpenedLeafMetadata => "opened_leaf_metadata",
            Self::OpenedLeafType => "opened_leaf_type",
            Self::NamedLeafMissing => "named_leaf_missing",
            Self::LeafOpen => "leaf_open",
            Self::AuxiliaryOpen => "auxiliary_open",
            Self::AuxiliaryMetadata => "auxiliary_metadata",
            Self::AuxiliaryType => "auxiliary_type",
            Self::DatabaseMissing => "database_missing",
            Self::DatabaseIdentity => "database_identity",
            Self::DatabaseCreate => "database_create",
            Self::DatabaseMetadata => "database_metadata",
            Self::DatabaseType => "database_type",
            Self::SqliteCannotOpen => "sqlite_cannot_open",
            Self::SqliteCannotOpenNoTempDir => "sqlite_cannot_open_no_temp_dir",
            Self::SqliteCannotOpenIsDir => "sqlite_cannot_open_is_dir",
            Self::SqliteCannotOpenFullPath => "sqlite_cannot_open_full_path",
            Self::SqliteCannotOpenConvertPath => "sqlite_cannot_open_convert_path",
            Self::SqliteCannotOpenDirtyWal => "sqlite_cannot_open_dirty_wal",
            Self::SqliteCannotOpenSymlink => "sqlite_cannot_open_symlink",
            Self::SqliteOpenPermission => "sqlite_open_permission",
            Self::SqliteOpenIo => "sqlite_open_io",
            Self::SqliteOpenOther => "sqlite_open_other",
            Self::FilesystemPermission => "filesystem_permission",
            Self::RusqliteOpenContract => "rusqlite_open_contract",
        })
    }
}

fn filesystem_open_failure_site(
    error: &std::io::Error,
    fallback: SubmitIdempotencyOpenFailureSite,
) -> SubmitIdempotencyOpenFailureSite {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        SubmitIdempotencyOpenFailureSite::FilesystemPermission
    } else {
        fallback
    }
}

fn sqlite_open_failure_site(error: &rusqlite::Error) -> SubmitIdempotencyOpenFailureSite {
    use rusqlite::ffi::{
        ErrorCode, SQLITE_CANTOPEN, SQLITE_CANTOPEN_CONVPATH, SQLITE_CANTOPEN_DIRTYWAL,
        SQLITE_CANTOPEN_FULLPATH, SQLITE_CANTOPEN_ISDIR, SQLITE_CANTOPEN_NOTEMPDIR,
        SQLITE_CANTOPEN_SYMLINK,
    };

    match error.sqlite_extended_error_code() {
        Some(SQLITE_CANTOPEN) => SubmitIdempotencyOpenFailureSite::SqliteCannotOpen,
        Some(SQLITE_CANTOPEN_NOTEMPDIR) => {
            SubmitIdempotencyOpenFailureSite::SqliteCannotOpenNoTempDir
        }
        Some(SQLITE_CANTOPEN_ISDIR) => SubmitIdempotencyOpenFailureSite::SqliteCannotOpenIsDir,
        Some(SQLITE_CANTOPEN_FULLPATH) => {
            SubmitIdempotencyOpenFailureSite::SqliteCannotOpenFullPath
        }
        Some(SQLITE_CANTOPEN_CONVPATH) => {
            SubmitIdempotencyOpenFailureSite::SqliteCannotOpenConvertPath
        }
        Some(SQLITE_CANTOPEN_DIRTYWAL) => {
            SubmitIdempotencyOpenFailureSite::SqliteCannotOpenDirtyWal
        }
        Some(SQLITE_CANTOPEN_SYMLINK) => SubmitIdempotencyOpenFailureSite::SqliteCannotOpenSymlink,
        Some(_) => match error.sqlite_error_code() {
            Some(ErrorCode::PermissionDenied | ErrorCode::ReadOnly) => {
                SubmitIdempotencyOpenFailureSite::SqliteOpenPermission
            }
            Some(ErrorCode::SystemIoFailure | ErrorCode::DiskFull) => {
                SubmitIdempotencyOpenFailureSite::SqliteOpenIo
            }
            Some(_) => SubmitIdempotencyOpenFailureSite::SqliteOpenOther,
            None => SubmitIdempotencyOpenFailureSite::RusqliteOpenContract,
        },
        None => SubmitIdempotencyOpenFailureSite::RusqliteOpenContract,
    }
}

/// A successful unique claim, a completed replay, or a conservative refusal to
/// retry an owner whose side-effect outcome is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ClaimOutcome {
    Claimed(ClaimToken),
    Completed(SubmitReceipt),
    InFlight,
    EffectAppliedReceiptPending,
    InDoubt,
}

/// Opaque ownership generation returned by [`claim`]. Every terminal
/// transition must present the token so a stale owner cannot complete or reopen
/// a later claimant's generation (the retryable-state ABA guard).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ClaimToken {
    generation: i64,
    owner_nonce: [u8; OWNER_NONCE_BYTES],
}

impl fmt::Debug for ClaimToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaimToken")
            .field("generation", &self.generation)
            .field("owner_nonce", &"[REDACTED]")
            .finish()
    }
}

/// Immutable evidence needed to observe one already-applied send. It contains
/// no command text, pane output, or caller nonce. Only the exact original
/// request may claim it, and only the same native pane registration may be
/// observed by the caller. The absolute deadline is never renewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitObservationContinuation {
    pub baseline: VerifiedSubmitBaseline,
    pub pane_identity: MuxPaneIdentity,
    pub audit_action_id: Option<i64>,
    pub started_unix_ms: i64,
    pub deadline_unix_ms: i64,
}

impl SubmitObservationContinuation {
    fn is_valid_for(&self, binding: &SubmitIdempotencyBinding) -> bool {
        self.baseline.matches_binding(binding)
            && self.pane_identity.is_valid()
            && self.audit_action_id.is_none_or(|id| id > 0)
            && self.started_unix_ms >= 0
            && self
                .deadline_unix_ms
                .checked_sub(self.started_unix_ms)
                .is_some_and(|duration| (1..=MAX_OBSERVATION_DURATION_MS).contains(&duration))
    }
}

/// Observation authority only: `Claimed` never authorizes input injection.
/// A takeover replaces the original generation and nonce, fencing all older
/// completion attempts while preserving exact completed-receipt replay.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ObservationClaimOutcome {
    Claimed {
        token: ClaimToken,
        continuation: SubmitObservationContinuation,
        /// Remaining owner-lease budget at return, capped by the immutable
        /// observation deadline. Callers must bound work by this duration.
        remaining_ms: u64,
    },
    Completed(SubmitReceipt),
    InFlight,
    /// A pre-migration or otherwise nonrecoverable pending claim. It remains
    /// fenced; absence of a continuation never permits a resend.
    Unavailable,
    InDoubt,
    /// The absolute deadline elapsed or the clock moved behind persisted
    /// observation authority. The row is durably fenced to `InDoubt`.
    Expired,
}

/// The durable result of relinquishing observation authority. A cooperative
/// release can still fence the known-applied effect when its original deadline
/// elapsed or the clock moved backwards; callers must not promise recovery in
/// that case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ObservationFinishOutcome {
    Released,
    InDoubt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredObservationEnvelope {
    schema_version: u16,
    internal_claim_key: String,
    request_sha256: String,
    effect_sha256: String,
    continuation: SubmitObservationContinuation,
}

struct StoredObservation {
    continuation: SubmitObservationContinuation,
    lease_expires_unix_ms: i64,
}

/// Pre-effect terminal outcomes that are proven safe to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryableReason {
    PolicyDenied,
    ApprovalRequired,
}

impl RetryableReason {
    const fn as_db(self) -> i64 {
        match self {
            Self::PolicyDenied => RETRYABLE_POLICY_DENIED,
            Self::ApprovalRequired => RETRYABLE_APPROVAL_REQUIRED,
        }
    }

    fn from_db(value: i64) -> Result<Self, SubmitIdempotencyError> {
        match value {
            RETRYABLE_POLICY_DENIED => Ok(Self::PolicyDenied),
            RETRYABLE_APPROVAL_REQUIRED => Ok(Self::ApprovalRequired),
            _ => Err(SubmitIdempotencyError::RecordCorrupt),
        }
    }
}

/// Read-only state used by diagnostics and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredSubmitState {
    ActiveOwner,
    EffectAppliedReceiptPending,
    InDoubt,
    Completed(SubmitReceipt),
    Retryable(RetryableReason),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredReceiptEnvelopeV1 {
    schema_version: u16,
    internal_claim_key: String,
    pane_id: u64,
    request_sha256: String,
    effect_sha256: String,
    receipt: StoredSubmitReceiptV1,
}

/// Storage-local mirror so unknown/missing receipt fields cannot be silently
/// accepted by serde when reading an authority-bearing completed row. Any
/// change to this shape requires a store-schema migration/version bump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredSubmitReceiptV1 {
    state: StoredSubmitReceiptStateV1,
    guarantee_level: StoredSubmitGuaranteeLevelV1,
    guarantee_met: bool,
    agent_type: Option<String>,
    profile_id: Option<String>,
    profile_version: Option<String>,
    attempts: u32,
    evidence_rule_ids: Vec<String>,
    elapsed_ms: u64,
    polls: usize,
    cursor_before: Option<String>,
    cursor_after: Option<String>,
    idempotency_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredSubmitReceiptStateV1 {
    Submitted,
    QueuedBehindOperation,
    StuckInComposer,
    PaneCrashedToShell,
    VerificationUnavailable,
    PolicyDenied,
    RequiresApproval,
    SendFailed,
}

impl From<SubmitReceiptState> for StoredSubmitReceiptStateV1 {
    fn from(state: SubmitReceiptState) -> Self {
        match state {
            SubmitReceiptState::Submitted => Self::Submitted,
            SubmitReceiptState::QueuedBehindOperation => Self::QueuedBehindOperation,
            SubmitReceiptState::StuckInComposer => Self::StuckInComposer,
            SubmitReceiptState::PaneCrashedToShell => Self::PaneCrashedToShell,
            SubmitReceiptState::VerificationUnavailable => Self::VerificationUnavailable,
            SubmitReceiptState::PolicyDenied => Self::PolicyDenied,
            SubmitReceiptState::RequiresApproval => Self::RequiresApproval,
            SubmitReceiptState::SendFailed => Self::SendFailed,
        }
    }
}

impl From<StoredSubmitReceiptStateV1> for SubmitReceiptState {
    fn from(state: StoredSubmitReceiptStateV1) -> Self {
        match state {
            StoredSubmitReceiptStateV1::Submitted => Self::Submitted,
            StoredSubmitReceiptStateV1::QueuedBehindOperation => Self::QueuedBehindOperation,
            StoredSubmitReceiptStateV1::StuckInComposer => Self::StuckInComposer,
            StoredSubmitReceiptStateV1::PaneCrashedToShell => Self::PaneCrashedToShell,
            StoredSubmitReceiptStateV1::VerificationUnavailable => Self::VerificationUnavailable,
            StoredSubmitReceiptStateV1::PolicyDenied => Self::PolicyDenied,
            StoredSubmitReceiptStateV1::RequiresApproval => Self::RequiresApproval,
            StoredSubmitReceiptStateV1::SendFailed => Self::SendFailed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredSubmitGuaranteeLevelV1 {
    Write,
    Composer,
    Submitted,
    Working,
}

impl From<SubmitGuaranteeLevel> for StoredSubmitGuaranteeLevelV1 {
    fn from(level: SubmitGuaranteeLevel) -> Self {
        match level {
            SubmitGuaranteeLevel::Write => Self::Write,
            SubmitGuaranteeLevel::Composer => Self::Composer,
            SubmitGuaranteeLevel::Submitted => Self::Submitted,
            SubmitGuaranteeLevel::Working => Self::Working,
        }
    }
}

impl From<StoredSubmitGuaranteeLevelV1> for SubmitGuaranteeLevel {
    fn from(level: StoredSubmitGuaranteeLevelV1) -> Self {
        match level {
            StoredSubmitGuaranteeLevelV1::Write => Self::Write,
            StoredSubmitGuaranteeLevelV1::Composer => Self::Composer,
            StoredSubmitGuaranteeLevelV1::Submitted => Self::Submitted,
            StoredSubmitGuaranteeLevelV1::Working => Self::Working,
        }
    }
}

impl From<&SubmitReceipt> for StoredSubmitReceiptV1 {
    fn from(receipt: &SubmitReceipt) -> Self {
        Self {
            state: receipt.state.into(),
            guarantee_level: receipt.guarantee_level.into(),
            guarantee_met: receipt.guarantee_met,
            agent_type: receipt.agent_type.clone(),
            profile_id: receipt.profile_id.clone(),
            profile_version: receipt.profile_version.clone(),
            attempts: receipt.attempts,
            evidence_rule_ids: receipt.evidence_rule_ids.clone(),
            elapsed_ms: receipt.elapsed_ms,
            polls: receipt.polls,
            cursor_before: receipt.cursor_before.clone(),
            cursor_after: receipt.cursor_after.clone(),
            idempotency_key: receipt.idempotency_key.clone(),
        }
    }
}

impl From<StoredSubmitReceiptV1> for SubmitReceipt {
    fn from(receipt: StoredSubmitReceiptV1) -> Self {
        Self {
            state: receipt.state.into(),
            guarantee_level: receipt.guarantee_level.into(),
            guarantee_met: receipt.guarantee_met,
            agent_type: receipt.agent_type,
            profile_id: receipt.profile_id,
            profile_version: receipt.profile_version,
            attempts: receipt.attempts,
            evidence_rule_ids: receipt.evidence_rule_ids,
            elapsed_ms: receipt.elapsed_ms,
            polls: receipt.polls,
            cursor_before: receipt.cursor_before,
            cursor_after: receipt.cursor_after,
            idempotency_key: receipt.idempotency_key,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct StoredHeader {
    state: i64,
    retryable_reason: Option<i64>,
    generation: i64,
    owner_nonce: [u8; OWNER_NONCE_BYTES],
    lease_expires_unix_ms: Option<i64>,
    updated_unix_ms: i64,
}

#[derive(Debug, Clone, Copy)]
struct StoreLimits {
    max_records: i64,
    max_logical_bytes: i64,
    receipt_reserve_bytes: i64,
    completed_retention_ms: i64,
    retryable_retention_ms: i64,
    eviction_batch_rows: i64,
    eviction_batches_per_admission: i64,
}

struct PreparedStorePath {
    database_path: PathBuf,
    directory_path: PathBuf,
    pinned_directory: CapDir,
}

const PRODUCTION_LIMITS: StoreLimits = StoreLimits {
    max_records: MAX_STORE_RECORDS,
    max_logical_bytes: MAX_STORE_LOGICAL_BYTES,
    receipt_reserve_bytes: UNRESOLVED_RESERVE_BYTES,
    completed_retention_ms: COMPLETED_RETENTION_MS,
    retryable_retention_ms: RETRYABLE_RETENTION_MS,
    eviction_batch_rows: EVICTION_BATCH_ROWS,
    eviction_batches_per_admission: EVICTION_BATCHES_PER_ADMISSION,
};

#[derive(Debug, Clone, Copy)]
enum StoreOpenMode {
    Create,
    Existing,
}

/// Location of the dedicated SQLite store.
#[must_use]
pub fn database_path(ft_dir: &Path) -> PathBuf {
    ft_dir.join(STORE_FILENAME)
}

/// Whether a key has the exact canonical full-digest form
/// `idem:<canonical-u64>:<64-lowercase-hex>`.
#[must_use]
pub fn is_valid_submit_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix("idem:") else {
        return false;
    };
    let Some((pane, digest)) = rest.split_once(':') else {
        return false;
    };
    let pane_ok = !pane.is_empty()
        && pane.len() <= 20
        && pane.bytes().all(|byte| byte.is_ascii_digit())
        && (pane == "0" || !pane.starts_with('0'))
        && pane.parse::<u64>().is_ok();
    let digest_ok = digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    pane_ok && digest_ok
}

fn validate_binding(binding: &SubmitIdempotencyBinding) -> Result<(), SubmitIdempotencyError> {
    if binding.caller_key().is_empty() {
        return Err(SubmitIdempotencyError::EmptyCallerKey);
    }
    if binding.caller_key().len() > MAX_CALLER_KEY_BYTES || !binding.is_canonical() {
        return Err(SubmitIdempotencyError::InvalidBinding);
    }
    let pane_matches = binding
        .key()
        .strip_prefix("idem:")
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(pane, _)| pane.parse::<u64>().ok())
        == Some(binding.pane_id());
    if is_valid_submit_key(binding.key()) && pane_matches {
        Ok(())
    } else {
        Err(SubmitIdempotencyError::InvalidBinding)
    }
}

fn now_unix_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

fn map_sqlite_error(
    error: &rusqlite::Error,
    fallback: SubmitIdempotencyError,
) -> SubmitIdempotencyError {
    match error.sqlite_error_code() {
        Some(rusqlite::ffi::ErrorCode::DatabaseBusy | rusqlite::ffi::ErrorCode::DatabaseLocked) => {
            SubmitIdempotencyError::Busy
        }
        _ => fallback,
    }
}

fn map_sqlite<T>(
    result: rusqlite::Result<T>,
    fallback: SubmitIdempotencyError,
) -> Result<T, SubmitIdempotencyError> {
    result.map_err(|error| map_sqlite_error(&error, fallback))
}

fn schema_header(conn: &Connection) -> Result<(i64, i64), SubmitIdempotencyError> {
    let application_id = map_sqlite(
        conn.query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let user_version = map_sqlite(
        conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    Ok((application_id, user_version))
}

fn validate_initialized_schema_locked(conn: &Connection) -> Result<(), SubmitIdempotencyError> {
    validate_store_schema_version_locked(conn, STORE_SCHEMA_VERSION)
}

fn validate_store_schema_version_locked(
    conn: &Connection,
    version: i64,
) -> Result<(), SubmitIdempotencyError> {
    if !matches!(version, LEGACY_STORE_SCHEMA_VERSION | STORE_SCHEMA_VERSION)
        || schema_header(conn)? != (STORE_APPLICATION_ID, version)
    {
        return Err(SubmitIdempotencyError::SchemaMismatch);
    }

    let (table_sql, index_sql, user_objects) = map_sqlite(
        conn.query_row(
            "SELECT (SELECT sql FROM main.sqlite_schema WHERE type = 'table' AND name = 'verified_submit_idempotency' COLLATE BINARY), (SELECT sql FROM main.sqlite_schema WHERE type = 'index' AND name = 'verified_submit_idempotency_request_lookup' COLLATE BINARY), (SELECT COUNT(*) FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite_%')",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    if table_sql.as_deref() != Some(CREATE_TABLE_SQL)
        || index_sql.as_deref() != Some(CREATE_INDEX_SQL)
        || user_objects
            != if version == STORE_SCHEMA_VERSION {
                3
            } else {
                2
            }
    {
        return Err(SubmitIdempotencyError::SchemaMismatch);
    }

    let (without_rowid, strict) = map_sqlite(
        conn.query_row(
            "SELECT wr, strict FROM pragma_table_list \
             WHERE schema = 'main' AND name = 'verified_submit_idempotency'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let (columns, matching_columns) = map_sqlite(
        conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE \
                 WHEN cid = 0 AND name = 'idempotency_key' AND type = 'TEXT' AND \"notnull\" = 1 AND pk = 1 AND hidden = 0 THEN 1 \
                 WHEN cid = 1 AND name = 'schema_version' AND type = 'INTEGER' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 2 AND name = 'pane_id' AND type = 'TEXT' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 3 AND name = 'request_sha256' AND type = 'TEXT' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 4 AND name = 'effect_sha256' AND type = 'TEXT' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 5 AND name = 'state' AND type = 'INTEGER' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 6 AND name = 'retryable_reason' AND type = 'INTEGER' AND \"notnull\" = 0 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 7 AND name = 'receipt_json' AND type = 'TEXT' AND \"notnull\" = 0 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 8 AND name = 'generation' AND type = 'INTEGER' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 9 AND name = 'owner_nonce' AND type = 'BLOB' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 10 AND name = 'lease_expires_unix_ms' AND type = 'INTEGER' AND \"notnull\" = 0 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 11 AND name = 'created_unix_ms' AND type = 'INTEGER' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 WHEN cid = 12 AND name = 'updated_unix_ms' AND type = 'INTEGER' AND \"notnull\" = 1 AND pk = 0 AND hidden = 0 THEN 1 \
                 ELSE 0 END), 0) \
             FROM pragma_table_xinfo('verified_submit_idempotency')",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let (triggers, foreign_keys, indexes) = map_sqlite(
        conn.query_row(
            "SELECT \
                 (SELECT COUNT(*) FROM main.sqlite_schema \
                  WHERE type = 'trigger' AND tbl_name = 'verified_submit_idempotency'), \
                 (SELECT COUNT(*) \
                  FROM pragma_foreign_key_list('verified_submit_idempotency')), \
                 (SELECT COUNT(*) FROM pragma_index_list('verified_submit_idempotency'))",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let (index_unique, index_origin, index_partial) = map_sqlite(
        conn.query_row(
            "SELECT \"unique\", origin, partial \
             FROM pragma_index_list('verified_submit_idempotency') \
             WHERE name = 'verified_submit_idempotency_request_lookup'",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let (index_columns, matching_index_columns) = map_sqlite(
        conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE \
                 WHEN seqno = 0 AND cid = 2 AND name = 'pane_id' AND \"desc\" = 0 AND coll = 'BINARY' THEN 1 \
                 WHEN seqno = 1 AND cid = 3 AND name = 'request_sha256' AND \"desc\" = 0 AND coll = 'BINARY' THEN 1 \
                 ELSE 0 END), 0) \
             FROM pragma_index_xinfo('verified_submit_idempotency_request_lookup') WHERE key = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let (pk_name, pk_unique, pk_partial) = map_sqlite(
        conn.query_row(
            "SELECT name, \"unique\", partial FROM pragma_index_list('verified_submit_idempotency') WHERE origin = 'pk'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    let (pk_columns, matching_pk_columns) = map_sqlite(
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN seqno = 0 AND cid = 0 AND name = 'idempotency_key' AND \"desc\" = 0 AND coll = 'BINARY' THEN 1 ELSE 0 END), 0) FROM pragma_index_xinfo(?1) WHERE key = 1",
            [pk_name],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    if without_rowid == 1
        && strict == 1
        && columns == 13
        && matching_columns == 13
        && index_unique == 0
        && index_origin == "c"
        && index_partial == 0
        && index_columns == 2
        && matching_index_columns == 2
        && pk_unique == 1
        && pk_partial == 0
        && pk_columns == 1
        && matching_pk_columns == 1
        && triggers == 0
        && foreign_keys == 0
        && indexes == 2
    {
        if version == STORE_SCHEMA_VERSION {
            validate_observation_schema_locked(conn)
        } else {
            Ok(())
        }
    } else {
        Err(SubmitIdempotencyError::SchemaMismatch)
    }
}

fn validate_observation_schema_locked(conn: &Connection) -> Result<(), SubmitIdempotencyError> {
    let (sql, without_rowid, strict, columns, foreign_keys, indexes) = map_sqlite(
        conn.query_row(
            "SELECT \
             (SELECT sql FROM main.sqlite_schema WHERE type = 'table' AND name = 'verified_submit_observations' COLLATE BINARY), \
             (SELECT wr FROM pragma_table_list WHERE schema = 'main' AND name = 'verified_submit_observations'), \
             (SELECT strict FROM pragma_table_list WHERE schema = 'main' AND name = 'verified_submit_observations'), \
             (SELECT COUNT(*) FROM pragma_table_xinfo('verified_submit_observations')), \
             (SELECT COUNT(*) FROM pragma_foreign_key_list('verified_submit_observations')), \
             (SELECT COUNT(*) FROM pragma_index_list('verified_submit_observations'))",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    if sql.as_deref() != Some(CREATE_OBSERVATION_TABLE_SQL)
        || without_rowid != Some(1)
        || strict != Some(1)
        || columns != 3
        || foreign_keys != 1
        || indexes != 1
    {
        return Err(SubmitIdempotencyError::SchemaMismatch);
    }
    Ok(())
}

fn validate_blank_schema(conn: &Connection) -> Result<(), SubmitIdempotencyError> {
    let objects = map_sqlite(
        conn.query_row(
            "SELECT COUNT(*) FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get::<_, i64>(0),
        ),
        SubmitIdempotencyError::SchemaMismatch,
    )?;
    if objects != 0 {
        return Err(SubmitIdempotencyError::SchemaMismatch);
    }
    Ok(())
}

fn preflight_store_schema(
    conn: &Connection,
    allow_uninitialized: bool,
) -> Result<(), SubmitIdempotencyError> {
    preflight_store_schema_observing_header(conn, allow_uninitialized, || {})
}

fn preflight_store_schema_observing_header(
    conn: &Connection,
    allow_uninitialized: bool,
    after_header: impl FnOnce(),
) -> Result<(), SubmitIdempotencyError> {
    // Header PRAGMAs and object validation must observe the same committed
    // generation. An initializer can otherwise commit between these reads,
    // making a valid blank database appear to have an incompatible schema.
    // A deferred transaction preserves the read-only preflight before WAL
    // configuration; initialization is still revalidated under IMMEDIATE.
    let snapshot = map_sqlite(
        conn.unchecked_transaction(),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let header = schema_header(&snapshot)?;
    after_header();
    match header {
        (STORE_APPLICATION_ID, STORE_SCHEMA_VERSION) => {
            validate_initialized_schema_locked(&snapshot)
        }
        (STORE_APPLICATION_ID, LEGACY_STORE_SCHEMA_VERSION) => {
            validate_store_schema_version_locked(&snapshot, LEGACY_STORE_SCHEMA_VERSION)
        }
        (0, 0) if allow_uninitialized => validate_blank_schema(&snapshot),
        _ => Err(SubmitIdempotencyError::SchemaMismatch),
    }
}

fn initialize_or_validate_schema_locked(
    conn: &Connection,
    allow_initialize: bool,
) -> Result<(), SubmitIdempotencyError> {
    let header = schema_header(conn)?;
    if header == (STORE_APPLICATION_ID, STORE_SCHEMA_VERSION) {
        return validate_initialized_schema_locked(conn);
    }
    if header == (STORE_APPLICATION_ID, LEGACY_STORE_SCHEMA_VERSION) {
        // Validate the exact old authority-bearing schema before any write.
        // The row schema and every existing receipt/claim are unchanged. Old
        // pending rows have no observation record and remain fail closed.
        validate_store_schema_version_locked(conn, LEGACY_STORE_SCHEMA_VERSION)?;
        map_sqlite(
            conn.execute_batch(CREATE_OBSERVATION_TABLE_SQL),
            SubmitIdempotencyError::ConfigurationFailed,
        )?;
        map_sqlite(
            conn.pragma_update(None, "user_version", STORE_SCHEMA_VERSION),
            SubmitIdempotencyError::ConfigurationFailed,
        )?;
        return validate_initialized_schema_locked(conn);
    }
    if header != (0, 0) || !allow_initialize {
        return Err(SubmitIdempotencyError::SchemaMismatch);
    }
    validate_blank_schema(conn)?;
    map_sqlite(
        conn.execute_batch(CREATE_TABLE_SQL),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    map_sqlite(
        conn.execute_batch(CREATE_INDEX_SQL),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    map_sqlite(
        conn.execute_batch(CREATE_OBSERVATION_TABLE_SQL),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    map_sqlite(
        conn.pragma_update(None, "application_id", STORE_APPLICATION_ID),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    map_sqlite(
        conn.pragma_update(None, "user_version", STORE_SCHEMA_VERSION),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    validate_initialized_schema_locked(conn)
}

fn normalized_absolute_path(path: &Path) -> Result<PathBuf, SubmitIdempotencyError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| SubmitIdempotencyError::DirectoryUnavailable)?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => {
                normalized.push(std::path::MAIN_SEPARATOR_STR);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(SubmitIdempotencyError::DirectoryUnavailable);
            }
            std::path::Component::Normal(name) => normalized.push(name),
        }
    }
    if normalized.as_os_str().is_empty() {
        Err(SubmitIdempotencyError::DirectoryUnavailable)
    } else {
        Ok(normalized)
    }
}

fn trusted_anchor_and_relative(
    directory: &Path,
) -> Result<(PathBuf, PathBuf), SubmitIdempotencyError> {
    // The platform temporary directory is an explicit ambient-authority anchor
    // for tests and ephemeral stores. On macOS it commonly traverses the
    // system-owned `/var` -> `/private/var` alias; components *below* the
    // trusted anchor are still opened one at a time without following links.
    let temp_anchor = normalized_absolute_path(&std::env::temp_dir())?;
    if directory.starts_with(&temp_anchor) {
        let relative = directory
            .strip_prefix(&temp_anchor)
            .map_err(|_| SubmitIdempotencyError::DirectoryUnavailable)?
            .to_path_buf();
        return Ok((temp_anchor, relative));
    }
    let root = directory
        .ancestors()
        .last()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(SubmitIdempotencyError::DirectoryUnavailable)?
        .to_path_buf();
    let relative = directory
        .strip_prefix(&root)
        .map_err(|_| SubmitIdempotencyError::DirectoryUnavailable)?
        .to_path_buf();
    Ok((root, relative))
}

fn walk_store_directory_nofollow(
    ft_dir: &Path,
    mode: StoreOpenMode,
) -> Result<Option<(PathBuf, CapDir)>, SubmitIdempotencyError> {
    let requested_directory = normalized_absolute_path(ft_dir)?;
    let (anchor, relative) = trusted_anchor_and_relative(&requested_directory)?;
    // SQLite's SQLITE_OPEN_NOFOLLOW rejects any symlink in the full filename,
    // including a trusted platform alias such as macOS /var -> /private/var.
    // Resolve only the ambient-authority anchor that the policy already trusts;
    // every caller-controlled component below it is still walked one at a time
    // with open_dir_nofollow and the pinned directory identity is revalidated
    // after SQLite opens the database.
    #[cfg(unix)]
    let sqlite_anchor =
        std::fs::canonicalize(&anchor).map_err(|_| SubmitIdempotencyError::DirectoryUnavailable)?;
    #[cfg(not(unix))]
    let sqlite_anchor = anchor;
    let directory = sqlite_anchor.join(&relative);
    let mut current = CapDir::open_ambient_dir(&sqlite_anchor, cap_std::ambient_authority())
        .map_err(|_| SubmitIdempotencyError::DirectoryUnavailable)?;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(SubmitIdempotencyError::DirectoryUnavailable);
        };
        match current.symlink_metadata(name) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(SubmitIdempotencyError::SymlinkRejected);
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(SubmitIdempotencyError::DirectoryUnavailable);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => match mode {
                StoreOpenMode::Existing => return Ok(None),
                StoreOpenMode::Create => match current.create_dir(name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(_) => return Err(SubmitIdempotencyError::DirectoryUnavailable),
                },
            },
            Err(_) => return Err(SubmitIdempotencyError::DirectoryUnavailable),
        }
        current = current
            .open_dir_nofollow(name)
            .map_err(|_| SubmitIdempotencyError::SymlinkRejected)?;
    }
    Ok(Some((directory, current)))
}

#[cfg(unix)]
fn same_directory_identity(left: &CapDir, right: &CapDir) -> bool {
    let Ok(left) = left.dir_metadata() else {
        return false;
    };
    let Ok(right) = right.dir_metadata() else {
        return false;
    };
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_directory_identity(left: &CapDir, right: &CapDir) -> bool {
    left.dir_metadata().is_ok() && right.dir_metadata().is_ok()
}

#[cfg(unix)]
fn same_file_identity(left: &CapMetadata, right: &CapMetadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file_identity(left: &CapMetadata, right: &CapMetadata) -> bool {
    left.is_file() && right.is_file()
}

fn store_leaf_metadata_nofollow(
    directory: &CapDir,
    filename: &str,
    required: bool,
) -> Result<Option<CapMetadata>, SubmitIdempotencyError> {
    match directory.symlink_metadata(filename) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(SubmitIdempotencyError::SymlinkRejected)
        }
        Ok(metadata) if !metadata.is_file() => Err(SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::LeafType,
        }),
        // A second name for a store file, such as a planted hard link, keeps
        // its contents reachable outside the pinned private directory
        // (ft-7h5da.3.5.4). Callers re-check after opening, so this holds on
        // both sides of the open.
        #[cfg(unix)]
        Ok(metadata) if metadata.nlink() > 1 => Err(SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::LeafLinkCount,
        }),
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => Ok(None),
        Err(error) => Err(SubmitIdempotencyError::OpenFailed {
            site: filesystem_open_failure_site(
                &error,
                SubmitIdempotencyOpenFailureSite::LeafMetadata,
            ),
        }),
    }
}

fn harden_opened_store_leaf(
    directory: &CapDir,
    filename: &str,
    file: &CapFile,
) -> Result<(), SubmitIdempotencyError> {
    let opened_metadata = file
        .metadata()
        .map_err(|error| SubmitIdempotencyError::OpenFailed {
            site: filesystem_open_failure_site(
                &error,
                SubmitIdempotencyOpenFailureSite::OpenedLeafMetadata,
            ),
        })?;
    if !opened_metadata.is_file() {
        return Err(SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::OpenedLeafType,
        });
    }
    #[cfg(unix)]
    if opened_metadata.permissions().mode() & 0o7777 != 0o600 {
        file.set_permissions(cap_std::fs::Permissions::from_mode(0o600))
            .map_err(|_| SubmitIdempotencyError::ConfigurationFailed)?;
    }

    let named_metadata = store_leaf_metadata_nofollow(directory, filename, true)?.ok_or(
        SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::NamedLeafMissing,
        },
    )?;
    if same_file_identity(&opened_metadata, &named_metadata) {
        Ok(())
    } else {
        Err(SubmitIdempotencyError::SymlinkRejected)
    }
}

fn harden_existing_store_leaf(
    directory: &CapDir,
    filename: &str,
    required: bool,
) -> Result<bool, SubmitIdempotencyError> {
    let Some(before_open) = store_leaf_metadata_nofollow(directory, filename, required)? else {
        return Ok(false);
    };
    let mut options = CapOpenOptions::new();
    options.read(true).write(true).follow(FollowSymlinks::No);
    let file = directory.open_with(filename, &options).map_err(|error| {
        SubmitIdempotencyError::OpenFailed {
            site: filesystem_open_failure_site(&error, SubmitIdempotencyOpenFailureSite::LeafOpen),
        }
    })?;
    let opened_metadata = file
        .metadata()
        .map_err(|error| SubmitIdempotencyError::OpenFailed {
            site: filesystem_open_failure_site(
                &error,
                SubmitIdempotencyOpenFailureSite::OpenedLeafMetadata,
            ),
        })?;
    if !same_file_identity(&before_open, &opened_metadata) {
        return Err(SubmitIdempotencyError::SymlinkRejected);
    }
    harden_opened_store_leaf(directory, filename, &file)?;
    Ok(true)
}

fn harden_optional_auxiliary_leaf(
    directory: &CapDir,
    filename: &str,
) -> Result<bool, SubmitIdempotencyError> {
    let Some(before_open) = store_leaf_metadata_nofollow(directory, filename, false)? else {
        return Ok(false);
    };
    let mut options = CapOpenOptions::new();
    options.read(true).write(true).follow(FollowSymlinks::No);
    let file = match directory.open_with(filename, &options) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(SubmitIdempotencyError::OpenFailed {
                site: filesystem_open_failure_site(
                    &error,
                    SubmitIdempotencyOpenFailureSite::AuxiliaryOpen,
                ),
            });
        }
    };
    let opened_metadata = file
        .metadata()
        .map_err(|error| SubmitIdempotencyError::OpenFailed {
            site: filesystem_open_failure_site(
                &error,
                SubmitIdempotencyOpenFailureSite::AuxiliaryMetadata,
            ),
        })?;
    if !same_file_identity(&before_open, &opened_metadata) {
        return Err(SubmitIdempotencyError::SymlinkRejected);
    }
    if !opened_metadata.is_file() {
        return Err(SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::AuxiliaryType,
        });
    }
    #[cfg(unix)]
    if opened_metadata.permissions().mode() & 0o7777 != 0o600 {
        file.set_permissions(cap_std::fs::Permissions::from_mode(0o600))
            .map_err(|_| SubmitIdempotencyError::ConfigurationFailed)?;
    }

    // SQLite may unlink a rollback journal or WAL/SHM sidecar after the first
    // no-follow observation while another connection is opening. Absence is a
    // valid terminal state for these optional leaves. A replacement that is
    // present must still match the pinned file identity or fail closed.
    let Some(named_metadata) = store_leaf_metadata_nofollow(directory, filename, false)? else {
        return Ok(false);
    };
    if same_file_identity(&opened_metadata, &named_metadata) {
        Ok(true)
    } else {
        Err(SubmitIdempotencyError::SymlinkRejected)
    }
}

#[cfg(unix)]
fn sync_new_database_leaf(
    directory: &CapDir,
    file: &CapFile,
) -> Result<(), SubmitIdempotencyError> {
    file.sync_all()
        .map_err(|_| SubmitIdempotencyError::ConfigurationFailed)?;
    directory
        .open(".")
        .and_then(|directory_file| directory_file.sync_all())
        .map_err(|_| SubmitIdempotencyError::ConfigurationFailed)
}

#[cfg(not(unix))]
fn sync_new_database_leaf(
    _directory: &CapDir,
    _file: &CapFile,
) -> Result<(), SubmitIdempotencyError> {
    Ok(())
}

fn ensure_private_database_leaf(
    directory: &CapDir,
    mode: StoreOpenMode,
) -> Result<(), SubmitIdempotencyError> {
    if harden_existing_store_leaf(directory, STORE_FILENAME, false)? {
        return Ok(());
    }
    if matches!(mode, StoreOpenMode::Existing) {
        return Err(SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::DatabaseMissing,
        });
    }

    let mut options = CapOpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.mode(0o600);
    match directory.open_with(STORE_FILENAME, &options) {
        Ok(file) => {
            harden_opened_store_leaf(directory, STORE_FILENAME, &file)?;
            // SQLite now sees an existing empty file rather than performing
            // the creation itself, so persist both the leaf and its directory
            // entry before the first authority-bearing transaction.
            sync_new_database_leaf(directory, &file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if harden_existing_store_leaf(directory, STORE_FILENAME, true)? {
                Ok(())
            } else {
                Err(SubmitIdempotencyError::OpenFailed {
                    site: SubmitIdempotencyOpenFailureSite::DatabaseIdentity,
                })
            }
        }
        Err(error) => Err(SubmitIdempotencyError::OpenFailed {
            site: filesystem_open_failure_site(
                &error,
                SubmitIdempotencyOpenFailureSite::DatabaseCreate,
            ),
        }),
    }
}

fn harden_store_auxiliary_leaves(directory: &CapDir) -> Result<(), SubmitIdempotencyError> {
    for filename in STORE_AUXILIARY_FILENAMES {
        let _present = harden_optional_auxiliary_leaf(directory, filename)?;
    }
    Ok(())
}

fn prepare_store_path(
    ft_dir: &Path,
    mode: StoreOpenMode,
) -> Result<Option<PreparedStorePath>, SubmitIdempotencyError> {
    let Some((directory_path, pinned_directory)) = walk_store_directory_nofollow(ft_dir, mode)?
    else {
        return Ok(None);
    };

    match pinned_directory.symlink_metadata(LEGACY_STORE_NAME) {
        Ok(_) => return Err(SubmitIdempotencyError::LegacyStorePresent),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(SubmitIdempotencyError::DirectoryUnavailable),
    }
    match pinned_directory.symlink_metadata(STORE_FILENAME) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(SubmitIdempotencyError::SymlinkRejected);
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(SubmitIdempotencyError::OpenFailed {
                site: SubmitIdempotencyOpenFailureSite::DatabaseType,
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if matches!(mode, StoreOpenMode::Existing) {
                return Ok(None);
            }
        }
        Err(error) => {
            return Err(SubmitIdempotencyError::OpenFailed {
                site: filesystem_open_failure_site(
                    &error,
                    SubmitIdempotencyOpenFailureSite::DatabaseMetadata,
                ),
            });
        }
    }
    for filename in STORE_AUXILIARY_FILENAMES {
        let _metadata = store_leaf_metadata_nofollow(&pinned_directory, filename, false)?;
    }
    Ok(Some(PreparedStorePath {
        database_path: database_path(&directory_path),
        directory_path,
        pinned_directory,
    }))
}

fn validate_connection_configuration(conn: &Connection) -> Result<(), SubmitIdempotencyError> {
    let journal_mode = map_sqlite(
        conn.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0)),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let synchronous = map_sqlite(
        conn.query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let fullfsync = map_sqlite(
        conn.query_row("PRAGMA fullfsync", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let checkpoint_fullfsync = map_sqlite(
        conn.query_row("PRAGMA checkpoint_fullfsync", [], |row| {
            row.get::<_, i64>(0)
        }),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let trusted_schema = map_sqlite(
        conn.query_row("PRAGMA trusted_schema", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let foreign_keys = map_sqlite(
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    let busy_timeout_ms = map_sqlite(
        conn.query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0)),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    if journal_mode.eq_ignore_ascii_case("wal")
        && synchronous == 2
        && fullfsync == 1
        && checkpoint_fullfsync == 1
        && trusted_schema == 0
        && foreign_keys == 1
        && busy_timeout_ms == i64::try_from(BUSY_TIMEOUT.as_millis()).unwrap_or(i64::MAX)
    {
        Ok(())
    } else {
        Err(SubmitIdempotencyError::ConfigurationFailed)
    }
}

fn open_store(
    ft_dir: &Path,
    mode: StoreOpenMode,
) -> Result<Option<Connection>, SubmitIdempotencyError> {
    let Some(prepared) = prepare_store_path(ft_dir, mode)? else {
        return Ok(None);
    };
    // Create the database leaf through the pinned capability with a private
    // mode before giving SQLite its path. Existing database and sidecar leaves
    // are opened without following the final component and re-hardened by file
    // handle, closing the usual permissive-umask window.
    ensure_private_database_leaf(&prepared.pinned_directory, mode)?;
    harden_store_auxiliary_leaves(&prepared.pinned_directory)?;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_FULL_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if matches!(mode, StoreOpenMode::Create) {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(&prepared.database_path, flags).map_err(|error| {
        map_sqlite_error(
            &error,
            SubmitIdempotencyError::OpenFailed {
                site: sqlite_open_failure_site(&error),
            },
        )
    })?;
    let Some((_, current_directory)) =
        walk_store_directory_nofollow(&prepared.directory_path, StoreOpenMode::Existing)?
    else {
        return Err(SubmitIdempotencyError::DirectoryUnavailable);
    };
    if !same_directory_identity(&prepared.pinned_directory, &current_directory) {
        return Err(SubmitIdempotencyError::SymlinkRejected);
    }
    // SQLite accepts a path rather than an already-open capability, so a tiny
    // same-uid namespace race remains around its database/sidecar opens. We
    // pin and revalidate the directory, use NOFOLLOW for the database leaf,
    // reject and harden all known journal leaves before and after WAL setup,
    // and validate app/schema identity before WAL may mutate an existing DB.
    match current_directory.symlink_metadata(LEGACY_STORE_NAME) {
        Ok(_) => return Err(SubmitIdempotencyError::LegacyStorePresent),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(SubmitIdempotencyError::DirectoryUnavailable),
    }
    let _database_present = harden_existing_store_leaf(&current_directory, STORE_FILENAME, true)?;
    harden_store_auxiliary_leaves(&current_directory)?;
    map_sqlite(
        conn.busy_timeout(BUSY_TIMEOUT),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    for (pragma, value) in [
        ("synchronous", "FULL"),
        ("fullfsync", "ON"),
        ("checkpoint_fullfsync", "ON"),
        ("trusted_schema", "OFF"),
        ("foreign_keys", "ON"),
    ] {
        map_sqlite(
            conn.pragma_update(None, pragma, value),
            SubmitIdempotencyError::ConfigurationFailed,
        )?;
    }
    // Reject a wrong application id, wrong version, non-empty blank-header DB,
    // or exact-schema spoof before `journal_mode=WAL` can write to it. The
    // authoritative validation still repeats under each IMMEDIATE transaction
    // to close races with another connection.
    preflight_store_schema(&conn, matches!(mode, StoreOpenMode::Create))?;
    map_sqlite(
        conn.pragma_update(None, "journal_mode", "WAL"),
        SubmitIdempotencyError::ConfigurationFailed,
    )?;
    harden_store_auxiliary_leaves(&current_directory)?;
    let Some((_, final_directory)) =
        walk_store_directory_nofollow(&prepared.directory_path, StoreOpenMode::Existing)?
    else {
        return Err(SubmitIdempotencyError::DirectoryUnavailable);
    };
    if !same_directory_identity(&prepared.pinned_directory, &final_directory) {
        return Err(SubmitIdempotencyError::SymlinkRejected);
    }
    validate_connection_configuration(&conn)?;
    Ok(Some(conn))
}

fn read_header(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
    fallback: SubmitIdempotencyError,
) -> Result<Option<StoredHeader>, SubmitIdempotencyError> {
    let row = map_sqlite(
        conn
        .query_row(
            "SELECT schema_version, length(CAST(idempotency_key AS BLOB)), substr(CAST(idempotency_key AS BLOB), 1, 91), length(CAST(pane_id AS BLOB)), substr(CAST(pane_id AS BLOB), 1, 21), length(CAST(request_sha256 AS BLOB)), substr(CAST(request_sha256 AS BLOB), 1, 65), length(CAST(effect_sha256 AS BLOB)), substr(CAST(effect_sha256 AS BLOB), 1, 65), state, retryable_reason, length(CAST(receipt_json AS BLOB)), generation, length(owner_nonce), substr(owner_nonce, 1, 33), lease_expires_unix_ms, created_unix_ms, updated_unix_ms FROM verified_submit_idempotency WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
            [binding.key()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, Vec<u8>>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                    row.get::<_, i64>(12)?,
                    row.get::<_, i64>(13)?,
                    row.get::<_, Vec<u8>>(14)?,
                    row.get::<_, Option<i64>>(15)?,
                    row.get::<_, i64>(16)?,
                    row.get::<_, i64>(17)?,
                ))
            },
        )
        .optional(),
        fallback,
    )?;
    let Some((
        schema,
        key_len,
        key,
        pane_len,
        pane,
        digest_len,
        request_digest,
        effect_len,
        effect_digest,
        state,
        reason,
        bytes,
        generation,
        nonce_len,
        nonce,
        lease_expires_unix_ms,
        created_unix_ms,
        updated_unix_ms,
    )) = row
    else {
        return Ok(None);
    };
    let expected_pane = binding.pane_id().to_string();
    if schema != RECORD_SCHEMA_VERSION
        || key_len != i64::try_from(binding.key().len()).unwrap_or(i64::MAX)
        || key != binding.key().as_bytes()
        || pane_len != i64::try_from(expected_pane.len()).unwrap_or(i64::MAX)
        || pane != expected_pane.as_bytes()
        || digest_len != 64
        || request_digest.len() != 64
        || effect_len != 64
        || effect_digest.len() != 64
        || generation < 1
        || nonce_len != OWNER_NONCE_BYTES as i64
        || nonce.len() != OWNER_NONCE_BYTES
        || created_unix_ms < 0
        || updated_unix_ms < created_unix_ms
    {
        return Err(SubmitIdempotencyError::RecordCorrupt);
    }
    if request_digest != binding.request_sha256().as_bytes()
        || effect_digest != binding.effect_sha256().as_bytes()
    {
        return Err(SubmitIdempotencyError::RequestConflict);
    }
    let shape_ok = match state {
        STATE_ACTIVE_OWNER => {
            reason.is_none()
                && bytes.is_none()
                && lease_expires_unix_ms.is_some_and(|expires| expires >= 0)
        }
        STATE_EFFECT_APPLIED_RECEIPT_PENDING | STATE_IN_DOUBT => {
            reason.is_none() && bytes.is_none() && lease_expires_unix_ms.is_none()
        }
        STATE_COMPLETED => {
            reason.is_none()
                && lease_expires_unix_ms.is_none()
                && bytes.is_some_and(|value| {
                    value >= 0
                        && usize::try_from(value).is_ok_and(|size| size <= MAX_RECEIPT_JSON_BYTES)
                })
        }
        STATE_RETRYABLE => {
            bytes.is_none()
                && lease_expires_unix_ms.is_none()
                && reason.is_some_and(|value| RetryableReason::from_db(value).is_ok())
        }
        _ => false,
    };
    if !shape_ok {
        return if bytes.is_some_and(|value| {
            usize::try_from(value).is_ok_and(|size| size > MAX_RECEIPT_JSON_BYTES)
        }) {
            Err(SubmitIdempotencyError::ReceiptOversize)
        } else {
            Err(SubmitIdempotencyError::RecordCorrupt)
        };
    }
    let has_observation: bool = map_sqlite(
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM verified_submit_observations WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY)",
            [binding.key()],
            |row| row.get(0),
        ),
        fallback,
    )?;
    if has_observation && !matches!(state, STATE_EFFECT_APPLIED_RECEIPT_PENDING | STATE_IN_DOUBT) {
        return Err(SubmitIdempotencyError::RecordCorrupt);
    }
    let owner_nonce: [u8; OWNER_NONCE_BYTES] = nonce
        .try_into()
        .map_err(|_| SubmitIdempotencyError::RecordCorrupt)?;
    Ok(Some(StoredHeader {
        state,
        retryable_reason: reason,
        generation,
        owner_nonce,
        lease_expires_unix_ms,
        updated_unix_ms,
    }))
}

fn validate_optional_field(
    value: Option<&str>,
    maximum: usize,
) -> Result<(), SubmitIdempotencyError> {
    if value.is_some_and(|field| field.len() > maximum) {
        Err(SubmitIdempotencyError::ReceiptOversize)
    } else {
        Ok(())
    }
}

fn validate_receipt(
    binding: &SubmitIdempotencyBinding,
    receipt: &SubmitReceipt,
) -> Result<(), SubmitIdempotencyError> {
    validate_optional_field(receipt.agent_type.as_deref(), MAX_RECEIPT_FIELD_BYTES)?;
    validate_optional_field(receipt.profile_id.as_deref(), MAX_RECEIPT_FIELD_BYTES)?;
    validate_optional_field(receipt.profile_version.as_deref(), MAX_RECEIPT_FIELD_BYTES)?;
    validate_optional_field(receipt.cursor_before.as_deref(), MAX_RECEIPT_CURSOR_BYTES)?;
    validate_optional_field(receipt.cursor_after.as_deref(), MAX_RECEIPT_CURSOR_BYTES)?;
    if receipt.idempotency_key.len() > MAX_CALLER_KEY_BYTES
        || receipt.evidence_rule_ids.len() > MAX_RECEIPT_EVIDENCE_ITEMS
        || receipt
            .evidence_rule_ids
            .iter()
            .any(|item| item.len() > MAX_RECEIPT_FIELD_BYTES)
    {
        return Err(SubmitIdempotencyError::ReceiptOversize);
    }
    if receipt.idempotency_key.as_bytes() != binding.caller_key().as_bytes()
        || receipt.guarantee_level != binding.guarantee_level()
        || receipt.guarantee_met
            != receipt
                .guarantee_level
                .is_met_by(receipt.state, &receipt.evidence_rule_ids)
        || matches!(
            receipt.state,
            SubmitReceiptState::PolicyDenied
                | SubmitReceiptState::RequiresApproval
                | SubmitReceiptState::SendFailed
        )
    {
        return Err(SubmitIdempotencyError::ReceiptInvalid);
    }
    Ok(())
}

fn serialize_receipt(
    binding: &SubmitIdempotencyBinding,
    receipt: &SubmitReceipt,
) -> Result<String, SubmitIdempotencyError> {
    validate_receipt(binding, receipt)?;
    let envelope = StoredReceiptEnvelopeV1 {
        schema_version: RECEIPT_SCHEMA_VERSION,
        internal_claim_key: binding.key().to_string(),
        pane_id: binding.pane_id(),
        request_sha256: binding.request_sha256().to_string(),
        effect_sha256: binding.effect_sha256().to_string(),
        receipt: receipt.into(),
    };
    let json =
        serde_json::to_string(&envelope).map_err(|_| SubmitIdempotencyError::ReceiptInvalid)?;
    if json.len() > MAX_RECEIPT_JSON_BYTES {
        return Err(SubmitIdempotencyError::ReceiptOversize);
    }
    Ok(json)
}

fn load_receipt(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
) -> Result<SubmitReceipt, SubmitIdempotencyError> {
    let (length, bytes) = map_sqlite(
        conn
        .query_row(
            "SELECT length(CAST(receipt_json AS BLOB)), substr(CAST(receipt_json AS BLOB), 1, 65537) FROM verified_submit_idempotency WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
            [binding.key()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        ),
        SubmitIdempotencyError::RecordCorrupt,
    )?;
    if length < 0 || usize::try_from(length).map_or(true, |size| size > MAX_RECEIPT_JSON_BYTES) {
        return Err(SubmitIdempotencyError::ReceiptOversize);
    }
    if bytes.len() != usize::try_from(length).map_err(|_| SubmitIdempotencyError::RecordCorrupt)? {
        return Err(SubmitIdempotencyError::RecordCorrupt);
    }
    let json = std::str::from_utf8(&bytes).map_err(|_| SubmitIdempotencyError::ReceiptInvalid)?;
    let envelope: StoredReceiptEnvelopeV1 =
        serde_json::from_str(json).map_err(|_| SubmitIdempotencyError::ReceiptInvalid)?;
    if envelope.schema_version != RECEIPT_SCHEMA_VERSION
        || envelope.internal_claim_key.as_bytes() != binding.key().as_bytes()
        || envelope.pane_id != binding.pane_id()
        || envelope.request_sha256.as_bytes() != binding.request_sha256().as_bytes()
        || envelope.effect_sha256.as_bytes() != binding.effect_sha256().as_bytes()
    {
        return Err(SubmitIdempotencyError::RecordCorrupt);
    }
    let receipt = SubmitReceipt::from(envelope.receipt);
    validate_receipt(binding, &receipt).map_err(|error| match error {
        SubmitIdempotencyError::ReceiptOversize => error,
        _ => SubmitIdempotencyError::ReceiptInvalid,
    })?;
    Ok(receipt)
}

fn fresh_owner_nonce() -> Result<[u8; OWNER_NONCE_BYTES], SubmitIdempotencyError> {
    let mut nonce = [0_u8; OWNER_NONCE_BYTES];
    let mut rng = SysRng;
    rng.try_fill_bytes(&mut nonce)
        .map_err(|_| SubmitIdempotencyError::EntropyUnavailable)?;
    Ok(nonce)
}

fn serialize_observation(
    binding: &SubmitIdempotencyBinding,
    continuation: &SubmitObservationContinuation,
) -> Result<String, SubmitIdempotencyError> {
    if !continuation.is_valid_for(binding) {
        return Err(SubmitIdempotencyError::ObservationInvalid);
    }
    let envelope = StoredObservationEnvelope {
        schema_version: OBSERVATION_SCHEMA_VERSION,
        internal_claim_key: binding.key().to_string(),
        request_sha256: binding.request_sha256().to_string(),
        effect_sha256: binding.effect_sha256().to_string(),
        continuation: continuation.clone(),
    };
    let encoded =
        serde_json::to_string(&envelope).map_err(|_| SubmitIdempotencyError::ObservationInvalid)?;
    if encoded.len() > MAX_OBSERVATION_JSON_BYTES {
        return Err(SubmitIdempotencyError::ObservationOversize);
    }
    Ok(encoded)
}

fn load_observation(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
) -> Result<Option<StoredObservation>, SubmitIdempotencyError> {
    let stored = map_sqlite(
        conn.query_row(
            "SELECT length(CAST(continuation_json AS BLOB)), substr(CAST(continuation_json AS BLOB), 1, ?2), lease_expires_unix_ms FROM verified_submit_observations WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
            // SQLite integers are i64 and rusqlite binds no usize; the
            // 144 KiB bound converts losslessly, as UNRESOLVED_RESERVE_BYTES does.
            params![binding.key(), MAX_OBSERVATION_JSON_BYTES as i64 + 1],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional(),
        SubmitIdempotencyError::RecordCorrupt,
    )?;
    let Some((length, encoded, lease_expires_unix_ms)) = stored else {
        return Ok(None);
    };
    if length <= 0
        || usize::try_from(length).is_err()
        || encoded.len() != usize::try_from(length).unwrap_or(usize::MAX)
        || encoded.len() > MAX_OBSERVATION_JSON_BYTES
    {
        return Err(SubmitIdempotencyError::ObservationOversize);
    }
    let envelope: StoredObservationEnvelope =
        serde_json::from_slice(&encoded).map_err(|_| SubmitIdempotencyError::RecordCorrupt)?;
    if envelope.schema_version != OBSERVATION_SCHEMA_VERSION
        || envelope.internal_claim_key != binding.key()
        || envelope.request_sha256 != binding.request_sha256()
        || envelope.effect_sha256 != binding.effect_sha256()
        || !envelope.continuation.is_valid_for(binding)
        || lease_expires_unix_ms < envelope.continuation.started_unix_ms
        || lease_expires_unix_ms > envelope.continuation.deadline_unix_ms
    {
        return Err(SubmitIdempotencyError::RecordCorrupt);
    }
    Ok(Some(StoredObservation {
        continuation: envelope.continuation,
        lease_expires_unix_ms,
    }))
}

fn remove_observation_locked(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
) -> Result<(), SubmitIdempotencyError> {
    map_sqlite(
        conn.execute(
            "DELETE FROM verified_submit_observations WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
            [binding.key()],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    Ok(())
}

/// Logical bytes one row charges against the byte ceiling. Parameters: ?1 the
/// per-record overhead, ?2 the completed state, ?3 the retryable state, ?4 the
/// receipt reserve every unsettled row holds.
macro_rules! logical_record_bytes_sql {
    () => {
        "(?1 + length(CAST(idempotency_key AS BLOB)) + length(CAST(pane_id AS BLOB)) + length(CAST(request_sha256 AS BLOB)) + length(CAST(effect_sha256 AS BLOB)) + length(owner_nonce) + CASE WHEN state = ?2 THEN length(CAST(receipt_json AS BLOB)) WHEN state = ?3 THEN 0 ELSE ?4 END)"
    };
}

fn store_usage(
    conn: &Connection,
    limits: StoreLimits,
) -> Result<(i64, i64), SubmitIdempotencyError> {
    map_sqlite(
        conn.query_row(
            concat!(
                "SELECT COUNT(*), COALESCE(SUM(",
                logical_record_bytes_sql!(),
                "), 0) FROM verified_submit_idempotency"
            ),
            params![
                LOGICAL_RECORD_OVERHEAD_BYTES,
                STATE_COMPLETED,
                STATE_RETRYABLE,
                limits.receipt_reserve_bytes,
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ),
        SubmitIdempotencyError::ClaimFailed,
    )
}

fn new_record_logical_bytes(
    binding: &SubmitIdempotencyBinding,
    limits: StoreLimits,
) -> Result<i64, SubmitIdempotencyError> {
    let variable = binding
        .key()
        .len()
        .checked_add(binding.pane_id().to_string().len())
        .and_then(|value| value.checked_add(binding.request_sha256().len()))
        .and_then(|value| value.checked_add(binding.effect_sha256().len()))
        .and_then(|value| value.checked_add(OWNER_NONCE_BYTES))
        .and_then(|value| i64::try_from(value).ok())
        .ok_or(SubmitIdempotencyError::CapacityExceeded)?;
    LOGICAL_RECORD_OVERHEAD_BYTES
        .checked_add(variable)
        .and_then(|value| value.checked_add(limits.receipt_reserve_bytes))
        .ok_or(SubmitIdempotencyError::CapacityExceeded)
}

fn usage_admits(
    conn: &Connection,
    limits: StoreLimits,
    added_records: i64,
    added_bytes: i64,
) -> Result<bool, SubmitIdempotencyError> {
    let (records, bytes) = store_usage(conn, limits)?;
    Ok(records
        .checked_add(added_records)
        .is_some_and(|total| total <= limits.max_records)
        && bytes
            .checked_add(added_bytes)
            .is_some_and(|total| total <= limits.max_logical_bytes))
}

/// Delete at most `limits.eviction_batch_rows` settled rows whose retention
/// horizon has passed, oldest first. It runs inside the caller's IMMEDIATE
/// transaction, so a crash, cancellation, or failed commit leaves every row in
/// place. Active, effect-applied, and in-doubt rows are never candidates, and
/// neither is the row being claimed. A backwards clock only shrinks the
/// candidate set.
fn evict_expired_settled_rows_locked(
    conn: &Connection,
    claimed_key: &str,
    limits: StoreLimits,
    now: i64,
) -> Result<usize, SubmitIdempotencyError> {
    map_sqlite(
        conn.execute(
            "DELETE FROM verified_submit_idempotency WHERE idempotency_key IN (SELECT idempotency_key FROM verified_submit_idempotency WHERE idempotency_key COLLATE BINARY <> ?1 COLLATE BINARY AND ((state = ?2 AND updated_unix_ms < ?3) OR (state = ?4 AND updated_unix_ms < ?5)) ORDER BY updated_unix_ms ASC, idempotency_key ASC LIMIT ?6)",
            params![
                claimed_key,
                STATE_COMPLETED,
                now.saturating_sub(limits.completed_retention_ms),
                STATE_RETRYABLE,
                now.saturating_sub(limits.retryable_retention_ms),
                limits.eviction_batch_rows,
            ],
        ),
        SubmitIdempotencyError::ClaimFailed,
    )
}

/// What an admission's capacity check did.
enum CapacityOutcome {
    Admitted {
        evicted: usize,
    },
    /// Still over a ceiling after `evicted` expired rows were removed.
    Refused {
        evicted: usize,
    },
}

/// Admit `added_records` and `added_bytes`, evicting expired settled rows in
/// bounded batches while the store is over a ceiling, up to
/// `limits.eviction_batches_per_admission` batches.
fn ensure_capacity_locked(
    conn: &Connection,
    claimed_key: &str,
    limits: StoreLimits,
    now: i64,
    added_records: i64,
    added_bytes: i64,
) -> Result<CapacityOutcome, SubmitIdempotencyError> {
    let mut evicted = 0_usize;
    for _ in 0..limits.eviction_batches_per_admission {
        if usage_admits(conn, limits, added_records, added_bytes)? {
            return Ok(CapacityOutcome::Admitted { evicted });
        }
        let batch = evict_expired_settled_rows_locked(conn, claimed_key, limits, now)?;
        if batch == 0 {
            return Ok(CapacityOutcome::Refused { evicted });
        }
        evicted = evicted.saturating_add(batch);
    }
    if usage_admits(conn, limits, added_records, added_bytes)? {
        Ok(CapacityOutcome::Admitted { evicted })
    } else {
        Ok(CapacityOutcome::Refused { evicted })
    }
}

/// Refuse an admission the ceiling still blocks. Rows it already evicted were
/// all past their retention horizon, so they are committed rather than rolled
/// back: otherwise a deficit larger than one admission's eviction bound would
/// refuse every later admission forever.
fn refuse_after_eviction(
    tx: rusqlite::Transaction<'_>,
    evicted: usize,
) -> Result<ClaimOutcome, SubmitIdempotencyError> {
    if evicted > 0 {
        map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
        log_evicted_rows(evicted);
    }
    Err(SubmitIdempotencyError::CapacityExceeded)
}

fn log_evicted_rows(evicted: usize) {
    if evicted > 0 {
        tracing::info!(
            evicted_rows = evicted,
            "submit idempotency store evicted settled records past their retention horizon"
        );
    }
}

fn expire_active_owner_locked(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
    header: StoredHeader,
    now: i64,
    fallback: SubmitIdempotencyError,
) -> Result<(), SubmitIdempotencyError> {
    let lease_expires = header
        .lease_expires_unix_ms
        .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
    let persisted_update = now.max(header.updated_unix_ms);
    let changed = map_sqlite(
        conn.execute(
            "UPDATE verified_submit_idempotency SET state = ?2, lease_expires_unix_ms = NULL, updated_unix_ms = ?3 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?4 AND generation = ?5 AND owner_nonce = ?6 AND lease_expires_unix_ms = ?7",
            params![
                binding.key(),
                STATE_IN_DOUBT,
                persisted_update,
                STATE_ACTIVE_OWNER,
                header.generation,
                &header.owner_nonce[..],
                lease_expires,
            ],
        ),
        fallback,
    )?;
    if changed == 1 { Ok(()) } else { Err(fallback) }
}

/// Atomically claim a request before any possible injection side effect.
///
/// A `Retryable` row is atomically re-claimed. `InDoubt` never auto-retries;
/// callers must reconcile it explicitly. `Completed` returns the original,
/// bounded receipt.
///
/// At the record or byte ceiling, admission first evicts settled rows older
/// than their retention horizon (completed receipts after 24 hours, retryable
/// denials after 1 hour) in bounded batches within the same transaction. An
/// evicted key is admitted as a new request; unresolved rows are never evicted.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] for invalid bindings, unsafe
/// paths, unsupported/corrupt stores, or failed SQLite operations.
pub fn claim(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
) -> Result<ClaimOutcome, SubmitIdempotencyError> {
    let mut backoff_ms = CLAIM_RETRY_INITIAL_BACKOFF_MS;
    for attempt in 1..=CLAIM_RETRY_MAX_ATTEMPTS {
        match claim_with_nonce_factory_limits_and_clock(
            ft_dir,
            binding,
            fresh_owner_nonce,
            PRODUCTION_LIMITS,
            now_unix_ms,
        ) {
            Err(error) if error.is_retryable() && attempt < CLAIM_RETRY_MAX_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = backoff_ms.saturating_mul(2).min(CLAIM_RETRY_MAX_BACKOFF_MS);
            }
            result => return result,
        }
    }
    unreachable!("bounded claim retry loop always returns on its final attempt")
}

#[cfg(test)]
fn claim_with_nonce_limits_and_time(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    owner_nonce: [u8; OWNER_NONCE_BYTES],
    limits: StoreLimits,
    now: i64,
) -> Result<ClaimOutcome, SubmitIdempotencyError> {
    claim_with_nonce_limits_and_clock(ft_dir, binding, owner_nonce, limits, move || now)
}

#[cfg(test)]
fn claim_with_nonce_limits_and_clock<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    owner_nonce: [u8; OWNER_NONCE_BYTES],
    limits: StoreLimits,
    clock: F,
) -> Result<ClaimOutcome, SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    claim_with_nonce_factory_limits_and_clock(
        ft_dir,
        binding,
        move || Ok(owner_nonce),
        limits,
        clock,
    )
}

fn claim_with_nonce_factory_limits_and_clock<N, F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    mut owner_nonce_factory: N,
    limits: StoreLimits,
    mut clock: F,
) -> Result<ClaimOutcome, SubmitIdempotencyError>
where
    N: FnMut() -> Result<[u8; OWNER_NONCE_BYTES], SubmitIdempotencyError>,
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    // SQLite reads a negative LIMIT as unbounded, so a malformed batch or
    // horizon must fail closed rather than evict early or without bound.
    if limits.max_records < 1
        || limits.max_logical_bytes < 1
        || limits.receipt_reserve_bytes < 1
        || limits.receipt_reserve_bytes > UNRESOLVED_RESERVE_BYTES
        || limits.eviction_batch_rows < 1
        || limits.eviction_batches_per_admission < 1
        || limits.completed_retention_ms < 0
        || limits.retryable_retention_ms < 0
    {
        return Err(SubmitIdempotencyError::CapacityExceeded);
    }
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Create)?.ok_or(SubmitIdempotencyError::OpenFailed {
            site: SubmitIdempotencyOpenFailureSite::DatabaseMissing,
        })?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::ClaimFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, true)?;
    // Stamp the lease only after path opening, PRAGMA setup, schema validation,
    // and IMMEDIATE-transaction acquisition. A slow prelude therefore cannot
    // consume the owner's lease before the authority-bearing transaction even
    // begins.
    let now = clock();
    if now < 0 {
        return Err(SubmitIdempotencyError::ClaimFailed);
    }
    match read_header(&tx, binding, SubmitIdempotencyError::ClaimFailed)? {
        None => {
            let evicted = match ensure_capacity_locked(
                &tx,
                binding.key(),
                limits,
                now,
                1,
                new_record_logical_bytes(binding, limits)?,
            )? {
                CapacityOutcome::Admitted { evicted } => evicted,
                CapacityOutcome::Refused { evicted } => return refuse_after_eviction(tx, evicted),
            };
            let owner_nonce = owner_nonce_factory()?;
            let lease_expires = now
                .checked_add(OWNER_LEASE_DURATION_MS)
                .ok_or(SubmitIdempotencyError::ClaimFailed)?;
            let changed = map_sqlite(
                tx.execute(
                "INSERT INTO verified_submit_idempotency \
                 (idempotency_key, schema_version, pane_id, request_sha256, effect_sha256, state, \
                  retryable_reason, receipt_json, generation, owner_nonce, lease_expires_unix_ms, created_unix_ms, updated_unix_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, 1, ?7, ?8, ?9, ?9)",
                params![
                    binding.key(),
                    RECORD_SCHEMA_VERSION,
                    binding.pane_id().to_string(),
                    binding.request_sha256(),
                    binding.effect_sha256(),
                    STATE_ACTIVE_OWNER,
                    &owner_nonce[..],
                    lease_expires,
                    now,
                ],
                ),
                SubmitIdempotencyError::ClaimFailed,
            )?;
            if changed != 1 {
                return Err(SubmitIdempotencyError::ClaimFailed);
            }
            map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
            log_evicted_rows(evicted);
            claim_outcome_after_commit(
                ft_dir,
                binding,
                ClaimToken {
                    generation: 1,
                    owner_nonce,
                },
                lease_expires,
                clock(),
            )
        }
        Some(header) if header.state == STATE_ACTIVE_OWNER => {
            let lease_expires = header
                .lease_expires_unix_ms
                .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
            let maximum_credible_expiry = now
                .checked_add(MAX_OWNER_LEASE_FUTURE_MS)
                .unwrap_or(i64::MAX);
            if lease_expires > now && lease_expires <= maximum_credible_expiry {
                map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
                return Ok(ClaimOutcome::InFlight);
            }
            expire_active_owner_locked(
                &tx,
                binding,
                header,
                now,
                SubmitIdempotencyError::ClaimFailed,
            )?;
            map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
            Ok(ClaimOutcome::InDoubt)
        }
        Some(header) if header.state == STATE_EFFECT_APPLIED_RECEIPT_PENDING => {
            map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
            Ok(ClaimOutcome::EffectAppliedReceiptPending)
        }
        Some(header) if header.state == STATE_IN_DOUBT => {
            map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
            Ok(ClaimOutcome::InDoubt)
        }
        Some(header) if header.state == STATE_COMPLETED => {
            let receipt = load_receipt(&tx, binding)?;
            map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
            Ok(ClaimOutcome::Completed(receipt))
        }
        Some(header) if header.state == STATE_RETRYABLE => {
            // Re-claiming turns a receipt-free row into a reserved one.
            let evicted = match ensure_capacity_locked(
                &tx,
                binding.key(),
                limits,
                now,
                0,
                limits.receipt_reserve_bytes,
            )? {
                CapacityOutcome::Admitted { evicted } => evicted,
                CapacityOutcome::Refused { evicted } => return refuse_after_eviction(tx, evicted),
            };
            let owner_nonce = owner_nonce_factory()?;
            let next_generation = header
                .generation
                .checked_add(1)
                .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
            let lease_expires = now
                .checked_add(OWNER_LEASE_DURATION_MS)
                .ok_or(SubmitIdempotencyError::ClaimFailed)?;
            let persisted_update = now.max(header.updated_unix_ms);
            let changed = map_sqlite(
                tx.execute(
                    "UPDATE verified_submit_idempotency \
                     SET state = ?2, retryable_reason = NULL, receipt_json = NULL, \
                         generation = ?3, owner_nonce = ?4, lease_expires_unix_ms = ?5, updated_unix_ms = ?6 \
                     WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?7 \
                       AND generation = ?8 AND owner_nonce = ?9",
                    params![
                        binding.key(),
                        STATE_ACTIVE_OWNER,
                        next_generation,
                        &owner_nonce[..],
                        lease_expires,
                        persisted_update,
                        STATE_RETRYABLE,
                        header.generation,
                        &header.owner_nonce[..],
                    ],
                ),
                SubmitIdempotencyError::ClaimFailed,
            )?;
            if changed != 1 {
                return Err(SubmitIdempotencyError::ClaimFailed);
            }
            map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
            log_evicted_rows(evicted);
            claim_outcome_after_commit(
                ft_dir,
                binding,
                ClaimToken {
                    generation: next_generation,
                    owner_nonce,
                },
                lease_expires,
                clock(),
            )
        }
        Some(_) => Err(SubmitIdempotencyError::RecordCorrupt),
    }
}

fn claim_outcome_after_commit(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    lease_expires: i64,
    returned_at: i64,
) -> Result<ClaimOutcome, SubmitIdempotencyError> {
    if returned_at < 0 {
        return Err(SubmitIdempotencyError::ClaimFailed);
    }
    if returned_at < lease_expires {
        return Ok(ClaimOutcome::Claimed(token));
    }
    match lookup_at(ft_dir, binding, returned_at)? {
        Some(StoredSubmitState::InDoubt) => Ok(ClaimOutcome::InDoubt),
        _ => Err(SubmitIdempotencyError::ClaimFailed),
    }
}

/// Durably attach a bounded, fully bound receipt to an owned
/// `effect_applied_receipt_pending` claim.
/// Repeating the identical completion is idempotent; conflicting or retryable
/// transitions fail closed.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] when the claim is absent,
/// malformed, not transitionable, too large, or cannot be committed.
pub fn complete(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    receipt: &SubmitReceipt,
) -> Result<(), SubmitIdempotencyError> {
    complete_with_clock(
        ft_dir,
        binding,
        token,
        receipt,
        CompletionMode::PendingOnly,
        now_unix_ms,
    )
}

/// Atomically record a confirmed injection effect and its final receipt.
///
/// Callers must already know that injection succeeded and that no further
/// observation is required to determine the receipt. A live active owner may
/// complete directly, avoiding a receipt-pending crash window. An already
/// pending claim may also complete with its original token. This operation
/// never grants permission to inject or retry an ambiguous effect.
///
/// Repeating the identical completion is idempotent, including after losing
/// the commit response. Expired active owners are fenced to `in_doubt`, and
/// stale tokens or conflicting receipts cannot replace completed authority.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] when the claim is absent,
/// malformed, not transitionable, too large, or cannot be committed.
pub fn complete_after_effect(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    receipt: &SubmitReceipt,
) -> Result<(), SubmitIdempotencyError> {
    complete_with_clock(
        ft_dir,
        binding,
        token,
        receipt,
        CompletionMode::EffectConfirmed,
        now_unix_ms,
    )
}

#[derive(Clone, Copy)]
enum CompletionMode {
    PendingOnly,
    EffectConfirmed,
}

#[cfg(test)]
fn complete_at(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    receipt: &SubmitReceipt,
    completed_at: i64,
) -> Result<(), SubmitIdempotencyError> {
    complete_with_clock(
        ft_dir,
        binding,
        token,
        receipt,
        CompletionMode::PendingOnly,
        move || completed_at,
    )
}

fn complete_with_clock<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    receipt: &SubmitReceipt,
    mode: CompletionMode,
    mut clock: F,
) -> Result<(), SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let receipt_json = serialize_receipt(binding, receipt)?;
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Existing)?.ok_or(SubmitIdempotencyError::MissingClaim)?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let completed_at = clock();
    if completed_at < 0 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    let Some(header) = read_header(&tx, binding, SubmitIdempotencyError::TransitionFailed)? else {
        return Err(SubmitIdempotencyError::MissingClaim);
    };
    if header.generation != token.generation || header.owner_nonce != token.owner_nonce {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    if header.state == STATE_COMPLETED {
        let stored = load_receipt(&tx, binding)?;
        if stored != *receipt {
            return Err(SubmitIdempotencyError::InvalidTransition);
        }
        map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        return Ok(());
    }
    match header.state {
        STATE_EFFECT_APPLIED_RECEIPT_PENDING => {
            if let Some(observation) = load_observation(&tx, binding)? {
                if completed_at < header.updated_unix_ms
                    || completed_at < observation.continuation.started_unix_ms
                    || completed_at >= observation.continuation.deadline_unix_ms
                {
                    fence_observation_locked(&tx, binding, header, completed_at)?;
                    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
                    return Err(SubmitIdempotencyError::InvalidTransition);
                }
                if completed_at >= observation.lease_expires_unix_ms {
                    return Err(SubmitIdempotencyError::InvalidTransition);
                }
            }
        }
        STATE_ACTIVE_OWNER if matches!(mode, CompletionMode::EffectConfirmed) => {
            let lease_expires = header
                .lease_expires_unix_ms
                .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
            let maximum_credible_expiry = completed_at
                .checked_add(MAX_OWNER_LEASE_FUTURE_MS)
                .unwrap_or(i64::MAX);
            if lease_expires <= completed_at || lease_expires > maximum_credible_expiry {
                retain_applied_effect_without_owner_locked(&tx, binding, header, completed_at)?;
                map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
                return Err(SubmitIdempotencyError::InvalidTransition);
            }
        }
        _ => return Err(SubmitIdempotencyError::InvalidTransition),
    }
    let persisted_update = completed_at.max(header.updated_unix_ms);
    let changed = map_sqlite(
        tx.execute(
            "UPDATE verified_submit_idempotency \
             SET state = ?2, retryable_reason = NULL, receipt_json = ?3, \
                 lease_expires_unix_ms = NULL, updated_unix_ms = ?4 \
             WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?5 \
               AND generation = ?6 AND owner_nonce = ?7 AND lease_expires_unix_ms IS ?8",
            params![
                binding.key(),
                STATE_COMPLETED,
                receipt_json,
                persisted_update,
                header.state,
                token.generation,
                &token.owner_nonce[..],
                header.lease_expires_unix_ms,
            ],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    remove_observation_locked(&tx, binding)?;
    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)
}

fn transition_from_active_owner(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    target_state: i64,
    retryable_reason: Option<RetryableReason>,
) -> Result<(), SubmitIdempotencyError> {
    transition_from_active_owner_with_clock(
        ft_dir,
        binding,
        token,
        target_state,
        retryable_reason,
        now_unix_ms,
    )
}

#[cfg(test)]
fn transition_from_active_owner_at(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    target_state: i64,
    retryable_reason: Option<RetryableReason>,
    now: i64,
) -> Result<(), SubmitIdempotencyError> {
    transition_from_active_owner_with_clock(
        ft_dir,
        binding,
        token,
        target_state,
        retryable_reason,
        move || now,
    )
}

fn transition_from_active_owner_with_clock<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    target_state: i64,
    retryable_reason: Option<RetryableReason>,
    mut clock: F,
) -> Result<(), SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Existing)?.ok_or(SubmitIdempotencyError::MissingClaim)?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    if now < 0 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    let Some(header) = read_header(&tx, binding, SubmitIdempotencyError::TransitionFailed)? else {
        return Err(SubmitIdempotencyError::MissingClaim);
    };
    if header.generation != token.generation || header.owner_nonce != token.owner_nonce {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let expected_reason = retryable_reason.map(RetryableReason::as_db);
    if header.state == target_state && header.retryable_reason == expected_reason {
        map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        return Ok(());
    }
    if header.state != STATE_ACTIVE_OWNER {
        if target_state == STATE_EFFECT_APPLIED_RECEIPT_PENDING
            && header.state == STATE_IN_DOUBT
            && load_observation(&tx, binding)?.is_none()
        {
            // A concurrent lookup may already have expired the send lease.
            // The matching owner's positive injector result still prohibits
            // abandoning this row, but must not restore completion authority.
            retain_applied_effect_without_owner_locked(&tx, binding, header, now)?;
            map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        }
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let lease_expires = header
        .lease_expires_unix_ms
        .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
    let maximum_credible_expiry = now
        .checked_add(MAX_OWNER_LEASE_FUTURE_MS)
        .unwrap_or(i64::MAX);
    if lease_expires <= now || lease_expires > maximum_credible_expiry {
        if target_state == STATE_EFFECT_APPLIED_RECEIPT_PENDING {
            retain_applied_effect_without_owner_locked(&tx, binding, header, now)?;
        } else {
            expire_active_owner_locked(
                &tx,
                binding,
                header,
                now,
                SubmitIdempotencyError::TransitionFailed,
            )?;
        }
        map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let persisted_update = now.max(header.updated_unix_ms);
    let changed = map_sqlite(
        tx.execute(
            "UPDATE verified_submit_idempotency SET state = ?2, retryable_reason = ?3, receipt_json = NULL, lease_expires_unix_ms = NULL, updated_unix_ms = ?4 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?5 AND generation = ?6 AND owner_nonce = ?7 AND lease_expires_unix_ms = ?8",
            params![
                binding.key(),
                target_state,
                expected_reason,
                persisted_update,
                STATE_ACTIVE_OWNER,
                token.generation,
                &token.owner_nonce[..],
                lease_expires,
            ],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)
}

/// Renew a live owner lease without changing its fencing generation or nonce.
/// An already-expired or implausibly future lease is fenced to `in_doubt` and
/// cannot be revived.
///
/// # Errors
/// Returns a finite error when the claim is stale, expired, malformed, or the
/// renewal cannot be committed.
pub fn renew_claim(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
) -> Result<(), SubmitIdempotencyError> {
    renew_claim_with_clock(ft_dir, binding, token, now_unix_ms)
}

#[cfg(test)]
fn renew_claim_at(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    now: i64,
) -> Result<(), SubmitIdempotencyError> {
    renew_claim_with_clock(ft_dir, binding, token, move || now)
}

fn renew_claim_with_clock<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    mut clock: F,
) -> Result<(), SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Existing)?.ok_or(SubmitIdempotencyError::MissingClaim)?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    if now < 0 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    let Some(header) = read_header(&tx, binding, SubmitIdempotencyError::TransitionFailed)? else {
        return Err(SubmitIdempotencyError::MissingClaim);
    };
    if header.generation != token.generation || header.owner_nonce != token.owner_nonce {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    if header.state != STATE_ACTIVE_OWNER {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let old_expiry = header
        .lease_expires_unix_ms
        .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
    let maximum_credible_expiry = now
        .checked_add(MAX_OWNER_LEASE_FUTURE_MS)
        .unwrap_or(i64::MAX);
    if old_expiry <= now || old_expiry > maximum_credible_expiry {
        expire_active_owner_locked(
            &tx,
            binding,
            header,
            now,
            SubmitIdempotencyError::TransitionFailed,
        )?;
        map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let new_expiry = now
        .checked_add(OWNER_LEASE_DURATION_MS)
        .ok_or(SubmitIdempotencyError::TransitionFailed)?
        .max(old_expiry);
    let persisted_update = now.max(header.updated_unix_ms);
    let changed = map_sqlite(
        tx.execute(
            "UPDATE verified_submit_idempotency SET lease_expires_unix_ms = ?2, updated_unix_ms = ?3 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?4 AND generation = ?5 AND owner_nonce = ?6 AND lease_expires_unix_ms = ?7",
            params![
                binding.key(),
                new_expiry,
                persisted_update,
                STATE_ACTIVE_OWNER,
                token.generation,
                &token.owner_nonce[..],
                old_expiry,
            ],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)
}

/// Record that the injector returned `Allowed` before any later observation,
/// audit enrichment, or receipt serialization is attempted.
///
/// # Errors
/// Returns a finite error when the token is stale or the durable transition
/// cannot be committed. An expired matching owner is revoked, but its positive
/// effect evidence is retained even though this call returns `InvalidTransition`.
pub fn mark_effect_applied_receipt_pending(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
) -> Result<(), SubmitIdempotencyError> {
    transition_from_active_owner(
        ft_dir,
        binding,
        token,
        STATE_EFFECT_APPLIED_RECEIPT_PENDING,
        None,
    )
}

/// Retain positive evidence from an expired send owner without restoring any
/// authority to finish the receipt. A plain `in_doubt` row permits operator
/// abandonment; an already-applied effect must instead remain pending until
/// explicit settlement. The revocation nonce is never returned as a token.
fn retain_applied_effect_without_owner_locked(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
    header: StoredHeader,
    now: i64,
) -> Result<(), SubmitIdempotencyError> {
    let generation = header.generation.saturating_add(1);
    let mut revoked_nonce = header.owner_nonce;
    // Even generation saturation cannot leave the old token valid. Entropy
    // is unnecessary for revocation and must not block recording the effect.
    revoked_nonce[0] ^= 1;
    let changed = map_sqlite(
        conn.execute(
            "UPDATE verified_submit_idempotency SET state = ?2, generation = ?3, owner_nonce = ?4, lease_expires_unix_ms = NULL, updated_unix_ms = ?5 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?6 AND generation = ?7 AND owner_nonce = ?8 AND lease_expires_unix_ms IS ?9",
            params![
                binding.key(),
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                generation,
                &revoked_nonce[..],
                now.max(header.updated_unix_ms),
                header.state,
                header.generation,
                &header.owner_nonce[..],
                header.lease_expires_unix_ms,
            ],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    Ok(())
}

/// Atomically fence a successful send and retain the immutable evidence needed
/// to resume observation. The existing owner receives the first short observer
/// lease. Losing this call's response is safe: an identical retry preserves the
/// original lease and deadline instead of extending either one.
///
/// # Errors
/// Returns a finite error for an invalid continuation, expired/stale send
/// owner, conflicting continuation, or a failed durable transaction.
pub fn mark_effect_applied_with_observation(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    continuation: &SubmitObservationContinuation,
) -> Result<(), SubmitIdempotencyError> {
    mark_effect_applied_with_observation_at(ft_dir, binding, token, continuation, now_unix_ms)
}

fn mark_effect_applied_with_observation_at<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    continuation: &SubmitObservationContinuation,
    mut clock: F,
) -> Result<(), SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let encoded = serialize_observation(binding, continuation)?;
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Existing)?.ok_or(SubmitIdempotencyError::MissingClaim)?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    let header = read_header(&tx, binding, SubmitIdempotencyError::TransitionFailed)?
        .ok_or(SubmitIdempotencyError::MissingClaim)?;
    if header.generation != token.generation || header.owner_nonce != token.owner_nonce {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    if header.state == STATE_EFFECT_APPLIED_RECEIPT_PENDING {
        let stored =
            load_observation(&tx, binding)?.ok_or(SubmitIdempotencyError::InvalidTransition)?;
        if stored.continuation != *continuation {
            return Err(SubmitIdempotencyError::InvalidTransition);
        }
        // An ambiguous commit retry acknowledges the original commit only;
        // completion independently enforces its lease and absolute deadline.
        return map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed);
    }
    if header.state != STATE_ACTIVE_OWNER {
        if header.state == STATE_IN_DOUBT && load_observation(&tx, binding)?.is_none() {
            retain_applied_effect_without_owner_locked(&tx, binding, header, now)?;
            map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        }
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    // A v2 sender may have acquired its claim before the larger observation
    // reserve existed. Refuse added observation bytes if the migrated store
    // exceeds the logical ceiling; the caller can retain a plain pending
    // effect fence instead. New v3 claims reserve this capacity pre-effect.
    if !usage_admits(&tx, PRODUCTION_LIMITS, 0, 0)? {
        return Err(SubmitIdempotencyError::CapacityExceeded);
    }
    let owner_expiry = header
        .lease_expires_unix_ms
        .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
    if now < header.updated_unix_ms
        || now < continuation.started_unix_ms
        || now >= continuation.deadline_unix_ms
        || owner_expiry <= now
        || owner_expiry > now.saturating_add(MAX_OWNER_LEASE_FUTURE_MS)
    {
        retain_applied_effect_without_owner_locked(&tx, binding, header, now)?;
        map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let observer_expiry = now
        .checked_add(OBSERVATION_OWNER_LEASE_DURATION_MS)
        .ok_or(SubmitIdempotencyError::ObservationInvalid)?
        .min(continuation.deadline_unix_ms);
    let changed = map_sqlite(
        tx.execute(
            "UPDATE verified_submit_idempotency SET state = ?2, lease_expires_unix_ms = NULL, updated_unix_ms = ?3 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?4 AND generation = ?5 AND owner_nonce = ?6 AND lease_expires_unix_ms = ?7",
            params![
                binding.key(),
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                now,
                STATE_ACTIVE_OWNER,
                token.generation,
                &token.owner_nonce[..],
                owner_expiry,
            ],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    map_sqlite(
        tx.execute(
            "INSERT INTO verified_submit_observations (idempotency_key, continuation_json, lease_expires_unix_ms) VALUES (?1, ?2, ?3)",
            params![binding.key(), encoded, observer_expiry],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)
}

fn fence_observation_locked(
    conn: &Connection,
    binding: &SubmitIdempotencyBinding,
    header: StoredHeader,
    now: i64,
) -> Result<(), SubmitIdempotencyError> {
    let changed = map_sqlite(
        conn.execute(
            "UPDATE verified_submit_idempotency SET state = ?2, updated_unix_ms = ?3 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?4 AND generation = ?5 AND owner_nonce = ?6",
            params![
                binding.key(),
                STATE_IN_DOUBT,
                now.max(header.updated_unix_ms),
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                header.generation,
                &header.owner_nonce[..],
            ],
        ),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    // Keep the continuation as durable evidence that the effect WAS applied.
    // InDoubt alone historically allows operator abandonment; this marker
    // prevents that path from authorizing an unintended second send.
    Ok(())
}

/// Claim only observation of a successful send whose previous observer lease
/// ended. The original canonical request binding is mandatory. Claiming a
/// continuation never changes the send into a retryable or active-send state.
///
/// # Errors
/// Returns a finite error for conflicting bindings, malformed continuation
/// data, or failed storage. An absent old continuation is `Unavailable`.
pub fn claim_observation(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
) -> Result<ObservationClaimOutcome, SubmitIdempotencyError> {
    let mut backoff_ms = CLAIM_RETRY_INITIAL_BACKOFF_MS;
    for attempt in 1..=CLAIM_RETRY_MAX_ATTEMPTS {
        match claim_observation_with_clock(ft_dir, binding, fresh_owner_nonce, now_unix_ms) {
            Err(error) if error.is_retryable() && attempt < CLAIM_RETRY_MAX_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = backoff_ms.saturating_mul(2).min(CLAIM_RETRY_MAX_BACKOFF_MS);
            }
            result => return result,
        }
    }
    unreachable!("bounded observation claim retry loop always returns")
}

fn claim_observation_with_clock<N, F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    mut nonce_factory: N,
    mut clock: F,
) -> Result<ObservationClaimOutcome, SubmitIdempotencyError>
where
    N: FnMut() -> Result<[u8; OWNER_NONCE_BYTES], SubmitIdempotencyError>,
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let Some(mut conn) = open_store(ft_dir, StoreOpenMode::Existing)? else {
        return Ok(ObservationClaimOutcome::Unavailable);
    };
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::ClaimFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    if now < 0 {
        return Err(SubmitIdempotencyError::ClaimFailed);
    }
    let Some(header) = read_header(&tx, binding, SubmitIdempotencyError::ClaimFailed)? else {
        return Ok(ObservationClaimOutcome::Unavailable);
    };
    let outcome = match header.state {
        STATE_COMPLETED => Some(ObservationClaimOutcome::Completed(load_receipt(
            &tx, binding,
        )?)),
        STATE_IN_DOUBT => Some(ObservationClaimOutcome::InDoubt),
        STATE_ACTIVE_OWNER => Some(ObservationClaimOutcome::InFlight),
        STATE_RETRYABLE => Some(ObservationClaimOutcome::Unavailable),
        STATE_EFFECT_APPLIED_RECEIPT_PENDING => None,
        _ => return Err(SubmitIdempotencyError::RecordCorrupt),
    };
    if let Some(outcome) = outcome {
        map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
        return Ok(outcome);
    }
    let Some(stored) = load_observation(&tx, binding)? else {
        map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
        return Ok(ObservationClaimOutcome::Unavailable);
    };
    if now < header.updated_unix_ms
        || now < stored.continuation.started_unix_ms
        || now >= stored.continuation.deadline_unix_ms
    {
        fence_observation_locked(&tx, binding, header, now)?;
        map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
        return Ok(ObservationClaimOutcome::Expired);
    }
    if now < stored.lease_expires_unix_ms {
        map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
        return Ok(ObservationClaimOutcome::InFlight);
    }
    let token = ClaimToken {
        generation: header
            .generation
            .checked_add(1)
            .ok_or(SubmitIdempotencyError::RecordCorrupt)?,
        owner_nonce: nonce_factory()?,
    };
    let lease_expires = now
        .checked_add(OBSERVATION_OWNER_LEASE_DURATION_MS)
        .ok_or(SubmitIdempotencyError::ClaimFailed)?
        .min(stored.continuation.deadline_unix_ms);
    let changed = map_sqlite(
        tx.execute(
            "UPDATE verified_submit_idempotency SET generation = ?2, owner_nonce = ?3, updated_unix_ms = ?4 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?5 AND generation = ?6 AND owner_nonce = ?7",
            params![
                binding.key(),
                token.generation,
                &token.owner_nonce[..],
                now,
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                header.generation,
                &header.owner_nonce[..],
            ],
        ),
        SubmitIdempotencyError::ClaimFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::ClaimFailed);
    }
    let changed = map_sqlite(
        tx.execute(
            "UPDATE verified_submit_observations SET lease_expires_unix_ms = ?2 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND lease_expires_unix_ms = ?3",
            params![binding.key(), lease_expires, stored.lease_expires_unix_ms],
        ),
        SubmitIdempotencyError::ClaimFailed,
    )?;
    if changed != 1 {
        return Err(SubmitIdempotencyError::ClaimFailed);
    }
    map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
    let returned_at = clock();
    if returned_at < now || returned_at >= lease_expires {
        // A slow durable commit must not hand out already-expired authority.
        // Preserve the pending row for a later bounded claimant; its deadline
        // remains the immutable persisted value.
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    Ok(ObservationClaimOutcome::Claimed {
        token,
        continuation: stored.continuation,
        remaining_ms: u64::try_from(lease_expires - returned_at)
            .map_err(|_| SubmitIdempotencyError::ClaimFailed)?,
    })
}

/// Release an observer lease without refunding its absolute deadline. This
/// gives a same-request replay an immediate opportunity to finish observation
/// after cooperative cancellation or a temporary read failure, while never
/// permitting another injection. An expired deadline or clock rollback
/// instead returns `InDoubt` after durably fencing the applied effect.
///
/// # Errors
/// Returns a finite error for stale authority, corrupt state, or storage.
pub fn release_observation(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
) -> Result<ObservationFinishOutcome, SubmitIdempotencyError> {
    finish_observation_ownership(ft_dir, binding, token, false, now_unix_ms)
}

/// Fence an observation whose exact pane identity or evidence can no longer
/// be established. Known-applied effects remain non-abandonable and require
/// audited settlement; this operation never turns them into resend authority.
///
/// # Errors
/// Returns a finite error for stale authority, corrupt state, or storage.
pub fn mark_observation_in_doubt(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
) -> Result<ObservationFinishOutcome, SubmitIdempotencyError> {
    finish_observation_ownership(ft_dir, binding, token, true, now_unix_ms)
}

fn finish_observation_ownership<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    in_doubt: bool,
    mut clock: F,
) -> Result<ObservationFinishOutcome, SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Existing)?.ok_or(SubmitIdempotencyError::MissingClaim)?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    let header = read_header(&tx, binding, SubmitIdempotencyError::TransitionFailed)?
        .ok_or(SubmitIdempotencyError::MissingClaim)?;
    if now < 0 || header.generation != token.generation || header.owner_nonce != token.owner_nonce {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let stored =
        load_observation(&tx, binding)?.ok_or(SubmitIdempotencyError::InvalidTransition)?;
    if header.state == STATE_IN_DOUBT {
        map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
        return Ok(ObservationFinishOutcome::InDoubt);
    }
    if header.state != STATE_EFFECT_APPLIED_RECEIPT_PENDING {
        return Err(SubmitIdempotencyError::InvalidTransition);
    }
    let outcome = if in_doubt
        || now < header.updated_unix_ms
        || now < stored.continuation.started_unix_ms
        || now >= stored.continuation.deadline_unix_ms
    {
        fence_observation_locked(&tx, binding, header, now)?;
        ObservationFinishOutcome::InDoubt
    } else {
        map_sqlite(
            tx.execute(
                "UPDATE verified_submit_observations SET lease_expires_unix_ms = ?2 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
                params![binding.key(), now],
            ),
            SubmitIdempotencyError::TransitionFailed,
        )?;
        map_sqlite(
            tx.execute(
                "UPDATE verified_submit_idempotency SET updated_unix_ms = ?2 WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
                params![binding.key(), now],
            ),
            SubmitIdempotencyError::TransitionFailed,
        )?;
        ObservationFinishOutcome::Released
    };
    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
    Ok(outcome)
}

/// Record an injector/backend error whose pane-write outcome is ambiguous.
///
/// # Errors
/// Returns a finite error when the token is stale or the durable transition
/// cannot be committed.
pub fn mark_in_doubt(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
) -> Result<(), SubmitIdempotencyError> {
    transition_from_active_owner(ft_dir, binding, token, STATE_IN_DOUBT, None)
}

/// Mark a proven pre-effect denial as retryable. This transition must never be
/// used for an injector/backend error because that error may follow a write.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] when the claim is absent,
/// malformed, not transitionable, or cannot be committed.
pub fn mark_retryable(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    token: ClaimToken,
    reason: RetryableReason,
) -> Result<(), SubmitIdempotencyError> {
    transition_from_active_owner(ft_dir, binding, token, STATE_RETRYABLE, Some(reason))
}

/// Inspect a bound claim without changing its state.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] when the binding/store/record is
/// invalid or the read transaction fails.
pub fn lookup(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
) -> Result<Option<StoredSubmitState>, SubmitIdempotencyError> {
    lookup_with_clock(ft_dir, binding, now_unix_ms)
}

fn lookup_at(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    now: i64,
) -> Result<Option<StoredSubmitState>, SubmitIdempotencyError> {
    lookup_with_clock(ft_dir, binding, move || now)
}

fn lookup_with_clock<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    mut clock: F,
) -> Result<Option<StoredSubmitState>, SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let Some(mut conn) = open_store(ft_dir, StoreOpenMode::Existing)? else {
        return Ok(None);
    };
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::ClaimFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    if now < 0 {
        return Err(SubmitIdempotencyError::ClaimFailed);
    }
    let state = match read_header(&tx, binding, SubmitIdempotencyError::ClaimFailed)? {
        None => None,
        Some(header) if header.state == STATE_ACTIVE_OWNER => {
            let lease_expires = header
                .lease_expires_unix_ms
                .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
            let maximum_credible_expiry = now
                .checked_add(MAX_OWNER_LEASE_FUTURE_MS)
                .unwrap_or(i64::MAX);
            if lease_expires > now && lease_expires <= maximum_credible_expiry {
                Some(StoredSubmitState::ActiveOwner)
            } else {
                expire_active_owner_locked(
                    &tx,
                    binding,
                    header,
                    now,
                    SubmitIdempotencyError::ClaimFailed,
                )?;
                Some(StoredSubmitState::InDoubt)
            }
        }
        Some(header) if header.state == STATE_EFFECT_APPLIED_RECEIPT_PENDING => {
            Some(StoredSubmitState::EffectAppliedReceiptPending)
        }
        Some(header) if header.state == STATE_IN_DOUBT => Some(StoredSubmitState::InDoubt),
        Some(header) if header.state == STATE_COMPLETED => {
            Some(StoredSubmitState::Completed(load_receipt(&tx, binding)?))
        }
        Some(header) if header.state == STATE_RETRYABLE => {
            let reason = header
                .retryable_reason
                .ok_or(SubmitIdempotencyError::RecordCorrupt)
                .and_then(RetryableReason::from_db)?;
            Some(StoredSubmitState::Retryable(reason))
        }
        Some(_) => return Err(SubmitIdempotencyError::RecordCorrupt),
    };
    map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
    Ok(state)
}

/// Evidence rule on the receipt [`reconcile`] writes when it settles a claim.
pub const RECONCILED_EVIDENCE_RULE_ID: &str = "submit_idempotency.operator_reconciled";

/// How an operator resolves a claim automatic replay cannot settle: an
/// in-doubt outcome, a receipt still pending after an applied effect, or an
/// owner whose lease expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitReconciliation {
    /// Close the claim with a completed, unverified receipt. Replays return
    /// it and never resend; it then ages out like any completed receipt.
    Settle,
    /// Free the caller key so the same request can be sent again. Refused
    /// when the injector already reported the write as applied, because a
    /// resend would duplicate it.
    Abandon,
}

/// What [`reconcile`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The claim now holds this completed receipt.
    Settled(SubmitReceipt),
    /// The claim was removed; the caller key is unused again.
    Abandoned,
}

/// Settle or abandon an unresolved claim (ft-7h5da.3.5.1). The binding must
/// match the original request exactly. A live owner, a completed or
/// retryable claim, and abandoning an applied effect are refused with
/// [`SubmitIdempotencyError::InvalidTransition`]. Callers own the policy
/// check and the audit record.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] when the claim is absent,
/// conflicts with the binding, is not unresolved, or cannot be committed.
pub fn reconcile(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    resolution: SubmitReconciliation,
) -> Result<ReconcileOutcome, SubmitIdempotencyError> {
    reconcile_with_clock(ft_dir, binding, resolution, now_unix_ms)
}

fn reconciled_receipt(binding: &SubmitIdempotencyBinding) -> SubmitReceipt {
    let evidence_rule_ids = vec![RECONCILED_EVIDENCE_RULE_ID.to_string()];
    let guarantee_level = binding.guarantee_level();
    SubmitReceipt {
        state: SubmitReceiptState::VerificationUnavailable,
        guarantee_level,
        guarantee_met: guarantee_level.is_met_by(
            SubmitReceiptState::VerificationUnavailable,
            &evidence_rule_ids,
        ),
        agent_type: None,
        profile_id: None,
        profile_version: None,
        attempts: 1,
        evidence_rule_ids,
        elapsed_ms: 0,
        polls: 0,
        cursor_before: None,
        cursor_after: None,
        idempotency_key: binding.caller_key().to_string(),
    }
}

fn reconcile_with_clock<F>(
    ft_dir: &Path,
    binding: &SubmitIdempotencyBinding,
    resolution: SubmitReconciliation,
    mut clock: F,
) -> Result<ReconcileOutcome, SubmitIdempotencyError>
where
    F: FnMut() -> i64,
{
    validate_binding(binding)?;
    let mut conn =
        open_store(ft_dir, StoreOpenMode::Existing)?.ok_or(SubmitIdempotencyError::MissingClaim)?;
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Immediate),
        SubmitIdempotencyError::TransitionFailed,
    )?;
    initialize_or_validate_schema_locked(&tx, false)?;
    let now = clock();
    if now < 0 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    let Some(header) = read_header(&tx, binding, SubmitIdempotencyError::TransitionFailed)? else {
        return Err(SubmitIdempotencyError::MissingClaim);
    };
    let effect_applied = match header.state {
        STATE_EFFECT_APPLIED_RECEIPT_PENDING => true,
        STATE_IN_DOUBT => load_observation(&tx, binding)?.is_some(),
        STATE_ACTIVE_OWNER => {
            let lease_expires = header
                .lease_expires_unix_ms
                .ok_or(SubmitIdempotencyError::RecordCorrupt)?;
            let maximum_credible_expiry = now
                .checked_add(MAX_OWNER_LEASE_FUTURE_MS)
                .unwrap_or(i64::MAX);
            if lease_expires > now && lease_expires <= maximum_credible_expiry {
                // A live owner may still finish; reconciling would race it.
                return Err(SubmitIdempotencyError::InvalidTransition);
            }
            false
        }
        _ => return Err(SubmitIdempotencyError::InvalidTransition),
    };
    let (changed, outcome) = match resolution {
        SubmitReconciliation::Abandon => {
            if effect_applied {
                return Err(SubmitIdempotencyError::InvalidTransition);
            }
            let changed = map_sqlite(
                tx.execute(
                    "DELETE FROM verified_submit_idempotency \
                     WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?2 \
                       AND generation = ?3 AND owner_nonce = ?4",
                    params![
                        binding.key(),
                        header.state,
                        header.generation,
                        &header.owner_nonce[..],
                    ],
                ),
                SubmitIdempotencyError::TransitionFailed,
            )?;
            (changed, ReconcileOutcome::Abandoned)
        }
        SubmitReconciliation::Settle => {
            let receipt = reconciled_receipt(binding);
            let receipt_json = serialize_receipt(binding, &receipt)?;
            let changed = map_sqlite(
                tx.execute(
                    "UPDATE verified_submit_idempotency \
                     SET state = ?2, retryable_reason = NULL, receipt_json = ?3, \
                         lease_expires_unix_ms = NULL, updated_unix_ms = ?4 \
                     WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY AND state = ?5 \
                       AND generation = ?6 AND owner_nonce = ?7",
                    params![
                        binding.key(),
                        STATE_COMPLETED,
                        receipt_json,
                        now.max(header.updated_unix_ms),
                        header.state,
                        header.generation,
                        &header.owner_nonce[..],
                    ],
                ),
                SubmitIdempotencyError::TransitionFailed,
            )?;
            (changed, ReconcileOutcome::Settled(receipt))
        }
    };
    if changed != 1 {
        return Err(SubmitIdempotencyError::TransitionFailed);
    }
    remove_observation_locked(&tx, binding)?;
    map_sqlite(tx.commit(), SubmitIdempotencyError::TransitionFailed)?;
    Ok(outcome)
}

/// Logical bytes of the largest new reserved record: the schema caps keys at
/// 90 bytes and pane ids at 20 digits.
const MAX_NEW_RECORD_LOGICAL_BYTES: i64 = LOGICAL_RECORD_OVERHEAD_BYTES
    + 90
    + 20
    + 64
    + 64
    + OWNER_NONCE_BYTES as i64
    + UNRESOLVED_RESERVE_BYTES;

/// Per-state row count, oldest update, logical bytes, and the rows (and their
/// bytes) already past their retention horizon. ?1-?4 as in
/// `logical_record_bytes_sql!`; ?5 and ?6 are the completed and retryable
/// eviction cutoffs, matching `evict_expired_settled_rows_locked`.
const CENSUS_SQL: &str = concat!(
    "SELECT state, COUNT(*), MIN(updated_unix_ms), COALESCE(SUM(",
    logical_record_bytes_sql!(),
    "), 0), COALESCE(SUM(CASE WHEN (state = ?2 AND updated_unix_ms < ?5) OR (state = ?3 AND updated_unix_ms < ?6) THEN 1 ELSE 0 END), 0), COALESCE(SUM(CASE WHEN (state = ?2 AND updated_unix_ms < ?5) OR (state = ?3 AND updated_unix_ms < ?6) THEN ",
    logical_record_bytes_sql!(),
    " ELSE 0 END), 0) FROM verified_submit_idempotency GROUP BY state"
);

/// Content-free occupancy of the store for health surfaces: counts and byte
/// totals only, never keys, panes, or receipts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubmitIdempotencyCensus {
    pub active_owner: u64,
    pub effect_applied_receipt_pending: u64,
    pub in_doubt: u64,
    pub completed: u64,
    pub retryable: u64,
    /// Logical bytes charged against the byte ceiling.
    pub logical_bytes: u64,
    /// Settled rows already past their retention horizon, which pressured
    /// admissions may evict, and the logical bytes they hold.
    pub evictable_records: u64,
    pub evictable_logical_bytes: u64,
    /// Last update of the oldest active, effect-applied, or in-doubt row.
    pub oldest_unresolved_updated_unix_ms: Option<i64>,
    pub max_records: u64,
    pub max_logical_bytes: u64,
}

impl SubmitIdempotencyCensus {
    #[must_use]
    pub const fn records(&self) -> u64 {
        self.active_owner
            .saturating_add(self.effect_applied_receipt_pending)
            .saturating_add(self.in_doubt)
            .saturating_add(self.completed)
            .saturating_add(self.retryable)
    }

    /// Rows that are never evicted: active, effect-applied, and in-doubt.
    #[must_use]
    pub const fn unresolved(&self) -> u64 {
        self.active_owner
            .saturating_add(self.effect_applied_receipt_pending)
            .saturating_add(self.in_doubt)
    }

    /// Rows eviction cannot reclaim now: unresolved authority plus settled
    /// rows still inside their retention horizon.
    #[must_use]
    pub const fn pinned_records(&self) -> u64 {
        self.records().saturating_sub(self.evictable_records)
    }

    #[must_use]
    pub const fn pinned_logical_bytes(&self) -> u64 {
        self.logical_bytes
            .saturating_sub(self.evictable_logical_bytes)
    }

    /// Whether a new caller key fits once every evictable row is reclaimed.
    /// When false, new verified sends fail with `capacity_exceeded`.
    #[must_use]
    pub const fn admits_new_key(&self) -> bool {
        self.pinned_records() < self.max_records
            && self
                .pinned_logical_bytes()
                .saturating_add(MAX_NEW_RECORD_LOGICAL_BYTES as u64)
                <= self.max_logical_bytes
    }
}

/// Occupancy census, or `None` when no store exists yet. It never creates the
/// store, changes no record, and takes no write lock; like every store open it
/// re-hardens the permissions of the store's own files.
///
/// # Errors
/// Returns a finite [`SubmitIdempotencyError`] for unsafe paths, a foreign or
/// corrupt schema, or a malformed row.
pub fn census(ft_dir: &Path) -> Result<Option<SubmitIdempotencyCensus>, SubmitIdempotencyError> {
    census_with_limits_at(ft_dir, PRODUCTION_LIMITS, now_unix_ms())
}

/// The last census the watcher published for `/metrics`, with when it was
/// taken (epoch ms). Process state, like the verified-submit receipt
/// counters: the store is read periodically by the watcher, never by a
/// scrape.
static PUBLISHED_CENSUS: Mutex<Option<(SubmitIdempotencyCensus, i64)>> = Mutex::new(None);

/// Publish the watcher's latest census for `/metrics`; `None` withdraws it
/// (the store could not be read, so stale numbers must not be exported).
pub fn publish_census(census: Option<SubmitIdempotencyCensus>) {
    *PUBLISHED_CENSUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = census.map(|census| (census, now_unix_ms()));
}

/// The census most recently published by [`publish_census`] and when it was
/// taken (epoch ms), so a scrape can tell a stalled census from a fresh one.
#[must_use]
pub fn published_census() -> Option<(SubmitIdempotencyCensus, i64)> {
    *PUBLISHED_CENSUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn census_with_limits_at(
    ft_dir: &Path,
    limits: StoreLimits,
    now: i64,
) -> Result<Option<SubmitIdempotencyCensus>, SubmitIdempotencyError> {
    let Some(mut conn) = open_store(ft_dir, StoreOpenMode::Existing)? else {
        return Ok(None);
    };
    let mut census = SubmitIdempotencyCensus {
        max_records: u64::try_from(limits.max_records)
            .map_err(|_| SubmitIdempotencyError::CapacityExceeded)?,
        max_logical_bytes: u64::try_from(limits.max_logical_bytes)
            .map_err(|_| SubmitIdempotencyError::CapacityExceeded)?,
        ..SubmitIdempotencyCensus::default()
    };
    let tx = map_sqlite(
        conn.transaction_with_behavior(TransactionBehavior::Deferred),
        SubmitIdempotencyError::ClaimFailed,
    )?;
    match schema_header(&tx)? {
        (STORE_APPLICATION_ID, STORE_SCHEMA_VERSION) => validate_initialized_schema_locked(&tx)?,
        (STORE_APPLICATION_ID, LEGACY_STORE_SCHEMA_VERSION) => {
            validate_store_schema_version_locked(&tx, LEGACY_STORE_SCHEMA_VERSION)?;
        }
        // A claim that failed before initializing leaves a blank database.
        (0, 0) => {
            validate_blank_schema(&tx)?;
            return Ok(Some(census));
        }
        _ => return Err(SubmitIdempotencyError::SchemaMismatch),
    }
    let rows = {
        let mut statement =
            map_sqlite(tx.prepare(CENSUS_SQL), SubmitIdempotencyError::ClaimFailed)?;
        let mapped = map_sqlite(
            statement.query_map(
                params![
                    LOGICAL_RECORD_OVERHEAD_BYTES,
                    STATE_COMPLETED,
                    STATE_RETRYABLE,
                    limits.receipt_reserve_bytes,
                    now.saturating_sub(limits.completed_retention_ms),
                    now.saturating_sub(limits.retryable_retention_ms),
                ],
                |row| {
                    Ok([
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                    ])
                },
            ),
            SubmitIdempotencyError::ClaimFailed,
        )?;
        map_sqlite(
            mapped.collect::<Result<Vec<_>, _>>(),
            SubmitIdempotencyError::ClaimFailed,
        )?
    };
    let non_negative =
        |value: i64| u64::try_from(value).map_err(|_| SubmitIdempotencyError::RecordCorrupt);
    for [
        state,
        count,
        oldest_update,
        bytes,
        evictable,
        evictable_bytes,
    ] in rows
    {
        let count = non_negative(count)?;
        match state {
            STATE_ACTIVE_OWNER => census.active_owner = count,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING => census.effect_applied_receipt_pending = count,
            STATE_IN_DOUBT => census.in_doubt = count,
            STATE_COMPLETED => census.completed = count,
            STATE_RETRYABLE => census.retryable = count,
            _ => return Err(SubmitIdempotencyError::RecordCorrupt),
        }
        if matches!(
            state,
            STATE_ACTIVE_OWNER | STATE_EFFECT_APPLIED_RECEIPT_PENDING | STATE_IN_DOUBT
        ) {
            census.oldest_unresolved_updated_unix_ms = Some(
                census
                    .oldest_unresolved_updated_unix_ms
                    .map_or(oldest_update, |oldest| oldest.min(oldest_update)),
            );
        }
        census.logical_bytes = census.logical_bytes.saturating_add(non_negative(bytes)?);
        census.evictable_records = census
            .evictable_records
            .saturating_add(non_negative(evictable)?);
        census.evictable_logical_bytes = census
            .evictable_logical_bytes
            .saturating_add(non_negative(evictable_bytes)?);
    }
    map_sqlite(tx.commit(), SubmitIdempotencyError::ClaimFailed)?;
    Ok(Some(census))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::robot_types::{SubmitGuaranteeLevel, SubmitReceiptState};
    use crate::verified_submit::{SubmitIdempotencyRequest, idempotency_binding};
    use std::sync::{Arc, Barrier};

    fn binding(pane_id: u64, suffix: &str) -> SubmitIdempotencyBinding {
        idempotency_binding(SubmitIdempotencyRequest {
            pane_id,
            text: "deploy now",
            caller_key: suffix,
            guarantee_level: SubmitGuaranteeLevel::Submitted,
            wait_for: None,
            wait_for_regex: false,
            timeout_secs: 30,
        })
    }

    fn receipt(binding: &SubmitIdempotencyBinding, state: SubmitReceiptState) -> SubmitReceipt {
        let evidence_rule_ids = vec!["submit_profile:codex.default:submitted:0".to_string()];
        SubmitReceipt {
            state,
            guarantee_level: SubmitGuaranteeLevel::Submitted,
            guarantee_met: SubmitGuaranteeLevel::Submitted.is_met_by(state, &evidence_rule_ids),
            agent_type: Some("codex".to_string()),
            profile_id: Some("codex.default".to_string()),
            profile_version: Some("1".to_string()),
            attempts: 1,
            evidence_rule_ids,
            elapsed_ms: 42,
            polls: 1,
            cursor_before: None,
            cursor_after: None,
            idempotency_key: binding.caller_key().to_string(),
        }
    }

    fn complete_owned(
        ft_dir: &Path,
        binding: &SubmitIdempotencyBinding,
        token: ClaimToken,
        receipt: &SubmitReceipt,
    ) {
        mark_effect_applied_receipt_pending(ft_dir, binding, token).expect("mark effect applied");
        complete(ft_dir, binding, token, receipt).expect("complete receipt");
    }

    fn raw_connection(ft_dir: &Path) -> Connection {
        Connection::open(database_path(ft_dir)).expect("open test store")
    }

    fn persisted_updated_at(ft_dir: &Path, binding: &SubmitIdempotencyBinding) -> i64 {
        raw_connection(ft_dir)
            .query_row(
                "SELECT updated_unix_ms FROM verified_submit_idempotency WHERE idempotency_key = ?1",
                [binding.key()],
                |row| row.get(0),
            )
            .expect("read persisted update timestamp")
    }

    fn claim_token(ft_dir: &Path, binding: &SubmitIdempotencyBinding) -> ClaimToken {
        match claim(ft_dir, binding).expect("claim") {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected a fresh claim, got {other:?}"),
        }
    }

    fn observation(
        binding: &SubmitIdempotencyBinding,
        started_unix_ms: i64,
    ) -> SubmitObservationContinuation {
        SubmitObservationContinuation {
            baseline: crate::verified_submit::prepare_verified_submit_baseline(
                binding.pane_id(),
                binding.outbound_text(),
                crate::patterns::AgentType::Codex,
                None,
                Some("private pre-send pane contents"),
                None,
            )
            .expect("bounded baseline"),
            pane_identity: MuxPaneIdentity {
                session_incarnation: [1; 16],
                durable_pane_id: [2; 16],
                pane_registration: [3; 16],
            },
            audit_action_id: Some(17),
            started_unix_ms,
            deadline_unix_ms: started_unix_ms + 60_000,
        }
    }

    fn pending_observation_at(
        ft_dir: &Path,
        binding: &SubmitIdempotencyBinding,
        now: i64,
    ) -> (ClaimToken, SubmitObservationContinuation) {
        let ClaimOutcome::Claimed(token) = claim_with_nonce_limits_and_time(
            ft_dir,
            binding,
            [7; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            now,
        )
        .expect("initial send claim") else {
            panic!("fresh send owner expected");
        };
        let continuation = observation(binding, now);
        mark_effect_applied_with_observation_at(ft_dir, binding, token, &continuation, || now)
            .expect("atomic effect fence and continuation");
        (token, continuation)
    }

    fn recover_observation_at(
        ft_dir: &Path,
        binding: &SubmitIdempotencyBinding,
        now: i64,
    ) -> Result<ObservationClaimOutcome, SubmitIdempotencyError> {
        claim_observation_with_clock(ft_dir, binding, || Ok([9; OWNER_NONCE_BYTES]), || now)
    }

    #[test]
    fn observation_reopens_without_plaintext_and_fences_original_sender() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(41, "private-caller-nonce");
        let (original, continuation) = pending_observation_at(dir.path(), &binding, 1_000);
        let encoded: String = raw_connection(dir.path())
            .query_row(
                "SELECT continuation_json FROM verified_submit_observations",
                [],
                |row| row.get(0),
            )
            .expect("read retained continuation from fresh connection");
        for private in [
            binding.outbound_text(),
            binding.caller_key(),
            "private pre-send",
        ] {
            assert!(
                !encoded.contains(private),
                "private input must never persist"
            );
        }
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [8; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                20_000,
            ),
            Ok(ClaimOutcome::EffectAppliedReceiptPending),
            "even an expired observer is never a new send claim"
        );
        let ObservationClaimOutcome::Claimed {
            token,
            continuation: recovered,
            remaining_ms,
        } = recover_observation_at(dir.path(), &binding, 20_000).expect("recover observer")
        else {
            panic!("observer takeover expected");
        };
        assert_eq!(recovered, continuation);
        assert_eq!(remaining_ms, 15_000);
        assert_ne!(token, original);
        let submitted = receipt(&binding, SubmitReceiptState::Submitted);
        assert_eq!(
            complete_at(dir.path(), &binding, original, &submitted, 20_001),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        complete_at(dir.path(), &binding, token, &submitted, 20_001)
            .expect("new observer completes exact receipt");
        complete_at(dir.path(), &binding, token, &submitted, 90_000)
            .expect("lost completion response remains idempotent after deadline");
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 90_000),
            Ok(ObservationClaimOutcome::Completed(submitted))
        );
        let remaining: i64 = raw_connection(dir.path())
            .query_row(
                "SELECT COUNT(*) FROM verified_submit_observations",
                [],
                |row| row.get(0),
            )
            .expect("continuation cleanup");
        assert_eq!(remaining, 0);
    }

    #[test]
    fn observation_mark_retry_never_renews_lease_or_changes_evidence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(42, "ambiguous-mark-response");
        let (token, continuation) = pending_observation_at(dir.path(), &binding, 1_000);
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 15_999),
            Ok(ObservationClaimOutcome::InFlight)
        );
        mark_effect_applied_with_observation_at(dir.path(), &binding, token, &continuation, || {
            15_999
        })
        .expect("identical retry");
        let mut changed = continuation.clone();
        changed.deadline_unix_ms += 1;
        assert_eq!(
            mark_effect_applied_with_observation_at(dir.path(), &binding, token, &changed, || {
                15_999
            },),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert!(matches!(
            recover_observation_at(dir.path(), &binding, 16_000),
            Ok(ObservationClaimOutcome::Claimed { .. })
        ));
    }

    #[test]
    fn released_observation_is_immediately_claimable_without_deadline_refund() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(43, "cooperative-cancel");
        let (token, continuation) = pending_observation_at(dir.path(), &binding, 1_000);
        assert_eq!(
            finish_observation_ownership(dir.path(), &binding, token, false, || 2_000),
            Ok(ObservationFinishOutcome::Released)
        );
        let ObservationClaimOutcome::Claimed {
            token: next,
            continuation: resumed,
            ..
        } = recover_observation_at(dir.path(), &binding, 2_000).expect("immediate recovery")
        else {
            panic!("released observer must be claimable");
        };
        assert_eq!(resumed.deadline_unix_ms, continuation.deadline_unix_ms);
        assert_eq!(
            finish_observation_ownership(dir.path(), &binding, token, false, || 2_001),
            Err(SubmitIdempotencyError::InvalidTransition),
            "stale cancellation cannot release a successor"
        );
        assert_eq!(
            finish_observation_ownership(dir.path(), &binding, next, false, || 60_999),
            Ok(ObservationFinishOutcome::Released),
            "late release preserves the final millisecond"
        );
        let ObservationClaimOutcome::Claimed { remaining_ms, .. } =
            recover_observation_at(dir.path(), &binding, 60_999).expect("last bounded observer")
        else {
            panic!("one remaining millisecond");
        };
        assert_eq!(remaining_ms, 1);
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 61_000),
            Ok(ObservationClaimOutcome::Expired)
        );
    }

    #[test]
    fn releasing_expired_observer_lease_preserves_recovery_but_never_send_authority() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(43, "observer-timeout");
        let (token, continuation) = pending_observation_at(dir.path(), &binding, 1_000);
        assert_eq!(
            finish_observation_ownership(dir.path(), &binding, token, false, || 16_001),
            Ok(ObservationFinishOutcome::Released),
            "a per-observer timeout does not exhaust the absolute recovery window"
        );
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [8; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                16_001,
            ),
            Ok(ClaimOutcome::EffectAppliedReceiptPending),
            "releasing observation never authorizes another send"
        );
        let ObservationClaimOutcome::Claimed {
            token: next,
            continuation: recovered,
            remaining_ms,
        } = recover_observation_at(dir.path(), &binding, 16_001).expect("recovery after timeout")
        else {
            panic!("the original recovery window is still open");
        };
        assert_ne!(next, token);
        assert_eq!(recovered, continuation);
        assert_eq!(remaining_ms, 15_000);
        assert_eq!(
            finish_observation_ownership(dir.path(), &binding, token, false, || 16_002),
            Err(SubmitIdempotencyError::InvalidTransition),
            "the interrupted observer cannot release its successor"
        );
    }

    #[test]
    fn observation_release_reports_deadline_and_clock_fences_durably() {
        for now in [999, 61_000, 61_001] {
            let dir = tempfile::tempdir().expect("tempdir");
            let binding = binding(43, "release-fenced-observation");
            let (token, _) = pending_observation_at(dir.path(), &binding, 1_000);
            assert_eq!(
                finish_observation_ownership(dir.path(), &binding, token, false, || now),
                Ok(ObservationFinishOutcome::InDoubt),
                "release must report the durable fence at time {now}"
            );
            assert_eq!(
                finish_observation_ownership(dir.path(), &binding, token, false, || now),
                Ok(ObservationFinishOutcome::InDoubt),
                "an ambiguous release response remains idempotent after fencing"
            );
            assert_eq!(
                lookup_at(dir.path(), &binding, now.max(1_000)),
                Ok(Some(StoredSubmitState::InDoubt))
            );
            assert_eq!(
                recover_observation_at(dir.path(), &binding, now.max(1_000)),
                Ok(ObservationClaimOutcome::InDoubt)
            );
            assert_eq!(
                reconcile_with_clock(
                    dir.path(),
                    &binding,
                    SubmitReconciliation::Abandon,
                    || now.max(1_000),
                ),
                Err(SubmitIdempotencyError::InvalidTransition),
                "known-applied input cannot be abandoned for a resend"
            );
        }
    }

    #[test]
    fn expired_observation_is_in_doubt_but_cannot_abandon_known_applied_effect() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(44, "expired-known-effect");
        let (token, _) = pending_observation_at(dir.path(), &binding, 1_000);
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 61_000),
            Ok(ObservationClaimOutcome::Expired)
        );
        assert_eq!(
            lookup_at(dir.path(), &binding, 61_001),
            Ok(Some(StoredSubmitState::InDoubt))
        );
        assert_eq!(
            reconcile_with_clock(dir.path(), &binding, SubmitReconciliation::Abandon, || {
                61_001
            }),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            complete_at(
                dir.path(),
                &binding,
                token,
                &receipt(&binding, SubmitReceiptState::Submitted),
                61_001
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert!(matches!(
            reconcile_with_clock(dir.path(), &binding, SubmitReconciliation::Settle, || {
                61_001
            }),
            Ok(ReconcileOutcome::Settled(_))
        ));
    }

    #[test]
    fn observation_clock_rollback_fences_instead_of_refunding_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(45, "clock-rollback");
        let _ = pending_observation_at(dir.path(), &binding, 10_000);
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 9_999),
            Ok(ObservationClaimOutcome::Expired)
        );
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 20_000),
            Ok(ObservationClaimOutcome::InDoubt)
        );
        assert_eq!(persisted_updated_at(dir.path(), &binding), 10_000);
    }

    #[test]
    fn observation_completion_requires_unexpired_lease_and_absolute_deadline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(46, "completion-lease");
        let (token, _) = pending_observation_at(dir.path(), &binding, 1_000);
        let submitted = receipt(&binding, SubmitReceiptState::Submitted);
        assert_eq!(
            complete_at(dir.path(), &binding, token, &submitted, 16_000),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        let ObservationClaimOutcome::Claimed {
            token: recovered, ..
        } = recover_observation_at(dir.path(), &binding, 60_000).expect("recover near deadline")
        else {
            panic!("recovery remains possible before original deadline");
        };
        assert_eq!(
            complete_at(dir.path(), &binding, recovered, &submitted, 61_000),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            lookup_at(dir.path(), &binding, 61_000),
            Ok(Some(StoredSubmitState::InDoubt))
        );
    }

    #[test]
    fn expired_send_owner_keeps_applied_effect_fenced_without_restoring_authority() {
        let started = 200_000;
        for (case, use_observation, expire_before_mark, marked_at, deadline) in [
            (
                "plain-expired",
                false,
                false,
                started + 60_000,
                started + 60_000,
            ),
            (
                "plain-after-lookup",
                false,
                true,
                started + 60_000,
                started + 60_000,
            ),
            (
                "observation-expired",
                true,
                false,
                started + 60_000,
                started + 60_000,
            ),
            (
                "observation-after-lookup",
                true,
                true,
                started + 60_000,
                started + 60_000,
            ),
            (
                "observation-deadline",
                true,
                false,
                started + 100,
                started + 100,
            ),
            (
                "observation-rollback",
                true,
                false,
                started - 1,
                started + 60_000,
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let binding = binding(47, case);
            let ClaimOutcome::Claimed(token) = claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [7; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                started,
            )
            .expect("initial claim") else {
                panic!("fresh owner expected");
            };
            if expire_before_mark {
                assert_eq!(
                    lookup_at(dir.path(), &binding, marked_at),
                    Ok(Some(StoredSubmitState::InDoubt))
                );
            }
            let result = if use_observation {
                let mut continuation = observation(&binding, started);
                continuation.deadline_unix_ms = deadline;
                mark_effect_applied_with_observation_at(
                    dir.path(),
                    &binding,
                    token,
                    &continuation,
                    || marked_at,
                )
            } else {
                transition_from_active_owner_at(
                    dir.path(),
                    &binding,
                    token,
                    STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                    None,
                    marked_at,
                )
            };
            assert_eq!(
                result,
                Err(SubmitIdempotencyError::InvalidTransition),
                "{case}"
            );
            assert_eq!(
                claim(dir.path(), &binding),
                Ok(ClaimOutcome::EffectAppliedReceiptPending),
                "{case}: positive effect evidence must survive the expired owner"
            );
            assert_eq!(
                recover_observation_at(dir.path(), &binding, marked_at),
                Ok(ObservationClaimOutcome::Unavailable),
                "{case}: the expired owner cannot install new observation authority"
            );
            assert_eq!(
                complete_with_clock(
                    dir.path(),
                    &binding,
                    token,
                    &receipt(&binding, SubmitReceiptState::Submitted),
                    CompletionMode::EffectConfirmed,
                    || started + 1,
                ),
                Err(SubmitIdempotencyError::InvalidTransition),
                "{case}: an earlier clock must not revive the old token"
            );
            assert_eq!(
                reconcile_with_clock(dir.path(), &binding, SubmitReconciliation::Abandon, || {
                    marked_at
                },),
                Err(SubmitIdempotencyError::InvalidTransition),
                "{case}: abandoning known-applied input would permit a duplicate send"
            );
            assert!(matches!(
                reconcile_with_clock(dir.path(), &binding, SubmitReconciliation::Settle, || {
                    marked_at
                },),
                Ok(ReconcileOutcome::Settled(_))
            ));
        }
    }

    #[test]
    fn observation_claim_does_not_return_authority_expired_during_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(47, "slow-observation-commit");
        let _ = pending_observation_at(dir.path(), &binding, 1_000);
        let mut clock = [20_000, 35_000].into_iter();
        assert_eq!(
            claim_observation_with_clock(
                dir.path(),
                &binding,
                || Ok([8; OWNER_NONCE_BYTES]),
                || clock.next().unwrap(),
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert!(matches!(
            recover_observation_at(dir.path(), &binding, 35_000),
            Ok(ObservationClaimOutcome::Claimed {
                remaining_ms: 15_000,
                ..
            })
        ));
    }

    #[test]
    #[allow(clippy::needless_collect)]
    fn concurrent_observation_recovery_has_one_owner_and_never_a_send_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Arc::new(dir.path().to_path_buf());
        let binding = Arc::new(binding(48, "concurrent-observers"));
        let now = now_unix_ms();
        let (original, _) = pending_observation_at(&path, &binding, now);
        assert_eq!(
            release_observation(&path, &binding, original),
            Ok(ObservationFinishOutcome::Released)
        );
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let path = Arc::clone(&path);
                let binding = Arc::clone(&binding);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    claim_observation(&path, &binding).expect("bounded concurrent claim")
                })
            })
            .collect();
        let outcomes: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(
            outcomes
                .iter()
                .filter(|value| matches!(value, ObservationClaimOutcome::Claimed { .. }))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|value| matches!(value, ObservationClaimOutcome::InFlight))
                .count(),
            7
        );
        assert_eq!(
            claim(&path, &binding),
            Ok(ClaimOutcome::EffectAppliedReceiptPending)
        );
    }

    #[test]
    fn observation_corruption_is_bounded_and_never_reinterpreted_as_send_permission() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(49, "corrupt-observation");
        let _ = pending_observation_at(dir.path(), &binding, 1_000);
        let conn = raw_connection(dir.path());
        conn.execute(
            "UPDATE verified_submit_observations SET continuation_json = ?1",
            ["{\"schema_version\":1,\"unexpected_command\":\"must not be accepted\"}"],
        )
        .expect("malformed envelope fixture");
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 20_000),
            Err(SubmitIdempotencyError::RecordCorrupt)
        );
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        conn.execute(
            "UPDATE verified_submit_observations SET continuation_json = ?1",
            ["x".repeat(MAX_OBSERVATION_JSON_BYTES + 1)],
        )
        .expect("oversized raw fixture");
        assert_eq!(
            recover_observation_at(dir.path(), &binding, 20_000),
            Err(SubmitIdempotencyError::ObservationOversize)
        );
        assert_eq!(
            lookup_at(dir.path(), &binding, 20_000),
            Ok(Some(StoredSubmitState::EffectAppliedReceiptPending))
        );
    }

    #[test]
    fn observation_rejects_changed_request_identity_and_invalid_budget_before_mutation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(50, "request-identity");
        let token = claim_token(dir.path(), &binding);
        let now = now_unix_ms();
        let continuation = observation(&binding, now);
        for invalid in [
            SubmitObservationContinuation {
                pane_identity: MuxPaneIdentity {
                    pane_registration: [0; 16],
                    ..continuation.pane_identity
                },
                ..continuation.clone()
            },
            SubmitObservationContinuation {
                audit_action_id: Some(0),
                ..continuation.clone()
            },
            SubmitObservationContinuation {
                deadline_unix_ms: now + MAX_OBSERVATION_DURATION_MS + 1,
                ..continuation.clone()
            },
            SubmitObservationContinuation {
                deadline_unix_ms: now,
                ..continuation.clone()
            },
        ] {
            assert_eq!(
                mark_effect_applied_with_observation_at(
                    dir.path(),
                    &binding,
                    token,
                    &invalid,
                    || now
                ),
                Err(SubmitIdempotencyError::ObservationInvalid)
            );
        }
        assert_eq!(
            lookup_at(dir.path(), &binding, now),
            Ok(Some(StoredSubmitState::ActiveOwner))
        );
        mark_effect_applied_with_observation_at(dir.path(), &binding, token, &continuation, || now)
            .unwrap();
        let conflict = idempotency_binding(SubmitIdempotencyRequest {
            pane_id: binding.pane_id(),
            text: "different command",
            caller_key: binding.caller_key(),
            guarantee_level: binding.guarantee_level(),
            wait_for: None,
            wait_for_regex: false,
            timeout_secs: 30,
        });
        assert_eq!(
            claim_observation(dir.path(), &conflict),
            Err(SubmitIdempotencyError::RequestConflict)
        );
    }

    #[test]
    fn observation_reserve_covers_large_semantic_history_and_atomic_receipt_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(54, "large-semantic-history");
        let reserved = new_record_logical_bytes(&binding, PRODUCTION_LIMITS).unwrap();
        let limits = StoreLimits {
            max_records: 1,
            max_logical_bytes: reserved,
            ..PRODUCTION_LIMITS
        };
        let token = claim_at(dir.path(), &binding, limits, 1_000);
        let snapshot = crate::wezterm::MuxSemanticSnapshot {
            zones: (0..256)
                .map(|row| crate::wezterm::MuxSemanticZone {
                    start_y: row,
                    start_x: 0,
                    end_y: row,
                    end_x: 127,
                    semantic_type: crate::wezterm::MuxSemanticZoneKind::Output,
                    text: "x".repeat(127),
                })
                .collect(),
            last_exit_code: None,
        };
        let baseline = crate::verified_submit::prepare_verified_submit_baseline(
            binding.pane_id(),
            binding.outbound_text(),
            crate::patterns::AgentType::Codex,
            None,
            Some("private pre-send capture"),
            Some(&snapshot),
        )
        .unwrap();
        let continuation = SubmitObservationContinuation {
            baseline,
            ..observation(&binding, 1_000)
        };
        let encoded = serialize_observation(&binding, &continuation).unwrap();
        assert!(encoded.len() > 32 * 1024, "full history exercises old cap");
        mark_effect_applied_with_observation_at(dir.path(), &binding, token, &continuation, || {
            1_000
        })
        .expect("complete baseline fits reserved capacity");
        let conn = raw_connection(dir.path());
        let retained_bytes: i64 = conn.query_row(
            "SELECT length(CAST(continuation_json AS BLOB)) + length(CAST(idempotency_key AS BLOB)) + 8 FROM verified_submit_observations", [], |row| row.get(0),
        ).unwrap();
        assert!(retained_bytes + LOGICAL_RECORD_OVERHEAD_BYTES <= UNRESOLVED_RESERVE_BYTES);
        assert_eq!(store_usage(&conn, limits).unwrap(), (1, reserved));
        drop(conn);
        complete_at(
            dir.path(),
            &binding,
            token,
            &receipt(&binding, SubmitReceiptState::Submitted),
            2_000,
        )
        .expect("reserved receipt replaces continuation atomically");
        let conn = raw_connection(dir.path());
        assert!(store_usage(&conn, limits).unwrap().1 < reserved);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM verified_submit_observations",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    fn legacy_v2_store(ft_dir: &Path) -> Connection {
        let conn = raw_connection(ft_dir);
        conn.execute_batch(CREATE_TABLE_SQL).unwrap();
        conn.execute_batch(CREATE_INDEX_SQL).unwrap();
        conn.pragma_update(None, "application_id", STORE_APPLICATION_ID)
            .unwrap();
        conn.pragma_update(None, "user_version", LEGACY_STORE_SCHEMA_VERSION)
            .unwrap();
        conn
    }

    #[test]
    fn exact_v2_migration_preserves_pending_claims_and_completed_receipts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pending = binding(51, "legacy-pending");
        let completed = binding(52, "legacy-completed");
        let completed_receipt = receipt(&completed, SubmitReceiptState::Submitted);
        let conn = legacy_v2_store(dir.path());
        for (binding, state, receipt_json) in [
            (&pending, STATE_EFFECT_APPLIED_RECEIPT_PENDING, None),
            (
                &completed,
                STATE_COMPLETED,
                Some(serialize_receipt(&completed, &completed_receipt).unwrap()),
            ),
        ] {
            conn.execute(
                "INSERT INTO verified_submit_idempotency (idempotency_key, schema_version, pane_id, request_sha256, effect_sha256, state, retryable_reason, receipt_json, generation, owner_nonce, lease_expires_unix_ms, created_unix_ms, updated_unix_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, 1, ?8, NULL, 1000, 1000)",
                params![binding.key(), RECORD_SCHEMA_VERSION, binding.pane_id().to_string(), binding.request_sha256(), binding.effect_sha256(), state, receipt_json, &[7_u8; OWNER_NONCE_BYTES][..]],
            ).unwrap();
        }
        drop(conn);
        let before = census(dir.path()).expect("v2 read-only census").unwrap();
        assert_eq!(before.records(), 2);
        assert_eq!(
            schema_header(&raw_connection(dir.path())).unwrap().1,
            LEGACY_STORE_SCHEMA_VERSION
        );
        assert_eq!(
            recover_observation_at(dir.path(), &pending, 20_000),
            Ok(ObservationClaimOutcome::Unavailable)
        );
        assert_eq!(
            lookup_at(dir.path(), &pending, 20_000),
            Ok(Some(StoredSubmitState::EffectAppliedReceiptPending))
        );
        assert_eq!(
            lookup_at(dir.path(), &completed, 20_000),
            Ok(Some(StoredSubmitState::Completed(completed_receipt)))
        );
        let migrated = raw_connection(dir.path());
        assert_eq!(schema_header(&migrated).unwrap().1, STORE_SCHEMA_VERSION);
        validate_initialized_schema_locked(&migrated).expect("exact v3 after migration");
    }

    #[test]
    fn v2_migration_refuses_spoofed_schema_without_publishing_observation_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let conn = legacy_v2_store(dir.path());
        conn.execute_batch("CREATE TABLE foreign_authority(value TEXT)")
            .unwrap();
        drop(conn);
        assert_eq!(
            claim_observation(dir.path(), &binding(53, "legacy-spoof")),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );
        let conn = raw_connection(dir.path());
        assert_eq!(schema_header(&conn).unwrap().1, LEGACY_STORE_SCHEMA_VERSION);
        let observation_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'verified_submit_observations'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(observation_tables, 0);
    }

    #[test]
    fn sqlite_open_failure_classification_is_finite_and_content_free() {
        let canary = "credential-canary /private/database/path";
        let raw = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ffi::ErrorCode::CannotOpen,
                extended_code: rusqlite::ffi::SQLITE_CANTOPEN_SYMLINK,
            },
            Some(canary.to_owned()),
        );
        assert!(raw.to_string().contains(canary));

        let site = sqlite_open_failure_site(&raw);
        assert_eq!(
            site,
            SubmitIdempotencyOpenFailureSite::SqliteCannotOpenSymlink
        );
        assert!(!site.is_retryable());
        let classified = SubmitIdempotencyError::OpenFailed { site };
        assert_eq!(classified.error_class(), "open_failed");
        assert!(!classified.to_string().contains(canary));

        let filesystem_error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, canary);
        let filesystem_site = filesystem_open_failure_site(
            &filesystem_error,
            SubmitIdempotencyOpenFailureSite::LeafOpen,
        );
        assert_eq!(
            filesystem_site,
            SubmitIdempotencyOpenFailureSite::FilesystemPermission
        );
        assert!(!filesystem_site.is_retryable());
        assert!(
            !SubmitIdempotencyError::OpenFailed {
                site: filesystem_site,
            }
            .to_string()
            .contains(canary)
        );
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_path_resolves_only_the_trusted_temp_anchor_alias() {
        let temp = tempfile::tempdir().expect("tempdir");
        let canonical = std::fs::canonicalize(temp.path()).expect("canonical tempdir");
        let (sqlite_directory, pinned_directory) =
            walk_store_directory_nofollow(temp.path(), StoreOpenMode::Existing)
                .expect("walk trusted temp path")
                .expect("existing temp directory");
        assert_eq!(sqlite_directory, canonical);

        let canonical_directory =
            CapDir::open_ambient_dir(&canonical, cap_std::ambient_authority())
                .expect("open canonical tempdir");
        assert!(same_directory_identity(
            &pinned_directory,
            &canonical_directory
        ));
    }

    fn claim_without_entropy_at(
        ft_dir: &Path,
        binding: &SubmitIdempotencyBinding,
        now: i64,
    ) -> Result<ClaimOutcome, SubmitIdempotencyError> {
        claim_with_nonce_factory_limits_and_clock(
            ft_dir,
            binding,
            || Err(SubmitIdempotencyError::EntropyUnavailable),
            PRODUCTION_LIMITS,
            move || now,
        )
    }

    #[test]
    fn full_digest_keys_are_canonical_and_traversal_safe() {
        let generated = binding(42, "nonce");
        assert!(generated.is_canonical());
        assert!(is_valid_submit_key(generated.key()));
        assert_eq!(generated.request_sha256().len(), 64);
        assert_eq!(
            generated
                .key()
                .rsplit(':')
                .next()
                .expect("generated key digest")
                .len(),
            64
        );
        for invalid in [
            "../../../etc/passwd",
            "idem:7:../../../tmp/evil",
            "idem:7:0123456789abcdef",
            "idem:7:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "idem:07:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "idem:18446744073709551616:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(!is_valid_submit_key(invalid), "accepted {invalid:?}");
        }

        let max_pane = binding(u64::MAX, "max-pane");
        assert_eq!(max_pane.key().len(), 90);
        assert!(is_valid_submit_key(max_pane.key()));
        let dir = tempfile::tempdir().expect("tempdir");
        let _token = claim_token(dir.path(), &max_pane);
        assert_eq!(
            lookup(dir.path(), &max_pane),
            Ok(Some(StoredSubmitState::ActiveOwner))
        );
    }

    #[test]
    fn claim_complete_and_reopen_replays_original_receipt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "reopen");
        let original = receipt(&binding, SubmitReceiptState::Submitted);
        let token = claim_token(dir.path(), &binding);
        complete_owned(dir.path(), &binding, token, &original);
        assert_eq!(
            claim(dir.path(), &binding),
            Ok(ClaimOutcome::Completed(original.clone()))
        );
        assert_eq!(
            lookup(dir.path(), &binding),
            Ok(Some(StoredSubmitState::Completed(original)))
        );
    }

    #[test]
    fn confirmed_effect_receipt_survives_reopen_and_lost_completion_response() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "direct-completion-reopen");
        let original = receipt(&binding, SubmitReceiptState::Submitted);
        let token = claim_token(dir.path(), &binding);

        assert_eq!(
            complete(dir.path(), &binding, token, &original),
            Err(SubmitIdempotencyError::InvalidTransition),
            "ordinary completion still requires a prior effect-pending fence"
        );
        complete_after_effect(dir.path(), &binding, token, &original)
            .expect("commit the effect and its final receipt together");

        // Every store operation opens a fresh connection. A restarted caller
        // can replay the receipt without the original owner's token, while an
        // owner that lost the commit response may repeat the exact completion.
        assert_eq!(
            claim(dir.path(), &binding),
            Ok(ClaimOutcome::Completed(original.clone()))
        );
        complete_after_effect(dir.path(), &binding, token, &original)
            .expect("lost completion response is safe to retry");
        complete_with_clock(
            dir.path(),
            &binding,
            token,
            &original,
            CompletionMode::EffectConfirmed,
            || now_unix_ms() + OWNER_LEASE_DURATION_MS,
        )
        .expect("committed receipt replay does not depend on the former owner lease");
        complete(dir.path(), &binding, token, &original)
            .expect("existing completion accepts the same completed receipt");
        assert_eq!(
            mark_effect_applied_receipt_pending(dir.path(), &binding, token),
            Err(SubmitIdempotencyError::InvalidTransition),
            "a fallback fence cannot downgrade a completed receipt"
        );

        let mut conflicting = original.clone();
        conflicting.elapsed_ms += 1;
        assert_eq!(
            complete_after_effect(dir.path(), &binding, token, &conflicting),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            complete(dir.path(), &binding, token, &conflicting),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            lookup(dir.path(), &binding),
            Ok(Some(StoredSubmitState::Completed(original)))
        );
    }

    #[test]
    fn confirmed_effect_completion_accepts_pending_but_never_reopens_uncertain_effects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pending = binding(7, "direct-completion-pending");
        let pending_token = claim_token(dir.path(), &pending);
        let original = receipt(&pending, SubmitReceiptState::VerificationUnavailable);
        mark_effect_applied_receipt_pending(dir.path(), &pending, pending_token)
            .expect("persist a legacy pending fence");
        complete_after_effect(dir.path(), &pending, pending_token, &original)
            .expect("complete the pending receipt with its original token");
        assert_eq!(
            claim(dir.path(), &pending),
            Ok(ClaimOutcome::Completed(original))
        );

        let uncertain = binding(7, "direct-completion-uncertain");
        let uncertain_token = claim_token(dir.path(), &uncertain);
        mark_in_doubt(dir.path(), &uncertain, uncertain_token).expect("ambiguous send");
        assert_eq!(
            complete_after_effect(
                dir.path(),
                &uncertain,
                uncertain_token,
                &receipt(&uncertain, SubmitReceiptState::Submitted),
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(claim(dir.path(), &uncertain), Ok(ClaimOutcome::InDoubt));

        let retryable = binding(7, "direct-completion-retryable");
        let retryable_token = claim_token(dir.path(), &retryable);
        mark_retryable(
            dir.path(),
            &retryable,
            retryable_token,
            RetryableReason::PolicyDenied,
        )
        .expect("proven pre-effect denial");
        assert_eq!(
            complete_after_effect(
                dir.path(),
                &retryable,
                retryable_token,
                &receipt(&retryable, SubmitReceiptState::Submitted),
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            lookup(dir.path(), &retryable),
            Ok(Some(StoredSubmitState::Retryable(
                RetryableReason::PolicyDenied,
            )))
        );
    }

    #[test]
    fn confirmed_effect_completion_rejects_stale_generation_and_nonce() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "direct-completion-stale");
        let first_token = claim_token(dir.path(), &binding);
        mark_retryable(
            dir.path(),
            &binding,
            first_token,
            RetryableReason::PolicyDenied,
        )
        .expect("release first generation before any effect");
        let current_token = claim_token(dir.path(), &binding);
        let original = receipt(&binding, SubmitReceiptState::Submitted);
        let mut wrong_nonce = current_token;
        wrong_nonce.owner_nonce[0] ^= 1;
        let wrong_generation = ClaimToken {
            generation: first_token.generation,
            ..current_token
        };

        for stale in [first_token, wrong_nonce, wrong_generation] {
            assert_eq!(
                complete_after_effect(dir.path(), &binding, stale, &original),
                Err(SubmitIdempotencyError::InvalidTransition)
            );
            assert_eq!(
                lookup(dir.path(), &binding),
                Ok(Some(StoredSubmitState::ActiveOwner))
            );
        }
        complete_after_effect(dir.path(), &binding, current_token, &original)
            .expect("current owner completes");
        assert_eq!(
            complete_after_effect(dir.path(), &binding, wrong_nonce, &original),
            Err(SubmitIdempotencyError::InvalidTransition),
            "even an identical receipt cannot bypass completed-row ownership"
        );
        assert_eq!(
            claim(dir.path(), &binding),
            Ok(ClaimOutcome::Completed(original))
        );
    }

    #[test]
    fn confirmed_effect_completion_fences_expiry_and_large_clock_rollback() {
        let claimed_at = 200_000;
        for (suffix, completed_at) in [
            ("expired", claimed_at + OWNER_LEASE_DURATION_MS),
            ("clock-rollback", claimed_at - OWNER_LEASE_DURATION_MS - 1),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let binding = binding(7, suffix);
            let token = match claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [3; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                claimed_at,
            )
            .expect("claim")
            {
                ClaimOutcome::Claimed(token) => token,
                other => panic!("expected owner, got {other:?}"),
            };
            let original = receipt(&binding, SubmitReceiptState::Submitted);
            assert_eq!(
                complete_with_clock(
                    dir.path(),
                    &binding,
                    token,
                    &original,
                    CompletionMode::EffectConfirmed,
                    || completed_at,
                ),
                Err(SubmitIdempotencyError::InvalidTransition)
            );
            assert_eq!(
                lookup_at(dir.path(), &binding, completed_at),
                Ok(Some(StoredSubmitState::EffectAppliedReceiptPending))
            );
            assert_eq!(
                reconcile_with_clock(dir.path(), &binding, SubmitReconciliation::Abandon, || {
                    completed_at
                },),
                Err(SubmitIdempotencyError::InvalidTransition),
                "a confirmed effect cannot become abandonable when its owner expires"
            );
            assert_eq!(
                persisted_updated_at(dir.path(), &binding),
                claimed_at.max(completed_at)
            );
            assert_eq!(
                complete_with_clock(
                    dir.path(),
                    &binding,
                    token,
                    &original,
                    CompletionMode::EffectConfirmed,
                    || claimed_at + 1,
                ),
                Err(SubmitIdempotencyError::InvalidTransition),
                "a later credible clock cannot revive fenced authority"
            );
        }
    }

    #[test]
    fn confirmed_effect_completion_preserves_timestamp_through_small_clock_rollback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "direct-completion-monotonic");
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [4; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            200_000,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        let original = receipt(&binding, SubmitReceiptState::Submitted);
        complete_with_clock(
            dir.path(),
            &binding,
            token,
            &original,
            CompletionMode::EffectConfirmed,
            || 199_999,
        )
        .expect("a still-credible lease may complete after a small rollback");
        assert_eq!(persisted_updated_at(dir.path(), &binding), 200_000);
        assert_eq!(
            lookup_at(dir.path(), &binding, 200_001),
            Ok(Some(StoredSubmitState::Completed(original)))
        );
    }

    #[test]
    fn confirmed_effect_completion_validates_receipts_before_changing_authority() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "direct-completion-invalid-receipt");
        let token = claim_token(dir.path(), &binding);
        let original = receipt(&binding, SubmitReceiptState::Submitted);
        let mut unbound = original.clone();
        unbound.idempotency_key = "another-caller-key".to_string();
        let mut oversized = original.clone();
        oversized.cursor_after = Some("x".repeat(MAX_RECEIPT_CURSOR_BYTES + 1));
        let mut inconsistent = original.clone();
        inconsistent.guarantee_met = !inconsistent.guarantee_met;
        for (invalid, expected) in [
            (unbound, SubmitIdempotencyError::ReceiptInvalid),
            (oversized, SubmitIdempotencyError::ReceiptOversize),
            (inconsistent, SubmitIdempotencyError::ReceiptInvalid),
            (
                receipt(&binding, SubmitReceiptState::PolicyDenied),
                SubmitIdempotencyError::ReceiptInvalid,
            ),
            (
                receipt(&binding, SubmitReceiptState::SendFailed),
                SubmitIdempotencyError::ReceiptInvalid,
            ),
        ] {
            assert_eq!(
                complete_after_effect(dir.path(), &binding, token, &invalid),
                Err(expected)
            );
            assert_eq!(
                lookup(dir.path(), &binding),
                Ok(Some(StoredSubmitState::ActiveOwner))
            );
        }
        complete_after_effect(dir.path(), &binding, token, &original)
            .expect("rejected receipts leave the original owner able to complete");
    }

    #[test]
    fn only_claim_outcomes_that_acquire_ownership_require_fresh_entropy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let now = now_unix_ms();

        let active = binding(7, "entropy-active");
        let _active_token = claim_with_nonce_limits_and_time(
            dir.path(),
            &active,
            [1; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            now,
        )
        .expect("create active owner");
        assert_eq!(
            claim_without_entropy_at(dir.path(), &active, now + 1),
            Ok(ClaimOutcome::InFlight)
        );

        let pending = binding(7, "entropy-pending");
        let pending_token = claim_token(dir.path(), &pending);
        mark_effect_applied_receipt_pending(dir.path(), &pending, pending_token)
            .expect("mark pending");
        assert_eq!(
            claim_without_entropy_at(dir.path(), &pending, now + 1),
            Ok(ClaimOutcome::EffectAppliedReceiptPending)
        );

        let in_doubt = binding(7, "entropy-in-doubt");
        let in_doubt_token = claim_token(dir.path(), &in_doubt);
        mark_in_doubt(dir.path(), &in_doubt, in_doubt_token).expect("mark in doubt");
        assert_eq!(
            claim_without_entropy_at(dir.path(), &in_doubt, now + 1),
            Ok(ClaimOutcome::InDoubt)
        );

        let completed = binding(7, "entropy-completed");
        let completed_receipt = receipt(&completed, SubmitReceiptState::Submitted);
        let completed_token = claim_token(dir.path(), &completed);
        complete_owned(dir.path(), &completed, completed_token, &completed_receipt);
        assert_eq!(
            claim_without_entropy_at(dir.path(), &completed, now + 1),
            Ok(ClaimOutcome::Completed(completed_receipt))
        );

        let retryable = binding(7, "entropy-retryable");
        let retryable_token = claim_token(dir.path(), &retryable);
        mark_retryable(
            dir.path(),
            &retryable,
            retryable_token,
            RetryableReason::PolicyDenied,
        )
        .expect("mark retryable");
        assert_eq!(
            claim_without_entropy_at(dir.path(), &retryable, now + 1),
            Err(SubmitIdempotencyError::EntropyUnavailable),
            "reclaiming Retryable must still fail closed without fresh owner entropy"
        );

        let absent = binding(7, "entropy-absent");
        assert_eq!(
            claim_without_entropy_at(dir.path(), &absent, now + 1),
            Err(SubmitIdempotencyError::EntropyUnavailable),
            "creating a new owner must still fail closed without fresh entropy"
        );
    }

    #[test]
    fn effect_pending_and_ambiguous_error_are_distinct_terminal_barriers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pending = binding(7, "effect-pending");
        let pending_token = claim_token(dir.path(), &pending);
        mark_effect_applied_receipt_pending(dir.path(), &pending, pending_token)
            .expect("mark pending");
        assert_eq!(
            claim(dir.path(), &pending),
            Ok(ClaimOutcome::EffectAppliedReceiptPending)
        );

        let ambiguous = binding(7, "ambiguous-error");
        let ambiguous_token = claim_token(dir.path(), &ambiguous);
        mark_in_doubt(dir.path(), &ambiguous, ambiguous_token).expect("mark in doubt");
        assert_eq!(claim(dir.path(), &ambiguous), Ok(ClaimOutcome::InDoubt));
    }

    #[test]
    fn reconcile_settles_or_abandons_only_unresolved_claims() {
        use SubmitReconciliation::{Abandon, Settle};

        let dir = tempfile::tempdir().expect("tempdir");

        // In doubt, settled: replays return the unverified receipt.
        let in_doubt = binding(7, "reconcile-in-doubt");
        let in_doubt_token = claim_token(dir.path(), &in_doubt);
        mark_in_doubt(dir.path(), &in_doubt, in_doubt_token).expect("mark in doubt");
        let Ok(ReconcileOutcome::Settled(settled)) = reconcile(dir.path(), &in_doubt, Settle)
        else {
            panic!("an in-doubt claim settles");
        };
        assert_eq!(settled.state, SubmitReceiptState::VerificationUnavailable);
        assert!(
            !settled.guarantee_met,
            "an operator settlement verifies nothing"
        );
        assert_eq!(settled.evidence_rule_ids, [RECONCILED_EVIDENCE_RULE_ID]);
        assert_eq!(settled.idempotency_key, "reconcile-in-doubt");
        assert_eq!(
            claim(dir.path(), &in_doubt),
            Ok(ClaimOutcome::Completed(settled.clone()))
        );
        assert_eq!(
            reconcile(dir.path(), &in_doubt, Settle),
            Err(SubmitIdempotencyError::InvalidTransition),
            "a settled claim is no longer unresolved"
        );
        assert_eq!(
            complete(
                dir.path(),
                &in_doubt,
                in_doubt_token,
                &receipt(&in_doubt, SubmitReceiptState::Submitted)
            ),
            Err(SubmitIdempotencyError::InvalidTransition),
            "the stale owner cannot overwrite the settlement"
        );

        // Applied effect: abandoning would allow a duplicate send.
        let pending = binding(7, "reconcile-pending");
        let pending_token = claim_token(dir.path(), &pending);
        mark_effect_applied_receipt_pending(dir.path(), &pending, pending_token)
            .expect("mark pending");
        assert_eq!(
            reconcile(dir.path(), &pending, Abandon),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert!(matches!(
            reconcile(dir.path(), &pending, Settle),
            Ok(ReconcileOutcome::Settled(_))
        ));

        // In doubt, abandoned: the key is claimable again.
        let abandoned = binding(7, "reconcile-abandon");
        let abandoned_token = claim_token(dir.path(), &abandoned);
        mark_in_doubt(dir.path(), &abandoned, abandoned_token).expect("mark in doubt");
        assert_eq!(
            reconcile(dir.path(), &abandoned, Abandon),
            Ok(ReconcileOutcome::Abandoned)
        );
        assert!(matches!(
            claim(dir.path(), &abandoned),
            Ok(ClaimOutcome::Claimed(_))
        ));

        // A live owner is refused; one whose lease expired is unresolved.
        let live = binding(7, "reconcile-live");
        let _live_token = claim_token(dir.path(), &live);
        assert_eq!(
            reconcile(dir.path(), &live, Settle),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        let stale = binding(7, "reconcile-stale");
        assert!(matches!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &stale,
                [2; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                1_000,
            ),
            Ok(ClaimOutcome::Claimed(_))
        ));
        assert_eq!(
            reconcile_with_clock(dir.path(), &stale, Abandon, || 10_000_000),
            Ok(ReconcileOutcome::Abandoned)
        );

        // Completed, absent and conflicting requests are refused.
        let completed = binding(7, "reconcile-completed");
        let completed_token = claim_token(dir.path(), &completed);
        complete_owned(
            dir.path(),
            &completed,
            completed_token,
            &receipt(&completed, SubmitReceiptState::Submitted),
        );
        assert_eq!(
            reconcile(dir.path(), &completed, Settle),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            reconcile(dir.path(), &binding(7, "reconcile-absent"), Settle),
            Err(SubmitIdempotencyError::MissingClaim)
        );
        let conflicting = idempotency_binding(SubmitIdempotencyRequest {
            pane_id: 7,
            text: "a different request",
            caller_key: "reconcile-in-doubt",
            guarantee_level: SubmitGuaranteeLevel::Submitted,
            wait_for: None,
            wait_for_regex: false,
            timeout_secs: 30,
        });
        assert_eq!(
            reconcile(dir.path(), &conflicting, Settle),
            Err(SubmitIdempotencyError::RequestConflict)
        );
    }

    #[test]
    fn storage_local_v1_enums_convert_every_public_variant_exhaustively() {
        for state in [
            SubmitReceiptState::Submitted,
            SubmitReceiptState::QueuedBehindOperation,
            SubmitReceiptState::StuckInComposer,
            SubmitReceiptState::PaneCrashedToShell,
            SubmitReceiptState::VerificationUnavailable,
            SubmitReceiptState::PolicyDenied,
            SubmitReceiptState::RequiresApproval,
            SubmitReceiptState::SendFailed,
        ] {
            assert_eq!(
                SubmitReceiptState::from(StoredSubmitReceiptStateV1::from(state)),
                state
            );
        }
        for level in [
            SubmitGuaranteeLevel::Write,
            SubmitGuaranteeLevel::Composer,
            SubmitGuaranteeLevel::Submitted,
            SubmitGuaranteeLevel::Working,
        ] {
            assert_eq!(
                SubmitGuaranteeLevel::from(StoredSubmitGuaranteeLevelV1::from(level)),
                level
            );
        }
    }

    #[test]
    fn guarantee_met_and_caller_key_are_recomputed_before_completion() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "receipt-authority");
        let token = claim_token(dir.path(), &binding);
        mark_effect_applied_receipt_pending(dir.path(), &binding, token).expect("mark pending");
        let mut invalid = receipt(&binding, SubmitReceiptState::Submitted);
        invalid.guarantee_met = false;
        assert_eq!(
            complete(dir.path(), &binding, token, &invalid),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );
        invalid.guarantee_met = true;
        invalid.guarantee_level = SubmitGuaranteeLevel::Working;
        invalid.guarantee_met = false;
        assert_eq!(
            complete(dir.path(), &binding, token, &invalid),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );
        invalid.guarantee_level = binding.guarantee_level();
        invalid.guarantee_met = true;
        invalid.idempotency_key = "different-caller-key".to_string();
        assert_eq!(
            complete(dir.path(), &binding, token, &invalid),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );
        assert_eq!(
            lookup(dir.path(), &binding),
            Ok(Some(StoredSubmitState::EffectAppliedReceiptPending))
        );
    }

    #[test]
    fn caller_nonce_reuse_with_changed_semantics_is_a_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        let original = binding(7, "same-caller-key");
        let _token = claim_token(dir.path(), &original);
        let changed_text = idempotency_binding(SubmitIdempotencyRequest {
            pane_id: 7,
            text: "deploy later",
            caller_key: "same-caller-key",
            guarantee_level: SubmitGuaranteeLevel::Submitted,
            wait_for: None,
            wait_for_regex: false,
            timeout_secs: 30,
        });
        let changed_wait = idempotency_binding(SubmitIdempotencyRequest {
            pane_id: 7,
            text: "deploy now",
            caller_key: "same-caller-key",
            guarantee_level: SubmitGuaranteeLevel::Submitted,
            wait_for: Some("ready"),
            wait_for_regex: true,
            timeout_secs: 31,
        });
        assert_eq!(original.key(), changed_text.key());
        assert_eq!(original.key(), changed_wait.key());
        assert_eq!(
            claim(dir.path(), &changed_text),
            Err(SubmitIdempotencyError::RequestConflict)
        );
        assert_eq!(
            lookup(dir.path(), &changed_wait),
            Err(SubmitIdempotencyError::RequestConflict)
        );
    }

    #[test]
    fn distinct_caller_nonces_can_authorize_identical_effects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = binding(7, "authorized-attempt-1");
        let second = binding(7, "authorized-attempt-2");
        assert_ne!(first.key(), second.key());
        assert_eq!(first.request_sha256(), second.request_sha256());
        assert_eq!(first.effect_sha256(), second.effect_sha256());
        let _first = claim_token(dir.path(), &first);
        let _second = claim_token(dir.path(), &second);
        assert_eq!(
            lookup(dir.path(), &first),
            Ok(Some(StoredSubmitState::ActiveOwner))
        );
        assert_eq!(
            lookup(dir.path(), &second),
            Ok(Some(StoredSubmitState::ActiveOwner))
        );
    }

    #[test]
    fn absent_lookup_is_read_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(7, "absent");
        assert_eq!(lookup(dir.path(), &binding), Ok(None));
        assert!(!database_path(dir.path()).exists());
    }

    #[test]
    fn live_owner_is_in_flight_then_expiry_fences_it_in_doubt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "crash");
        let started_at = 1_000_000;
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [1; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            started_at,
        )
        .expect("initial claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [2; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                started_at + 1,
            ),
            Ok(ClaimOutcome::InFlight)
        );
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [3; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                started_at + OWNER_LEASE_DURATION_MS,
            ),
            Ok(ClaimOutcome::InDoubt)
        );
        assert_eq!(
            lookup_at(
                dir.path(),
                &binding,
                started_at + OWNER_LEASE_DURATION_MS + 1
            ),
            Ok(Some(StoredSubmitState::InDoubt))
        );
        assert_eq!(
            renew_claim_at(
                dir.path(),
                &binding,
                token,
                started_at + OWNER_LEASE_DURATION_MS + 1,
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
    }

    #[test]
    fn renewal_fences_stale_owner_before_effect_and_expiry_during_effect() {
        let before_dir = tempfile::tempdir().expect("tempdir");
        let before_binding = binding(8, "stale-before-effect");
        let started_at = 20_000;
        let before_token = match claim_with_nonce_limits_and_time(
            before_dir.path(),
            &before_binding,
            [4; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            started_at,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        assert_eq!(
            renew_claim_at(
                before_dir.path(),
                &before_binding,
                before_token,
                started_at + OWNER_LEASE_DURATION_MS,
            ),
            Err(SubmitIdempotencyError::InvalidTransition),
            "a stale owner must fail its immediately-pre-effect fence"
        );
        assert_eq!(
            lookup_at(
                before_dir.path(),
                &before_binding,
                started_at + OWNER_LEASE_DURATION_MS,
            ),
            Ok(Some(StoredSubmitState::InDoubt))
        );

        let during_dir = tempfile::tempdir().expect("tempdir");
        let during_binding = binding(8, "expiry-during-effect");
        let during_token = match claim_with_nonce_limits_and_time(
            during_dir.path(),
            &during_binding,
            [5; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            started_at,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        renew_claim_at(
            during_dir.path(),
            &during_binding,
            during_token,
            started_at + OWNER_LEASE_DURATION_MS - 1,
        )
        .expect("pre-effect fence renewal");
        assert_eq!(
            transition_from_active_owner_at(
                during_dir.path(),
                &during_binding,
                during_token,
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                None,
                started_at + (OWNER_LEASE_DURATION_MS * 2),
            ),
            Err(SubmitIdempotencyError::InvalidTransition),
            "expiry during the injector call must revoke completion authority"
        );
        assert_eq!(
            lookup_at(
                during_dir.path(),
                &during_binding,
                started_at + (OWNER_LEASE_DURATION_MS * 2),
            ),
            Ok(Some(StoredSubmitState::EffectAppliedReceiptPending))
        );
    }

    #[test]
    fn implausibly_future_lease_clock_edge_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "clock-edge");
        let now = 30_000;
        let _token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [6; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            now,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        raw_connection(dir.path())
            .execute(
                "UPDATE verified_submit_idempotency SET lease_expires_unix_ms = ?1 WHERE idempotency_key COLLATE BINARY = ?2 COLLATE BINARY",
                params![now + MAX_OWNER_LEASE_FUTURE_MS + 1, binding.key()],
            )
            .expect("inject future clock edge");
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [7; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                now,
            ),
            Ok(ClaimOutcome::InDoubt)
        );
    }

    #[test]
    fn claim_that_finishes_after_its_lease_never_returns_an_owner_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "slow-claim");
        let mut clock_values = [40_000, 40_000 + OWNER_LEASE_DURATION_MS].into_iter();
        let outcome = claim_with_nonce_limits_and_clock(
            dir.path(),
            &binding,
            [8; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            || clock_values.next().expect("claim clock sample"),
        )
        .expect("slow claim should fail closed");
        assert_eq!(outcome, ClaimOutcome::InDoubt);
        assert_eq!(
            lookup_at(dir.path(), &binding, 40_000 + OWNER_LEASE_DURATION_MS,),
            Ok(Some(StoredSubmitState::InDoubt))
        );
    }

    #[test]
    fn backward_clock_reclaim_preserves_monotonic_persisted_timestamp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "backward-reclaim");
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [9; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            1_000,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        transition_from_active_owner_at(
            dir.path(),
            &binding,
            token,
            STATE_RETRYABLE,
            Some(RetryableReason::PolicyDenied),
            1_100,
        )
        .expect("mark retryable");
        assert!(matches!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [10; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                900,
            ),
            Ok(ClaimOutcome::Claimed(_))
        ));
        assert_eq!(persisted_updated_at(dir.path(), &binding), 1_100);
    }

    #[test]
    fn backward_clock_expiry_preserves_monotonic_persisted_timestamp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "backward-expiry");
        let _token = claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [11; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            1_000,
        )
        .expect("claim");
        raw_connection(dir.path())
            .execute(
                "UPDATE verified_submit_idempotency SET lease_expires_unix_ms = 800 WHERE idempotency_key = ?1",
                [binding.key()],
            )
            .expect("simulate an expired lease after a wall-clock step");
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [12; OWNER_NONCE_BYTES],
                PRODUCTION_LIMITS,
                900,
            ),
            Ok(ClaimOutcome::InDoubt)
        );
        assert_eq!(persisted_updated_at(dir.path(), &binding), 1_000);
    }

    #[test]
    fn backward_clock_terminal_transition_preserves_persisted_timestamp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "backward-transition");
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [13; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            1_000,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        transition_from_active_owner_at(
            dir.path(),
            &binding,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            900,
        )
        .expect("backward-clock pending transition");
        assert_eq!(persisted_updated_at(dir.path(), &binding), 1_000);
    }

    #[test]
    fn backward_clock_renewal_preserves_persisted_timestamp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "backward-renewal");
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [14; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            1_000,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        renew_claim_at(dir.path(), &binding, token, 900).expect("backward-clock renewal");
        assert_eq!(persisted_updated_at(dir.path(), &binding), 1_000);
    }

    #[test]
    fn backward_clock_completion_preserves_persisted_timestamp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(8, "backward-completion");
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [15; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            1_000,
        )
        .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        transition_from_active_owner_at(
            dir.path(),
            &binding,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            1_100,
        )
        .expect("pending transition");
        complete_at(
            dir.path(),
            &binding,
            token,
            &receipt(&binding, SubmitReceiptState::Submitted),
            900,
        )
        .expect("backward-clock completion");
        assert_eq!(persisted_updated_at(dir.path(), &binding), 1_100);
    }

    #[test]
    fn preflight_keeps_blank_header_and_schema_in_one_snapshot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let database = dir.path().join("snapshot.sqlite3");
        let reader = Connection::open(&database).expect("reader");
        reader
            .pragma_update(None, "journal_mode", "WAL")
            .expect("WAL permits a concurrent initialization commit");
        let mut writer = Connection::open(&database).expect("writer");

        preflight_store_schema_observing_header(&reader, true, || {
            let initialization = writer
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("initializer transaction");
            initialize_or_validate_schema_locked(&initialization, true)
                .expect("initialize exact schema");
            initialization.commit().expect("commit during preflight");
        })
        .expect("preflight must validate the blank snapshot it observed");

        assert!(reader.is_autocommit(), "preflight releases its snapshot");
        assert_eq!(
            schema_header(&reader).expect("committed header"),
            (STORE_APPLICATION_ID, STORE_SCHEMA_VERSION)
        );
        // This is precisely the incompatible object read the old autocommit
        // preflight performed after observing the earlier blank header.
        assert!(matches!(
            validate_blank_schema(&reader),
            Err(SubmitIdempotencyError::SchemaMismatch)
        ));
        preflight_store_schema(&reader, false).expect("fresh initialized snapshot");

        writer
            .execute_batch("CREATE TABLE unexpected_object(value TEXT)")
            .expect("incompatible schema control");
        assert!(matches!(
            preflight_store_schema(&reader, true),
            Err(SubmitIdempotencyError::SchemaMismatch)
        ));
        assert!(reader.is_autocommit(), "failure releases its snapshot");
    }

    #[test]
    // All worker threads must be spawned eagerly before any join waits at the
    // eight-party barrier; fusing these iterators would deadlock the test.
    #[allow(clippy::needless_collect)]
    fn concurrent_callers_have_exactly_one_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Arc::new(dir.path().to_path_buf());
        let binding = Arc::new(binding(9, "concurrent"));
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let path = Arc::clone(&path);
                let binding = Arc::clone(&binding);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    claim(&path, &binding)
                })
            })
            .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("claim thread").expect("claim"))
            .collect();
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, ClaimOutcome::Claimed(_)))
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, ClaimOutcome::InFlight))
                .count(),
            7
        );
    }

    #[test]
    fn proven_pre_effect_terminal_can_be_reclaimed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(10, "denied");
        let first_token = claim_token(dir.path(), &binding);
        mark_retryable(
            dir.path(),
            &binding,
            first_token,
            RetryableReason::PolicyDenied,
        )
        .expect("mark retryable");
        assert_eq!(
            lookup(dir.path(), &binding),
            Ok(Some(StoredSubmitState::Retryable(
                RetryableReason::PolicyDenied
            )))
        );
        let _second_token = claim_token(dir.path(), &binding);
        assert_eq!(claim(dir.path(), &binding), Ok(ClaimOutcome::InFlight));
    }

    #[test]
    fn stale_owner_cannot_transition_a_reclaimed_generation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(10, "aba");
        let first_token = claim_token(dir.path(), &binding);
        mark_retryable(
            dir.path(),
            &binding,
            first_token,
            RetryableReason::PolicyDenied,
        )
        .expect("release first generation");
        let second_token = claim_token(dir.path(), &binding);
        let submitted = receipt(&binding, SubmitReceiptState::Submitted);
        assert_eq!(
            complete(dir.path(), &binding, first_token, &submitted),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        assert_eq!(
            mark_retryable(
                dir.path(),
                &binding,
                first_token,
                RetryableReason::PolicyDenied,
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        complete_owned(dir.path(), &binding, second_token, &submitted);
    }

    #[test]
    fn owner_nonce_fences_row_and_database_recreation_aba() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(10, "nonce-aba");
        let old_token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [1; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            10_000,
        )
        .expect("initial claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        let debug = format!("{old_token:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("[1, 1"));

        raw_connection(dir.path())
            .execute(
                "DELETE FROM verified_submit_idempotency WHERE idempotency_key COLLATE BINARY = ?1 COLLATE BINARY",
                [binding.key()],
            )
            .expect("recreate row fixture");
        let recreated_row_token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [2; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            10_001,
        )
        .expect("claim recreated row")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected recreated owner, got {other:?}"),
        };
        assert_eq!(old_token.generation, recreated_row_token.generation);
        assert_eq!(
            transition_from_active_owner_at(
                dir.path(),
                &binding,
                old_token,
                STATE_IN_DOUBT,
                None,
                10_002,
            ),
            Err(SubmitIdempotencyError::InvalidTransition)
        );

        let conn = raw_connection(dir.path());
        conn.execute_batch(
            "DROP TABLE verified_submit_observations; DROP TABLE verified_submit_idempotency; PRAGMA application_id = 0; PRAGMA user_version = 0;",
        )
        .expect("recreate database schema fixture");
        drop(conn);
        let recreated_db_token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [3; OWNER_NONCE_BYTES],
            PRODUCTION_LIMITS,
            10_003,
        )
        .expect("claim recreated database")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected recreated database owner, got {other:?}"),
        };
        assert_eq!(old_token.generation, recreated_db_token.generation);
        assert_eq!(
            renew_claim_at(dir.path(), &binding, old_token, 10_004),
            Err(SubmitIdempotencyError::InvalidTransition)
        );
        renew_claim_at(dir.path(), &binding, recreated_db_token, 10_004)
            .expect("current recreated owner renews");
    }

    #[test]
    fn global_capacity_reserves_every_ambiguous_receipt_without_eviction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = binding(10, "capacity-first");
        let second = binding(10, "capacity-second");
        let record_bytes =
            new_record_logical_bytes(&first, PRODUCTION_LIMITS).expect("bounded record size");
        let limits = StoreLimits {
            max_records: 10,
            max_logical_bytes: record_bytes
                .checked_mul(2)
                .and_then(|value| value.checked_sub(1))
                .expect("test capacity"),
            ..PRODUCTION_LIMITS
        };
        let first_token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &first,
            [1; OWNER_NONCE_BYTES],
            limits,
            1_000,
        )
        .expect("first claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected first owner, got {other:?}"),
        };
        transition_from_active_owner_at(
            dir.path(),
            &first,
            first_token,
            STATE_IN_DOUBT,
            None,
            1_001,
        )
        .expect("mark first in doubt");
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &second,
                [2; OWNER_NONCE_BYTES],
                limits,
                1_002,
            ),
            Err(SubmitIdempotencyError::CapacityExceeded)
        );
        assert_eq!(
            lookup_at(dir.path(), &first, 1_003),
            Ok(Some(StoredSubmitState::InDoubt)),
            "capacity pressure must never evict an ambiguous effect"
        );
        assert!(!SubmitIdempotencyError::CapacityExceeded.is_retryable());
    }

    #[test]
    fn reserved_headroom_allows_terminal_receipt_without_overcommit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(10, "terminal-headroom");
        let exact_capacity =
            new_record_logical_bytes(&binding, PRODUCTION_LIMITS).expect("bounded record size");
        let limits = StoreLimits {
            max_records: 1,
            max_logical_bytes: exact_capacity,
            ..PRODUCTION_LIMITS
        };
        let token = match claim_with_nonce_limits_and_time(
            dir.path(),
            &binding,
            [9; OWNER_NONCE_BYTES],
            limits,
            2_000,
        )
        .expect("claim with exact headroom")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected owner, got {other:?}"),
        };
        transition_from_active_owner_at(
            dir.path(),
            &binding,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            2_001,
        )
        .expect("mark effect pending");
        let receipt = receipt(&binding, SubmitReceiptState::Submitted);
        complete(dir.path(), &binding, token, &receipt).expect("reserved receipt completes");
        assert_eq!(
            claim(dir.path(), &binding),
            Ok(ClaimOutcome::Completed(receipt))
        );
    }

    fn claim_at(
        ft_dir: &Path,
        binding: &SubmitIdempotencyBinding,
        limits: StoreLimits,
        now: i64,
    ) -> ClaimToken {
        match claim_with_nonce_limits_and_time(ft_dir, binding, [4; OWNER_NONCE_BYTES], limits, now)
            .expect("claim")
        {
            ClaimOutcome::Claimed(token) => token,
            other => panic!("expected a fresh claim, got {other:?}"),
        }
    }

    fn row_count(ft_dir: &Path) -> i64 {
        raw_connection(ft_dir)
            .query_row(
                "SELECT COUNT(*) FROM verified_submit_idempotency",
                [],
                |row| row.get(0),
            )
            .expect("count rows")
    }

    #[test]
    fn capacity_pressure_evicts_only_settled_rows_past_their_retention_horizon() {
        let dir = tempfile::tempdir().expect("tempdir");
        let limits = StoreLimits {
            max_records: 4,
            completed_retention_ms: 1_000,
            retryable_retention_ms: 100,
            ..PRODUCTION_LIMITS
        };
        let completed = binding(20, "evict-completed");
        let in_doubt = binding(20, "evict-in-doubt");
        let pending = binding(20, "evict-pending");
        let retryable = binding(20, "evict-retryable");
        let completed_receipt = receipt(&completed, SubmitReceiptState::Submitted);
        let token = claim_at(dir.path(), &completed, limits, 1_000);
        transition_from_active_owner_at(
            dir.path(),
            &completed,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            1_000,
        )
        .expect("mark effect applied");
        complete_at(dir.path(), &completed, token, &completed_receipt, 1_000)
            .expect("complete receipt");
        assert_eq!(persisted_updated_at(dir.path(), &completed), 1_000);
        let token = claim_at(dir.path(), &in_doubt, limits, 1_000);
        transition_from_active_owner_at(dir.path(), &in_doubt, token, STATE_IN_DOUBT, None, 1_000)
            .expect("mark in doubt");
        let token = claim_at(dir.path(), &pending, limits, 1_000);
        transition_from_active_owner_at(
            dir.path(),
            &pending,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            1_000,
        )
        .expect("mark effect applied");
        let token = claim_at(dir.path(), &retryable, limits, 1_000);
        transition_from_active_owner_at(
            dir.path(),
            &retryable,
            token,
            STATE_RETRYABLE,
            Some(RetryableReason::PolicyDenied),
            1_000,
        )
        .expect("mark retryable");

        // At the retryable horizon nothing has expired yet.
        let first_new = binding(20, "evict-first-new");
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &first_new,
                [5; OWNER_NONCE_BYTES],
                limits,
                1_100,
            ),
            Err(SubmitIdempotencyError::CapacityExceeded)
        );
        assert_eq!(row_count(dir.path()), 4);

        // One millisecond later only the retryable row is a candidate; the
        // completed receipt, still inside its horizon, replays exactly.
        claim_at(dir.path(), &first_new, limits, 1_101);
        assert_eq!(lookup_at(dir.path(), &retryable, 1_102), Ok(None));
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &completed,
                [6; OWNER_NONCE_BYTES],
                limits,
                2_000,
            ),
            Ok(ClaimOutcome::Completed(completed_receipt))
        );
        let second_new = binding(20, "evict-second-new");
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &second_new,
                [7; OWNER_NONCE_BYTES],
                limits,
                2_000,
            ),
            Err(SubmitIdempotencyError::CapacityExceeded)
        );
        claim_at(dir.path(), &second_new, limits, 2_001);
        assert_eq!(lookup_at(dir.path(), &completed, 2_002), Ok(None));

        // Unresolved authority is never evicted, however old: the store stays
        // full of active, effect-applied, and in-doubt rows.
        let third_new = binding(20, "evict-third-new");
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &third_new,
                [8; OWNER_NONCE_BYTES],
                limits,
                4_102_444_800_000,
            ),
            Err(SubmitIdempotencyError::CapacityExceeded)
        );
        assert_eq!(row_count(dir.path()), 4);
        assert_eq!(
            lookup_at(dir.path(), &in_doubt, 3_000),
            Ok(Some(StoredSubmitState::InDoubt))
        );
        assert_eq!(
            lookup_at(dir.path(), &pending, 3_000),
            Ok(Some(StoredSubmitState::EffectAppliedReceiptPending))
        );
    }

    #[test]
    fn retryable_reclaim_under_pressure_never_evicts_its_own_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(21, "evict-self");
        let record_bytes =
            new_record_logical_bytes(&binding, PRODUCTION_LIMITS).expect("bounded record size");
        let roomy = StoreLimits {
            max_records: 1,
            max_logical_bytes: record_bytes,
            retryable_retention_ms: 100,
            ..PRODUCTION_LIMITS
        };
        let token = claim_at(dir.path(), &binding, roomy, 1_000);
        transition_from_active_owner_at(
            dir.path(),
            &binding,
            token,
            STATE_RETRYABLE,
            Some(RetryableReason::ApprovalRequired),
            1_000,
        )
        .expect("mark retryable");
        let tight = StoreLimits {
            max_logical_bytes: record_bytes.checked_sub(1).expect("test capacity"),
            ..roomy
        };
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &binding,
                [3; OWNER_NONCE_BYTES],
                tight,
                50_000,
            ),
            Err(SubmitIdempotencyError::CapacityExceeded),
            "the expired row being re-claimed is not an eviction candidate"
        );
        assert_eq!(
            lookup_at(dir.path(), &binding, 50_001),
            Ok(Some(StoredSubmitState::Retryable(
                RetryableReason::ApprovalRequired
            )))
        );
        assert_eq!(claim_at(dir.path(), &binding, roomy, 50_002).generation, 2);
    }

    #[test]
    fn malformed_eviction_limits_fail_closed_before_opening_the_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(23, "malformed-eviction");
        for limits in [
            StoreLimits {
                eviction_batch_rows: 0,
                ..PRODUCTION_LIMITS
            },
            StoreLimits {
                eviction_batch_rows: -1,
                ..PRODUCTION_LIMITS
            },
            StoreLimits {
                eviction_batches_per_admission: 0,
                ..PRODUCTION_LIMITS
            },
            StoreLimits {
                completed_retention_ms: -1,
                ..PRODUCTION_LIMITS
            },
            StoreLimits {
                retryable_retention_ms: -1,
                ..PRODUCTION_LIMITS
            },
        ] {
            assert_eq!(
                claim_with_nonce_limits_and_time(
                    dir.path(),
                    &binding,
                    [2; OWNER_NONCE_BYTES],
                    limits,
                    1_000,
                ),
                Err(SubmitIdempotencyError::CapacityExceeded)
            );
        }
        assert!(
            !database_path(dir.path()).exists(),
            "limit validation precedes store creation"
        );
    }

    #[test]
    fn byte_pressure_keeps_evicting_until_admission_and_keeps_refused_progress() {
        let dir = tempfile::tempdir().expect("tempdir");
        let roomy = StoreLimits {
            completed_retention_ms: 1_000,
            ..PRODUCTION_LIMITS
        };
        // Fixed-width caller keys give every completed row the same size.
        let fill: Vec<_> = (0..20)
            .map(|index| binding(25, &format!("fill-{index:02}")))
            .collect();
        for item in &fill {
            let token = claim_at(dir.path(), item, roomy, 1_000);
            transition_from_active_owner_at(
                dir.path(),
                item,
                token,
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                None,
                1_000,
            )
            .expect("mark effect applied");
            complete_at(dir.path(), item, token, &receipt_for(item), 1_000)
                .expect("complete receipt");
        }
        let (records, bytes) =
            store_usage(&raw_connection(dir.path()), roomy).expect("store usage");
        assert_eq!(records, 20);
        let row = bytes / 20;
        assert_eq!(row * 20, bytes, "every completed row has the same size");
        let new_key = binding(25, "fill-new");
        let record = new_record_logical_bytes(&new_key, roomy).expect("record bytes");
        // Admission fits only once at most two completed rows remain, so it
        // needs 18 evictions; one row per batch and 16 batches per admission.
        let tight = StoreLimits {
            max_logical_bytes: 2 * row + record,
            eviction_batch_rows: 1,
            eviction_batches_per_admission: 16,
            ..roomy
        };
        assert_eq!(
            claim_with_nonce_limits_and_time(
                dir.path(),
                &new_key,
                [9; OWNER_NONCE_BYTES],
                tight,
                10_000,
            ),
            Err(SubmitIdempotencyError::CapacityExceeded)
        );
        assert_eq!(
            row_count(dir.path()),
            4,
            "a refused admission keeps the 16 expired rows it evicted"
        );
        // The next admission needs only two more batches and succeeds.
        claim_at(dir.path(), &new_key, tight, 10_001);
        assert_eq!(row_count(dir.path()), 3);
        assert_eq!(
            lookup_at(dir.path(), &new_key, 10_002),
            Ok(Some(StoredSubmitState::ActiveOwner))
        );
    }

    #[test]
    fn census_without_a_store_is_none_and_never_creates_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(census(dir.path()), Ok(None));
        assert!(!database_path(dir.path()).exists());
    }

    #[test]
    fn published_census_is_the_last_one_published_and_none_withdraws_it() {
        let stranded = SubmitIdempotencyCensus {
            in_doubt: 3,
            oldest_unresolved_updated_unix_ms: Some(42),
            ..SubmitIdempotencyCensus::default()
        };
        let before = now_unix_ms();
        publish_census(Some(stranded));
        let (published, taken_at) = published_census().expect("published");
        assert_eq!(published, stranded);
        assert!(taken_at >= before, "{taken_at} < {before}");
        publish_census(None);
        assert_eq!(published_census(), None);
    }

    #[test]
    fn census_counts_states_bytes_and_retention_eligibility_exactly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let limits = PRODUCTION_LIMITS;
        let completed = binding(24, "census-completed");
        let retryable = binding(24, "census-retryable");
        let in_doubt = binding(24, "census-in-doubt");
        let pending = binding(24, "census-pending");
        let active = binding(24, "census-active");
        let token = claim_at(dir.path(), &completed, limits, 1_000);
        transition_from_active_owner_at(
            dir.path(),
            &completed,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            1_000,
        )
        .expect("mark effect applied");
        complete_at(
            dir.path(),
            &completed,
            token,
            &receipt_for(&completed),
            1_000,
        )
        .expect("complete receipt");
        let token = claim_at(dir.path(), &retryable, limits, 1_000);
        transition_from_active_owner_at(
            dir.path(),
            &retryable,
            token,
            STATE_RETRYABLE,
            Some(RetryableReason::PolicyDenied),
            1_000,
        )
        .expect("mark retryable");
        let token = claim_at(dir.path(), &in_doubt, limits, 1_000);
        transition_from_active_owner_at(dir.path(), &in_doubt, token, STATE_IN_DOUBT, None, 1_000)
            .expect("mark in doubt");
        let token = claim_at(dir.path(), &pending, limits, 2_000);
        transition_from_active_owner_at(
            dir.path(),
            &pending,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            2_000,
        )
        .expect("mark effect applied");
        claim_at(dir.path(), &active, limits, 3_000);

        let (records, bytes) =
            store_usage(&raw_connection(dir.path()), limits).expect("store usage");
        let retryable_bytes = new_record_logical_bytes(&retryable, limits)
            .expect("record bytes")
            .checked_sub(limits.receipt_reserve_bytes)
            .expect("retryable rows hold no receipt reserve");
        let after_retryable_horizon = 1_000 + RETRYABLE_RETENTION_MS + 1;
        let first = census_with_limits_at(dir.path(), limits, after_retryable_horizon)
            .expect("census")
            .expect("store exists");
        assert_eq!(
            first,
            SubmitIdempotencyCensus {
                active_owner: 1,
                effect_applied_receipt_pending: 1,
                in_doubt: 1,
                completed: 1,
                retryable: 1,
                logical_bytes: u64::try_from(bytes).expect("bytes"),
                evictable_records: 1,
                evictable_logical_bytes: u64::try_from(retryable_bytes).expect("bytes"),
                oldest_unresolved_updated_unix_ms: Some(1_000),
                max_records: u64::try_from(MAX_STORE_RECORDS).expect("records"),
                max_logical_bytes: u64::try_from(MAX_STORE_LOGICAL_BYTES).expect("bytes"),
            }
        );
        assert_eq!(i64::try_from(first.records()).expect("records"), records);
        assert_eq!(first.unresolved(), 3);
        assert!(first.admits_new_key());

        // Past the completed horizon both settled rows are eligible, and the
        // census agrees exactly with what eviction then deletes.
        let after_completed_horizon = 1_000 + COMPLETED_RETENTION_MS + 1;
        let second = census_with_limits_at(dir.path(), limits, after_completed_horizon)
            .expect("census")
            .expect("store exists");
        assert_eq!(second.evictable_records, 2);
        let evicted = evict_expired_settled_rows_locked(
            &raw_connection(dir.path()),
            "",
            limits,
            after_completed_horizon,
        )
        .expect("evict expired rows");
        assert_eq!(
            u64::try_from(evicted).expect("evicted"),
            second.evictable_records
        );
        let third = census_with_limits_at(dir.path(), limits, after_completed_horizon)
            .expect("census")
            .expect("store exists");
        assert_eq!(third.records(), 3);
        assert_eq!(third.evictable_records, 0);
        assert_eq!(third.logical_bytes, second.pinned_logical_bytes());
    }

    #[test]
    fn census_admission_verdict_counts_only_pinned_rows() {
        let record = MAX_NEW_RECORD_LOGICAL_BYTES as u64;
        let base = SubmitIdempotencyCensus {
            max_records: 10,
            max_logical_bytes: 10 * record,
            ..SubmitIdempotencyCensus::default()
        };
        let expired_settled = SubmitIdempotencyCensus {
            completed: 10,
            logical_bytes: 10 * record,
            evictable_records: 10,
            evictable_logical_bytes: 10 * record,
            ..base
        };
        assert!(
            expired_settled.admits_new_key(),
            "a full store of expired settled rows still admits"
        );
        let one_free_slot = SubmitIdempotencyCensus {
            in_doubt: 9,
            logical_bytes: 9 * record,
            ..base
        };
        assert!(one_free_slot.admits_new_key());
        let records_pinned = SubmitIdempotencyCensus {
            in_doubt: 10,
            logical_bytes: 10 * record,
            ..base
        };
        assert!(!records_pinned.admits_new_key());
        let bytes_pinned = SubmitIdempotencyCensus {
            in_doubt: 1,
            logical_bytes: 9 * record + 1,
            ..base
        };
        assert!(!bytes_pinned.admits_new_key());
    }

    #[test]
    fn largest_new_record_bound_matches_a_maximal_binding() {
        assert_eq!(
            new_record_logical_bytes(&binding(u64::MAX, "largest"), PRODUCTION_LIMITS),
            Ok(MAX_NEW_RECORD_LOGICAL_BYTES)
        );
    }

    /// Complete one unique key every 100 ms and return the store's record and
    /// logical-byte high-water marks.
    fn run_unique_key_workload(limits: StoreLimits, keys: usize) -> (i64, i64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let bindings: Vec<_> = (0..keys)
            .map(|index| binding(22, &format!("workload-{index}")))
            .collect();
        let mut high_water = (0, 0);
        for (index, binding) in bindings.iter().enumerate() {
            let now = 10_000 + 100 * i64::try_from(index).expect("small index");
            let token = claim_at(dir.path(), binding, limits, now);
            transition_from_active_owner_at(
                dir.path(),
                binding,
                token,
                STATE_EFFECT_APPLIED_RECEIPT_PENDING,
                None,
                now,
            )
            .expect("mark effect applied");
            complete_at(dir.path(), binding, token, &receipt_for(binding), now)
                .expect("complete receipt");
            let (records, bytes) =
                store_usage(&raw_connection(dir.path()), limits).expect("store usage");
            high_water = (high_water.0.max(records), high_water.1.max(bytes));
            // The oldest receipt inside the retention horizon replays exactly.
            let oldest_retained = &bindings[index.saturating_sub(9)];
            assert_eq!(
                claim_with_nonce_limits_and_time(
                    dir.path(),
                    oldest_retained,
                    [1; OWNER_NONCE_BYTES],
                    limits,
                    now,
                ),
                Ok(ClaimOutcome::Completed(receipt_for(oldest_retained)))
            );
        }
        assert_eq!(
            lookup_at(dir.path(), &bindings[0], 10_000_000),
            Ok(None),
            "the workload must have evicted its oldest receipt"
        );
        high_water
    }

    fn receipt_for(binding: &SubmitIdempotencyBinding) -> SubmitReceipt {
        receipt(binding, SubmitReceiptState::Submitted)
    }

    /// The logical bytes the store charges one completed workload row, read
    /// from its own accounting. "workload-0" is the shortest workload key, so
    /// no workload row is smaller.
    fn completed_workload_record_bytes(limits: StoreLimits) -> i64 {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(22, "workload-0");
        let token = claim_at(dir.path(), &binding, limits, 10_000);
        transition_from_active_owner_at(
            dir.path(),
            &binding,
            token,
            STATE_EFFECT_APPLIED_RECEIPT_PENDING,
            None,
            10_000,
        )
        .expect("mark effect applied");
        complete_at(dir.path(), &binding, token, &receipt_for(&binding), 10_000)
            .expect("complete receipt");
        let (records, bytes) =
            store_usage(&raw_connection(dir.path()), limits).expect("store usage");
        assert_eq!(records, 1);
        bytes
    }

    #[test]
    fn unique_keys_past_the_ceiling_keep_admitting_within_bounded_usage() {
        let record_bound = StoreLimits {
            max_records: 16,
            completed_retention_ms: 1_000,
            eviction_batch_rows: 4,
            ..PRODUCTION_LIMITS
        };
        let (records, bytes) = run_unique_key_workload(record_bound, 60);
        assert!(records <= record_bound.max_records, "records {records}");
        assert!(bytes <= record_bound.max_logical_bytes, "bytes {bytes}");

        let record_bytes = new_record_logical_bytes(&binding(22, "workload-0"), PRODUCTION_LIMITS)
            .expect("bounded record size");
        let byte_bound = StoreLimits {
            max_records: PRODUCTION_LIMITS.max_records,
            max_logical_bytes: record_bytes.checked_mul(2).expect("test capacity"),
            ..record_bound
        };
        // A completed row holds only its receipt, far less than the reserve a
        // new claim needs, so byte pressure starts only once completed rows
        // fill the one reserved record's worth of the ceiling. Run twice that
        // many keys, sized from the store's own accounting: a fixed count fell
        // short of the ceiling once the reserve grew to cover observations.
        let completed_bytes = completed_workload_record_bytes(byte_bound);
        let keys = usize::try_from(record_bytes / completed_bytes)
            .expect("small row count")
            .checked_mul(2)
            .expect("test capacity");
        let (records, bytes) = run_unique_key_workload(byte_bound, keys);
        assert!(bytes <= byte_bound.max_logical_bytes, "bytes {bytes}");
        assert!(
            records < i64::try_from(keys).expect("small key count"),
            "byte pressure must have evicted, records {records}"
        );
    }

    #[test]
    fn proven_pre_effect_receipts_cannot_be_completed() {
        for (suffix, state) in [
            ("policy-denied", SubmitReceiptState::PolicyDenied),
            ("approval-required", SubmitReceiptState::RequiresApproval),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let binding = binding(10, suffix);
            let token = claim_token(dir.path(), &binding);
            assert_eq!(
                complete(dir.path(), &binding, token, &receipt(&binding, state)),
                Err(SubmitIdempotencyError::ReceiptInvalid)
            );
            assert_eq!(
                lookup(dir.path(), &binding),
                Ok(Some(StoredSubmitState::ActiveOwner)),
                "a rejected completion must not mutate the claim"
            );
        }
    }

    #[test]
    fn mismatched_pane_request_and_schema_fail_closed() {
        for (suffix, column, replacement, expected) in [
            (
                "pane",
                "pane_id",
                "999",
                SubmitIdempotencyError::RecordCorrupt,
            ),
            (
                "request",
                "request_sha256",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                SubmitIdempotencyError::RequestConflict,
            ),
            (
                "effect",
                "effect_sha256",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                SubmitIdempotencyError::RequestConflict,
            ),
            (
                "schema",
                "schema_version",
                "999",
                SubmitIdempotencyError::RecordCorrupt,
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let binding = binding(11, suffix);
            let _token = claim_token(dir.path(), &binding);
            let conn = raw_connection(dir.path());
            let sql = format!(
                "UPDATE verified_submit_idempotency SET {column} = ?1 WHERE idempotency_key = ?2"
            );
            conn.execute(&sql, params![replacement, binding.key()])
                .expect("corrupt binding");
            assert_eq!(
                lookup(dir.path(), &binding),
                Err(expected),
                "{column} mismatch must fail closed"
            );
        }
    }

    #[test]
    fn malformed_and_oversize_completed_receipts_fail_before_allocation() {
        let invalid_dir = tempfile::tempdir().expect("tempdir");
        let invalid_binding = binding(12, "invalid-json");
        let _token = claim_token(invalid_dir.path(), &invalid_binding);
        let conn = raw_connection(invalid_dir.path());
        conn.execute(
            "UPDATE verified_submit_idempotency SET state = ?1, receipt_json = ?2, lease_expires_unix_ms = NULL \
             WHERE idempotency_key = ?3",
            params![STATE_COMPLETED, "not-json", invalid_binding.key()],
        )
        .expect("inject invalid json");
        assert_eq!(
            lookup(invalid_dir.path(), &invalid_binding),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );

        let oversize_dir = tempfile::tempdir().expect("tempdir");
        let oversize_binding = binding(13, "oversize-db");
        let _token = claim_token(oversize_dir.path(), &oversize_binding);
        let conn = raw_connection(oversize_dir.path());
        conn.pragma_update(None, "ignore_check_constraints", true)
            .expect("disable checks for corruption fixture");
        conn.execute(
            "UPDATE verified_submit_idempotency SET state = ?1, receipt_json = ?2, lease_expires_unix_ms = NULL \
             WHERE idempotency_key = ?3",
            params![
                STATE_COMPLETED,
                "x".repeat(MAX_RECEIPT_JSON_BYTES + 1),
                oversize_binding.key(),
            ],
        )
        .expect("inject oversize receipt");
        assert_eq!(
            lookup(oversize_dir.path(), &oversize_binding),
            Err(SubmitIdempotencyError::ReceiptOversize)
        );
    }

    #[test]
    fn completed_receipt_envelope_is_exact_and_fully_bound() {
        for field in [
            "schema_version",
            "internal_claim_key",
            "pane_id",
            "request_sha256",
            "effect_sha256",
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let request_binding = binding(13, field);
            let token = claim_token(dir.path(), &request_binding);
            mark_effect_applied_receipt_pending(dir.path(), &request_binding, token)
                .expect("mark pending");
            complete(
                dir.path(),
                &request_binding,
                token,
                &receipt(&request_binding, SubmitReceiptState::Submitted),
            )
            .expect("complete");
            let conn = raw_connection(dir.path());
            let json: String = conn
                .query_row(
                    "SELECT receipt_json FROM verified_submit_idempotency \
                     WHERE idempotency_key = ?1",
                    [request_binding.key()],
                    |row| row.get(0),
                )
                .expect("read envelope");
            let mut value: serde_json::Value =
                serde_json::from_str(&json).expect("parse envelope fixture");
            value[field] = match field {
                "schema_version" => serde_json::json!(RECEIPT_SCHEMA_VERSION + 1),
                "internal_claim_key" => serde_json::json!(binding(99, "other").key()),
                "pane_id" => serde_json::json!(99),
                "request_sha256" => serde_json::json!(
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                ),
                "effect_sha256" => serde_json::json!(
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                ),
                _ => unreachable!(),
            };
            conn.execute(
                "UPDATE verified_submit_idempotency SET receipt_json = ?1 \
                 WHERE idempotency_key = ?2",
                params![value.to_string(), request_binding.key()],
            )
            .expect("tamper envelope");
            assert_eq!(
                lookup(dir.path(), &request_binding),
                Err(SubmitIdempotencyError::RecordCorrupt),
                "envelope {field} mismatch must fail closed"
            );
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let request_binding = binding(13, "unknown-field");
        let token = claim_token(dir.path(), &request_binding);
        mark_effect_applied_receipt_pending(dir.path(), &request_binding, token)
            .expect("mark pending");
        complete(
            dir.path(),
            &request_binding,
            token,
            &receipt(&request_binding, SubmitReceiptState::Submitted),
        )
        .expect("complete");
        let conn = raw_connection(dir.path());
        let json: String = conn
            .query_row(
                "SELECT receipt_json FROM verified_submit_idempotency \
                 WHERE idempotency_key = ?1",
                [request_binding.key()],
                |row| row.get(0),
            )
            .expect("read envelope");
        let mut value: serde_json::Value =
            serde_json::from_str(&json).expect("parse envelope fixture");
        value["unexpected"] = serde_json::json!(true);
        conn.execute(
            "UPDATE verified_submit_idempotency SET receipt_json = ?1 \
             WHERE idempotency_key = ?2",
            params![value.to_string(), request_binding.key()],
        )
        .expect("add unknown field");
        assert_eq!(
            lookup(dir.path(), &request_binding),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );

        value
            .as_object_mut()
            .expect("receipt envelope object")
            .remove("unexpected");
        value["receipt"]["unexpected"] = serde_json::json!(true);
        conn.execute(
            "UPDATE verified_submit_idempotency SET receipt_json = ?1 \
             WHERE idempotency_key = ?2",
            params![value.to_string(), request_binding.key()],
        )
        .expect("add unknown receipt field");
        assert_eq!(
            lookup(dir.path(), &request_binding),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );

        value["receipt"]
            .as_object_mut()
            .expect("stored receipt object")
            .remove("unexpected");
        value["receipt"]["state"] = serde_json::json!("policy_denied");
        conn.execute(
            "UPDATE verified_submit_idempotency SET receipt_json = ?1 \
             WHERE idempotency_key = ?2",
            params![value.to_string(), request_binding.key()],
        )
        .expect("substitute pre-effect completed state");
        assert_eq!(
            lookup(dir.path(), &request_binding),
            Err(SubmitIdempotencyError::ReceiptInvalid)
        );
    }

    #[test]
    fn initialized_database_never_recreates_a_missing_claim_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(13, "missing-table");
        let _token = claim_token(dir.path(), &binding);
        raw_connection(dir.path())
            .execute_batch("DROP TABLE verified_submit_idempotency")
            .expect("corrupt schema fixture");
        assert_eq!(
            lookup(dir.path(), &binding),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );
    }

    #[test]
    fn initialized_database_requires_the_binary_ordered_request_lookup_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(13, "missing-request-index");
        let _token = claim_token(dir.path(), &binding);
        raw_connection(dir.path())
            .execute_batch("DROP INDEX verified_submit_idempotency_request_lookup")
            .expect("corrupt request lookup fixture");
        assert_eq!(
            lookup(dir.path(), &binding),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );
        raw_connection(dir.path())
            .execute_batch(
                "CREATE INDEX verified_submit_idempotency_request_lookup \
                 ON verified_submit_idempotency (request_sha256 COLLATE NOCASE, pane_id COLLATE BINARY)",
            )
            .expect("install reversed non-binary request lookup fixture");
        assert_eq!(
            lookup(dir.path(), &binding),
            Err(SubmitIdempotencyError::SchemaMismatch),
            "request lookup order and BINARY collation are schema authority"
        );
    }

    #[test]
    fn initialized_database_rejects_claim_side_effect_triggers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(13, "claim-trigger");
        let _token = claim_token(dir.path(), &binding);
        raw_connection(dir.path())
            .execute_batch(
                "CREATE TRIGGER delete_verified_submit_claim \
                 AFTER INSERT ON verified_submit_idempotency \
                 BEGIN \
                     DELETE FROM verified_submit_idempotency \
                     WHERE idempotency_key = NEW.idempotency_key; \
                 END;",
            )
            .expect("corrupt trigger fixture");
        assert_eq!(
            lookup(dir.path(), &binding),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );
    }

    #[test]
    fn unsupported_database_schema_version_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(13, "schema-version");
        let _token = claim_token(dir.path(), &binding);
        raw_connection(dir.path())
            .pragma_update(None, "user_version", STORE_SCHEMA_VERSION + 1)
            .expect("corrupt schema version fixture");
        assert_eq!(
            lookup(dir.path(), &binding),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );
    }

    #[test]
    fn application_id_and_blank_unrelated_database_fail_closed() {
        let app_dir = tempfile::tempdir().expect("tempdir");
        let app_binding = binding(13, "application-id");
        let _token = claim_token(app_dir.path(), &app_binding);
        raw_connection(app_dir.path())
            .pragma_update(None, "application_id", STORE_APPLICATION_ID + 1)
            .expect("corrupt application id fixture");
        assert_eq!(
            lookup(app_dir.path(), &app_binding),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );

        let unrelated_dir = tempfile::tempdir().expect("tempdir");
        let conn = raw_connection(unrelated_dir.path());
        conn.execute_batch("CREATE TABLE unrelated(value INTEGER)")
            .expect("create unrelated blank-header schema");
        drop(conn);
        assert_eq!(
            claim(unrelated_dir.path(), &binding(13, "unrelated")),
            Err(SubmitIdempotencyError::SchemaMismatch)
        );
        let journal_mode: String = raw_connection(unrelated_dir.path())
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("read unrelated database journal mode");
        assert_eq!(
            journal_mode.to_ascii_lowercase(),
            "delete",
            "schema preflight must reject an unrelated database before WAL mutates it"
        );
    }

    #[test]
    fn incoming_oversize_report_leaves_conservative_in_doubt_claim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(14, "oversize-input");
        let token = claim_token(dir.path(), &binding);
        let mut oversized = receipt(&binding, SubmitReceiptState::Submitted);
        oversized.evidence_rule_ids = vec!["x".repeat(MAX_RECEIPT_FIELD_BYTES + 1)];
        mark_effect_applied_receipt_pending(dir.path(), &binding, token).expect("mark pending");
        assert_eq!(
            complete(dir.path(), &binding, token, &oversized),
            Err(SubmitIdempotencyError::ReceiptOversize)
        );
        assert_eq!(
            claim(dir.path(), &binding),
            Ok(ClaimOutcome::EffectAppliedReceiptPending)
        );
    }

    #[test]
    fn every_legacy_store_shape_fails_closed_without_migration() {
        let file_dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(file_dir.path().join(LEGACY_STORE_NAME), b"legacy sentinel")
            .expect("legacy file fixture");
        assert_eq!(
            claim(file_dir.path(), &binding(15, "legacy-file")),
            Err(SubmitIdempotencyError::LegacyStorePresent)
        );
        assert!(!database_path(file_dir.path()).exists());

        let directory_dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(directory_dir.path().join(LEGACY_STORE_NAME))
            .expect("legacy directory fixture");
        assert_eq!(
            lookup(directory_dir.path(), &binding(15, "legacy-directory")),
            Err(SubmitIdempotencyError::LegacyStorePresent)
        );
        assert!(!database_path(directory_dir.path()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn database_symlink_is_rejected_without_following_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.sqlite3");
        std::fs::write(&target, b"must remain untouched").expect("write target");
        symlink(&target, database_path(dir.path())).expect("create symlink");
        let binding = binding(15, "symlink");
        assert_eq!(
            claim(dir.path(), &binding),
            Err(SubmitIdempotencyError::SymlinkRejected)
        );
        assert_eq!(
            std::fs::read(&target).expect("read target"),
            b"must remain untouched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_journal_sidecar_symlinks_are_rejected_before_database_creation() {
        use std::os::unix::fs::symlink;

        for (index, filename) in STORE_AUXILIARY_FILENAMES.into_iter().enumerate() {
            let dir = tempfile::tempdir().expect("tempdir");
            let target = dir.path().join(format!("sidecar-target-{index}"));
            std::fs::write(&target, b"must remain untouched").expect("write sidecar target");
            symlink(&target, dir.path().join(filename)).expect("create sidecar symlink");
            assert_eq!(
                claim(dir.path(), &binding(15, filename)),
                Err(SubmitIdempotencyError::SymlinkRejected),
                "sidecar {filename} must be rejected"
            );
            assert_eq!(
                std::fs::read(&target).expect("read sidecar target"),
                b"must remain untouched"
            );
            assert!(
                !database_path(dir.path()).exists(),
                "sidecar rejection must precede database creation"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn database_and_known_journal_sidecars_are_hardened_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let binding = binding(15, "private-store-files");
        let _token = claim_token(dir.path(), &binding);
        assert_eq!(
            std::fs::metadata(database_path(dir.path()))
                .expect("database metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        for filename in STORE_AUXILIARY_FILENAMES {
            let path = dir.path().join(filename);
            std::fs::write(&path, b"sidecar fixture").expect("write sidecar fixture");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))
                .expect("make sidecar fixture permissive");
        }
        let pinned = CapDir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
            .expect("pin test store directory");
        harden_store_auxiliary_leaves(&pinned).expect("harden sidecar fixtures");
        for filename in STORE_AUXILIARY_FILENAMES {
            assert_eq!(
                std::fs::metadata(dir.path().join(filename))
                    .expect("sidecar metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "sidecar {filename} must be owner-only"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_and_ancestor_directory_symlinks_are_rejected() {
        use std::os::unix::fs::symlink;

        let legacy_dir = tempfile::tempdir().expect("tempdir");
        let legacy_target = legacy_dir.path().join("legacy-target");
        std::fs::write(&legacy_target, b"legacy sentinel").expect("write legacy target");
        symlink(&legacy_target, legacy_dir.path().join(LEGACY_STORE_NAME))
            .expect("legacy symlink fixture");
        assert_eq!(
            claim(legacy_dir.path(), &binding(15, "legacy-symlink")),
            Err(SubmitIdempotencyError::LegacyStorePresent)
        );

        let ancestor_root = tempfile::tempdir().expect("tempdir");
        let real_parent = ancestor_root.path().join("real-parent");
        std::fs::create_dir(&real_parent).expect("real parent");
        let linked_parent = ancestor_root.path().join("linked-parent");
        symlink(&real_parent, &linked_parent).expect("ancestor symlink fixture");
        let nested_store = linked_parent.join("nested-ft");
        assert_eq!(
            claim(&nested_store, &binding(15, "ancestor-symlink")),
            Err(SubmitIdempotencyError::SymlinkRejected)
        );
        assert!(!real_parent.join("nested-ft").exists());
    }

    /// ft-7h5da.3.5.4: a planted hard link, FIFO or directory at the database
    /// name or any journal sidecar name fails closed without being opened.
    /// The hard link's other name keeps its contents, and a bad sidecar is
    /// refused before the database is created.
    #[cfg(unix)]
    #[test]
    fn hostile_hard_links_fifos_and_directories_at_store_names_fail_closed() {
        let open_failure = |site| Err(SubmitIdempotencyError::OpenFailed { site });
        for (index, filename) in std::iter::once(STORE_FILENAME)
            .chain(STORE_AUXILIARY_FILENAMES)
            .enumerate()
        {
            let is_database = filename == STORE_FILENAME;

            let dir = tempfile::tempdir().expect("tempdir");
            let outside = dir.path().join(format!("outside-{index}"));
            std::fs::write(&outside, b"planted").expect("write link target");
            std::fs::hard_link(&outside, dir.path().join(filename)).expect("plant hard link");
            assert_eq!(
                claim(dir.path(), &binding(17, filename)),
                open_failure(SubmitIdempotencyOpenFailureSite::LeafLinkCount),
                "hard link at {filename}"
            );
            assert_eq!(
                std::fs::read(&outside).expect("read link target"),
                b"planted"
            );
            if !is_database {
                assert!(!database_path(dir.path()).exists(), "{filename}");
            }

            let non_regular_site = if is_database {
                SubmitIdempotencyOpenFailureSite::DatabaseType
            } else {
                SubmitIdempotencyOpenFailureSite::LeafType
            };
            let fifo_dir = tempfile::tempdir().expect("tempdir");
            let status = std::process::Command::new("mkfifo")
                .arg(fifo_dir.path().join(filename))
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo {filename}");
            assert_eq!(
                claim(fifo_dir.path(), &binding(17, filename)),
                open_failure(non_regular_site),
                "FIFO at {filename}"
            );

            let directory_dir = tempfile::tempdir().expect("tempdir");
            std::fs::create_dir(directory_dir.path().join(filename)).expect("plant directory");
            assert_eq!(
                claim(directory_dir.path(), &binding(17, filename)),
                open_failure(non_regular_site),
                "directory at {filename}"
            );
        }
    }

    #[cfg(unix)]
    const REAL_SIDECAR_PROBE_ENV: &str = "FT_SUBMIT_STORE_REAL_SIDECAR_PROBE";
    #[cfg(unix)]
    const CRASH_WRITER_ENV: &str = "FT_SUBMIT_STORE_CRASH_WRITER";
    #[cfg(unix)]
    const CRASH_WRITER_EXIT_CODE: i32 = 86;
    #[cfg(unix)]
    const REAL_SIDECAR_TEST: &str = "submit_idempotency_store::tests::real_sqlite_sidecars_are_owner_only_from_creation_under_a_permissive_umask";

    /// ft-7h5da.3.5.4: the WAL and SHM files real SQLite creates for the store
    /// are owner-only from creation, even under a fully permissive umask. No
    /// hardening helper runs between SQLite creating them and the check. A new
    /// journal file gets the database file's mode (os_unix.c
    /// findCreateFileMode), and robust_open fchmods it past the umask, so the
    /// store's 0600 database leaf is what keeps them private. The probe runs in
    /// a child process because the umask is process-wide.
    #[cfg(unix)]
    #[test]
    fn real_sqlite_sidecars_are_owner_only_from_creation_under_a_permissive_umask() {
        // Checked first: the crashing writer inherits the probe's environment.
        if let Some(database) = std::env::var_os(CRASH_WRITER_ENV) {
            crash_writer(Path::new(&database));
        }
        if std::env::var_os(REAL_SIDECAR_PROBE_ENV).is_some() {
            real_sidecar_probe();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                REAL_SIDECAR_TEST,
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(REAL_SIDECAR_PROBE_ENV, "1")
            .output()
            .expect("run the sidecar probe");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "probe failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("1 passed"),
            "the probe must actually run: {stdout}"
        );
    }

    #[cfg(unix)]
    fn real_sidecar_probe() {
        use std::os::unix::fs::PermissionsExt;

        rustix::process::umask(rustix::fs::Mode::empty());
        let mode_of = |path: &Path| {
            std::fs::metadata(path)
                .unwrap_or_else(|error| panic!("{} must exist: {error}", path.display()))
                .permissions()
                .mode()
                & 0o777
        };

        // Creation and recreation: the store's own private leaf, then plain
        // SQLite, which creates both sidecars on the first write and again
        // after a close deleted them.
        let dir = tempfile::tempdir().expect("tempdir");
        let pinned = CapDir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
            .expect("pin the store directory");
        ensure_private_database_leaf(&pinned, StoreOpenMode::Create).expect("private leaf");
        let database = database_path(dir.path());
        let wal = dir.path().join(STORE_WAL_FILENAME);
        let shm = dir.path().join(STORE_SHM_FILENAME);
        for round in ["first creation", "recreation after close"] {
            let conn = Connection::open(&database).expect("open the store database");
            conn.pragma_update(None, "journal_mode", "WAL")
                .expect("enable WAL");
            conn.execute_batch(
                "BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS probe(x); \
                 INSERT INTO probe VALUES (1); COMMIT;",
            )
            .expect("first authority-bearing write");
            for path in [&database, &wal, &shm] {
                assert_eq!(mode_of(path), 0o600, "{round}: {}", path.display());
            }
            drop(conn);
            assert!(!wal.exists(), "closing the last connection removes the WAL");
        }

        // Journal-mode transition: the rollback journal is owner-only while a
        // write holds it, and the WAL is again after switching back.
        let journal = dir.path().join(STORE_ROLLBACK_JOURNAL_FILENAME);
        let conn = Connection::open(&database).expect("reopen the store database");
        conn.pragma_update(None, "journal_mode", "DELETE")
            .expect("leave WAL");
        conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO probe VALUES (2);")
            .expect("write under a rollback journal");
        assert_eq!(mode_of(&journal), 0o600, "rollback journal during a write");
        conn.execute_batch("COMMIT;").expect("commit");
        conn.pragma_update(None, "journal_mode", "WAL")
            .expect("return to WAL");
        conn.execute_batch("INSERT INTO probe VALUES (3);")
            .expect("write in WAL again");
        for path in [&wal, &shm] {
            assert_eq!(
                mode_of(path),
                0o600,
                "after returning to WAL: {}",
                path.display()
            );
        }
        drop(conn);

        // The production claim path under the same umask.
        let store = tempfile::tempdir().expect("tempdir");
        let _token = claim_token(store.path(), &binding(16, "permissive-umask"));
        assert_eq!(mode_of(&database_path(store.path())), 0o600);

        // Crash recovery: a writer that dies with committed, uncheckpointed
        // WAL frames leaves both sidecars behind. They are owner-only, and the
        // production path then recovers the store.
        let crashed = tempfile::tempdir().expect("tempdir");
        let _token = claim_token(crashed.path(), &binding(16, "before-crash"));
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                REAL_SIDECAR_TEST,
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CRASH_WRITER_ENV, database_path(crashed.path()))
            .status()
            .expect("run the crashing writer");
        assert_eq!(
            status.code(),
            Some(CRASH_WRITER_EXIT_CODE),
            "the writer must commit and then die without closing"
        );
        for path in [
            crashed.path().join(STORE_WAL_FILENAME),
            crashed.path().join(STORE_SHM_FILENAME),
        ] {
            assert_eq!(
                mode_of(&path),
                0o600,
                "left by the crash: {}",
                path.display()
            );
        }
        let _token = claim_token(crashed.path(), &binding(16, "after-crash"));
        assert_eq!(mode_of(&database_path(crashed.path())), 0o600);
    }

    /// Commits a write that stays in the WAL, then exits without closing the
    /// connection, as a crashed process would: `process::exit` runs no
    /// destructors, so SQLite never checkpoints or removes its sidecars. Unlike
    /// `abort`, it leaves no core dump or crash report, and its distinct exit
    /// code proves the write committed before the process died.
    #[cfg(unix)]
    fn crash_writer(database: &Path) -> ! {
        let conn = Connection::open(database).expect("open the store database");
        conn.pragma_update(None, "wal_autocheckpoint", 0)
            .expect("keep frames in the WAL");
        conn.execute_batch(
            "BEGIN IMMEDIATE; \
             UPDATE verified_submit_idempotency SET updated_unix_ms = updated_unix_ms; \
             COMMIT;",
        )
        .expect("committed write left in the WAL");
        std::process::exit(CRASH_WRITER_EXIT_CODE);
    }
}
