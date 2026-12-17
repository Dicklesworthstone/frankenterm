//! Pure-Rust FrankenSQLite recorder store, FTS5 search index, idempotent batch
//! ingestion, redaction enforcement, and resumable consumer cursors.

use crate::engine::{BACKEND_NAME, FrankenSqliteEngine};
use crate::types::{FsqlCell, FsqlError, FsqlOpenConfig, FsqlRecoveryState, sha256_hex};
use frankenterm_redactor::Redactor;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Durable schema initialized on every live FrankenSQLite recorder store.
pub const RECORDER_FSQL_SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS recorder_events (
    ordinal INTEGER PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE,
    pane_id INTEGER NOT NULL,
    session_id TEXT,
    sequence INTEGER NOT NULL,
    segment_id INTEGER NOT NULL DEFAULT 0,
    byte_offset INTEGER NOT NULL DEFAULT 0,
    occurred_at_ms INTEGER NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    payload_bytes INTEGER NOT NULL,
    redacted_text TEXT NOT NULL,
    batch_id TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_recorder_events_batch_ordinal
    ON recorder_events (batch_id, ordinal);

CREATE INDEX IF NOT EXISTS idx_recorder_events_pane_seq
    ON recorder_events (pane_id, sequence);

CREATE VIRTUAL TABLE IF NOT EXISTS recorder_events_fts
    USING fts5(event_id UNINDEXED, redacted_text);

CREATE TABLE IF NOT EXISTS recorder_batches (
    batch_id TEXT PRIMARY KEY,
    request_digest_sha256 TEXT NOT NULL,
    response_json TEXT NOT NULL,
    committed_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recorder_checkpoints (
    consumer_id TEXT PRIMARY KEY,
    segment_id INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL,
    ordinal INTEGER NOT NULL,
    schema_version TEXT NOT NULL DEFAULT 'ft.recorder.event.v1',
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recorder_migration_journal (
    migration_id TEXT PRIMARY KEY,
    stage TEXT NOT NULL,
    source_path TEXT NOT NULL,
    source_digest_sha256 TEXT NOT NULL,
    migrated_count INTEGER NOT NULL,
    last_ordinal INTEGER,
    reconciled INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);
";

/// Canonical persisted recorder event stored in `recorder_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedEventRecord {
    pub ordinal: u64,
    pub event_id: String,
    pub pane_id: u64,
    pub session_id: Option<String>,
    pub sequence: u64,
    pub segment_id: u64,
    pub byte_offset: u64,
    pub occurred_at_ms: u64,
    pub recorded_at_ms: u64,
    pub payload_json: String,
    pub payload_bytes: u64,
    pub redacted_text: String,
    pub batch_id: String,
}

/// Event input submitted for durable persistence (redacted before write & FTS index).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderEventInput {
    pub event_id: String,
    pub pane_id: u64,
    pub session_id: Option<String>,
    pub sequence: u64,
    pub occurred_at_ms: u64,
    pub recorded_at_ms: u64,
    pub raw_text: String,
    pub payload_json: String,
}

/// Monotonic logical offset returned on batch commit and persisted in checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderCursorOffset {
    pub segment_id: u64,
    pub byte_offset: u64,
    pub ordinal: u64,
}

/// Receipt persisted atomically in `recorder_batches` for idempotent batch replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderBatchReceipt {
    pub backend: String,
    pub batch_id: String,
    pub accepted_count: usize,
    pub first_offset: RecorderCursorOffset,
    pub last_offset: RecorderCursorOffset,
    pub was_idempotent_replay: bool,
}

/// Default recorder event schema version persisted alongside consumer cursors.
pub const DEFAULT_CHECKPOINT_SCHEMA_VERSION: &str = "ft.recorder.event.v1";

fn default_checkpoint_schema_version() -> String {
    DEFAULT_CHECKPOINT_SCHEMA_VERSION.to_owned()
}

/// Outcome returned when committing a monotonic consumer checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointCommitStatus {
    Advanced,
    NoopAlreadyAdvanced,
}

/// Persisted consumer resume cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerCursorRecord {
    pub consumer_id: String,
    pub offset: RecorderCursorOffset,
    #[serde(default = "default_checkpoint_schema_version")]
    pub schema_version: String,
    pub updated_at_ms: u64,
}

/// FTS5 search hit from `recorder_events_fts` joined with `recorder_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecorderSearchHit {
    pub ordinal: u64,
    pub event_id: String,
    pub pane_id: u64,
    pub redacted_text: String,
}

/// Live FrankenSQLite recorder store (zero bundled C SQLite, zero in-memory fallback).
#[derive(Debug, Clone)]
pub struct FrankenSqliteRecorderStore {
    engine: FrankenSqliteEngine,
}

impl FrankenSqliteRecorderStore {
    /// Open or create a live on-disk FrankenSQLite recorder database.
    pub fn open(path: &Path, config: &FsqlOpenConfig) -> Result<Self, FsqlError> {
        let path_str = path.to_string_lossy();
        let engine = FrankenSqliteEngine::open(path_str.as_ref(), config)?;
        if !config.read_only {
            engine.execute_batch(RECORDER_FSQL_SCHEMA_SQL)?;
        }
        Ok(Self { engine })
    }

    #[must_use]
    pub const fn engine(&self) -> &FrankenSqliteEngine {
        &self.engine
    }

    #[must_use]
    pub const fn backend_name(&self) -> &'static str {
        BACKEND_NAME
    }

    /// Append an ordered batch atomically with `batch_id` idempotency and
    /// mandatory `frankenterm-redactor` secret redaction before persistence
    /// and FTS5 indexing.
    pub fn append_batch(
        &self,
        batch_id: &str,
        events: &[RecorderEventInput],
        committed_at_ms: u64,
    ) -> Result<RecorderBatchReceipt, FsqlError> {
        if batch_id.trim().is_empty() {
            return Err(FsqlError::Query("batch_id must not be empty".to_owned()));
        }
        if events.is_empty() {
            return Err(FsqlError::Query(
                "append_batch requires at least one event".to_owned(),
            ));
        }

        let redactor = Redactor::new();
        let redacted_events: Vec<RecorderEventInput> = events
            .iter()
            .map(|ev| {
                let redacted_text = redactor.redact(&ev.raw_text);
                let redacted_payload = redactor.redact(&ev.payload_json);
                RecorderEventInput {
                    event_id: ev.event_id.clone(),
                    pane_id: ev.pane_id,
                    session_id: ev.session_id.clone(),
                    sequence: ev.sequence,
                    occurred_at_ms: ev.occurred_at_ms,
                    recorded_at_ms: ev.recorded_at_ms,
                    raw_text: redacted_text,
                    payload_json: redacted_payload,
                }
            })
            .collect();

        let digest_bytes = serde_json::to_vec(&redacted_events)
            .map_err(|err| FsqlError::Other(format!("serialize batch digest: {err}")))?;
        let request_digest = sha256_hex(&digest_bytes);

        self.engine.with_transaction(|tx| {
            // Check idempotent replay first.
            if let Some(existing) = tx.query_row_cells(
                "SELECT request_digest_sha256, response_json
                 FROM recorder_batches
                 WHERE batch_id = ?1",
                &[FsqlCell::Text(batch_id.to_owned())],
            )? {
                let stored_digest = existing.first().and_then(FsqlCell::as_str).unwrap_or("");
                let stored_json = existing.get(1).and_then(FsqlCell::as_str).unwrap_or("");
                if stored_digest != request_digest {
                    return Err(FsqlError::IdempotencyConflict {
                        batch_id: batch_id.to_owned(),
                    });
                }
                let mut receipt: RecorderBatchReceipt =
                    serde_json::from_str(stored_json).map_err(|err| FsqlError::MalformedData {
                        ordinal: None,
                        detail: format!("corrupt cached receipt for batch '{batch_id}': {err}"),
                    })?;
                receipt.was_idempotent_replay = true;
                return Ok(receipt);
            }

            let (mut next_ordinal, mut next_byte_offset) = match tx.query_row_cells(
                "SELECT ordinal, byte_offset, payload_bytes
                 FROM recorder_events
                 ORDER BY ordinal DESC LIMIT 1",
                &[],
            )? {
                Some(row) => {
                    let last_ord = row
                        .first()
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0);
                    let last_off = row
                        .get(1)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0);
                    let last_bytes = row
                        .get(2)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0);
                    (
                        last_ord.saturating_add(1),
                        last_off.saturating_add(last_bytes),
                    )
                }
                None => (0_u64, 0_u64),
            };

            let mut first_offset: Option<RecorderCursorOffset> = None;
            let mut last_offset: Option<RecorderCursorOffset> = None;

            for ev in &redacted_events {
                // Skip duplicate event_id if already committed from a prior
                // partial/repeated batch while preserving strict monotonicity.
                if let Some(existing_ev) = tx.query_row_cells(
                    "SELECT ordinal, segment_id, byte_offset
                     FROM recorder_events
                     WHERE event_id = ?1",
                    &[FsqlCell::Text(ev.event_id.clone())],
                )? {
                    let ord = existing_ev
                        .first()
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0);
                    let seg = existing_ev
                        .get(1)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0);
                    let off = existing_ev
                        .get(2)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0);
                    let cur = RecorderCursorOffset {
                        segment_id: seg,
                        byte_offset: off,
                        ordinal: ord,
                    };
                    if first_offset.is_none() {
                        first_offset = Some(cur.clone());
                    }
                    last_offset = Some(cur);
                    continue;
                }

                let payload_bytes = ev.payload_json.len() as u64;
                let ord_i64 = i64::try_from(next_ordinal)
                    .map_err(|_| FsqlError::Other("ordinal overflow".to_owned()))?;
                let off_i64 = i64::try_from(next_byte_offset)
                    .map_err(|_| FsqlError::Other("byte_offset overflow".to_owned()))?;
                let len_i64 = i64::try_from(payload_bytes)
                    .map_err(|_| FsqlError::Other("payload_bytes overflow".to_owned()))?;

                tx.execute_params(
                    "INSERT INTO recorder_events (
                        ordinal, event_id, pane_id, session_id, sequence,
                        segment_id, byte_offset, occurred_at_ms, recorded_at_ms,
                        payload_json, payload_bytes, redacted_text, batch_id
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    &[
                        FsqlCell::Integer(ord_i64),
                        FsqlCell::Text(ev.event_id.clone()),
                        FsqlCell::Integer(i64::try_from(ev.pane_id).unwrap_or(i64::MAX)),
                        ev.session_id
                            .as_ref()
                            .map_or(FsqlCell::Null, |s| FsqlCell::Text(s.clone())),
                        FsqlCell::Integer(i64::try_from(ev.sequence).unwrap_or(i64::MAX)),
                        FsqlCell::Integer(off_i64),
                        FsqlCell::Integer(i64::try_from(ev.occurred_at_ms).unwrap_or(i64::MAX)),
                        FsqlCell::Integer(i64::try_from(ev.recorded_at_ms).unwrap_or(i64::MAX)),
                        FsqlCell::Text(ev.payload_json.clone()),
                        FsqlCell::Integer(len_i64),
                        FsqlCell::Text(ev.raw_text.clone()),
                        FsqlCell::Text(batch_id.to_owned()),
                    ],
                )?;

                tx.execute_params(
                    "INSERT INTO recorder_events_fts (rowid, event_id, redacted_text)
                     VALUES (?1, ?2, ?3)",
                    &[
                        FsqlCell::Integer(ord_i64),
                        FsqlCell::Text(ev.event_id.clone()),
                        FsqlCell::Text(ev.raw_text.clone()),
                    ],
                )?;

                let cur = RecorderCursorOffset {
                    segment_id: 0,
                    byte_offset: next_byte_offset,
                    ordinal: next_ordinal,
                };
                if first_offset.is_none() {
                    first_offset = Some(cur.clone());
                }
                last_offset = Some(cur);
                next_ordinal = next_ordinal.saturating_add(1);
                next_byte_offset = next_byte_offset.saturating_add(payload_bytes);
            }

            let first = first_offset
                .ok_or_else(|| FsqlError::Other("empty batch produced no offset".to_owned()))?;
            let last = last_offset
                .ok_or_else(|| FsqlError::Other("empty batch produced no offset".to_owned()))?;
            let receipt = RecorderBatchReceipt {
                backend: BACKEND_NAME.to_owned(),
                batch_id: batch_id.to_owned(),
                accepted_count: redacted_events.len(),
                first_offset: first,
                last_offset: last,
                was_idempotent_replay: false,
            };
            let receipt_json = serde_json::to_string(&receipt)
                .map_err(|err| FsqlError::Other(format!("serialize receipt: {err}")))?;

            tx.execute_params(
                "INSERT INTO recorder_batches (
                    batch_id, request_digest_sha256, response_json, committed_at_ms
                 ) VALUES (?1, ?2, ?3, ?4)",
                &[
                    FsqlCell::Text(batch_id.to_owned()),
                    FsqlCell::Text(request_digest),
                    FsqlCell::Text(receipt_json),
                    FsqlCell::Integer(i64::try_from(committed_at_ms).unwrap_or(i64::MAX)),
                ],
            )?;

            Ok(receipt)
        })
    }

    /// Persist or advance a consumer's monotonic checkpoint cursor.
    /// Rejects regressions (`new_ordinal < existing_ordinal`).
    pub fn commit_checkpoint(
        &self,
        consumer_id: &str,
        offset: &RecorderCursorOffset,
        updated_at_ms: u64,
    ) -> Result<(), FsqlError> {
        let _ = self.commit_checkpoint_with_schema(
            consumer_id,
            offset,
            DEFAULT_CHECKPOINT_SCHEMA_VERSION,
            updated_at_ms,
        )?;
        Ok(())
    }

    /// Persist or advance a consumer's monotonic checkpoint cursor along with
    /// its schema version, distinguishing `Advanced` vs `NoopAlreadyAdvanced`
    /// and rejecting regressions with [`FsqlError::CheckpointRegression`].
    pub fn commit_checkpoint_with_schema(
        &self,
        consumer_id: &str,
        offset: &RecorderCursorOffset,
        schema_version: &str,
        updated_at_ms: u64,
    ) -> Result<CheckpointCommitStatus, FsqlError> {
        self.engine.with_transaction(|tx| {
            if let Some(existing) = tx.query_row_cells(
                "SELECT ordinal FROM recorder_checkpoints WHERE consumer_id = ?1",
                &[FsqlCell::Text(consumer_id.to_owned())],
            )? {
                let prev = existing
                    .first()
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                if offset.ordinal < prev {
                    return Err(FsqlError::CheckpointRegression {
                        consumer_id: consumer_id.to_owned(),
                        current_ordinal: prev,
                        attempted_ordinal: offset.ordinal,
                    });
                }
                if offset.ordinal == prev {
                    return Ok(CheckpointCommitStatus::NoopAlreadyAdvanced);
                }
            }
            tx.execute_params(
                "INSERT INTO recorder_checkpoints (
                    consumer_id, segment_id, byte_offset, ordinal, schema_version, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(consumer_id) DO UPDATE SET
                    segment_id = excluded.segment_id,
                    byte_offset = excluded.byte_offset,
                    ordinal = excluded.ordinal,
                    schema_version = excluded.schema_version,
                    updated_at_ms = excluded.updated_at_ms",
                &[
                    FsqlCell::Text(consumer_id.to_owned()),
                    FsqlCell::Integer(i64::try_from(offset.segment_id).unwrap_or(i64::MAX)),
                    FsqlCell::Integer(i64::try_from(offset.byte_offset).unwrap_or(i64::MAX)),
                    FsqlCell::Integer(i64::try_from(offset.ordinal).unwrap_or(i64::MAX)),
                    FsqlCell::Text(schema_version.to_owned()),
                    FsqlCell::Integer(i64::try_from(updated_at_ms).unwrap_or(i64::MAX)),
                ],
            )?;
            Ok(CheckpointCommitStatus::Advanced)
        })
    }

    /// Return the last committed event's offset, or `None` when empty.
    pub fn latest_offset(&self) -> Result<Option<RecorderCursorOffset>, FsqlError> {
        let row = self.engine.query_row_cells(
            "SELECT segment_id, byte_offset, ordinal
             FROM recorder_events
             ORDER BY ordinal DESC LIMIT 1",
            &[],
        )?;
        Ok(row.map(|r| RecorderCursorOffset {
            segment_id: r
                .first()
                .and_then(FsqlCell::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
            byte_offset: r
                .get(1)
                .and_then(FsqlCell::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
            ordinal: r
                .get(2)
                .and_then(FsqlCell::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
        }))
    }

    /// Return the next logical offset that would be written (`last.ordinal + 1`).
    pub fn head_offset(&self) -> Result<RecorderCursorOffset, FsqlError> {
        let row = self.engine.query_row_cells(
            "SELECT segment_id, byte_offset, ordinal, payload_bytes
             FROM recorder_events
             ORDER BY ordinal DESC LIMIT 1",
            &[],
        )?;
        Ok(match row {
            Some(r) => {
                let seg = r
                    .first()
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                let byte_off = r
                    .get(1)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                let ord = r
                    .get(2)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                let bytes = r
                    .get(3)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0);
                RecorderCursorOffset {
                    segment_id: seg,
                    byte_offset: byte_off.saturating_add(bytes),
                    ordinal: ord.saturating_add(1),
                }
            }
            None => RecorderCursorOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 0,
            },
        })
    }

    /// Checkpoint WAL pages to the main database file and return the latest offset.
    pub fn flush_wal(&self, durable: bool) -> Result<Option<RecorderCursorOffset>, FsqlError> {
        let pragma = if durable {
            "PRAGMA wal_checkpoint(TRUNCATE);"
        } else {
            "PRAGMA wal_checkpoint(PASSIVE);"
        };
        let _ = self.engine.execute_batch(pragma);
        self.latest_offset()
    }

    /// Read a persisted consumer checkpoint cursor.
    pub fn read_checkpoint(
        &self,
        consumer_id: &str,
    ) -> Result<Option<ConsumerCursorRecord>, FsqlError> {
        let row = self.engine.query_row_cells(
            "SELECT consumer_id, segment_id, byte_offset, ordinal, schema_version, updated_at_ms
             FROM recorder_checkpoints
             WHERE consumer_id = ?1",
            &[FsqlCell::Text(consumer_id.to_owned())],
        )?;
        Ok(row.map(|r| ConsumerCursorRecord {
            consumer_id: r
                .first()
                .and_then(FsqlCell::as_str)
                .unwrap_or_default()
                .to_owned(),
            offset: RecorderCursorOffset {
                segment_id: r
                    .get(1)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                byte_offset: r
                    .get(2)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                ordinal: r
                    .get(3)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
            },
            schema_version: r
                .get(4)
                .and_then(FsqlCell::as_str)
                .unwrap_or(DEFAULT_CHECKPOINT_SCHEMA_VERSION)
                .to_owned(),
            updated_at_ms: r
                .get(5)
                .and_then(FsqlCell::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0),
        }))
    }

    /// List all persisted consumer checkpoints ordered by `consumer_id`.
    pub fn list_checkpoints(&self) -> Result<Vec<ConsumerCursorRecord>, FsqlError> {
        let rows = self.engine.query_map_cells(
            "SELECT consumer_id, segment_id, byte_offset, ordinal, schema_version, updated_at_ms
             FROM recorder_checkpoints
             ORDER BY consumer_id ASC",
            &[],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| ConsumerCursorRecord {
                consumer_id: r
                    .first()
                    .and_then(FsqlCell::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                offset: RecorderCursorOffset {
                    segment_id: r
                        .get(1)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0),
                    byte_offset: r
                        .get(2)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0),
                    ordinal: r
                        .get(3)
                        .and_then(FsqlCell::as_i64)
                        .and_then(|v| u64::try_from(v).ok())
                        .unwrap_or(0),
                },
                schema_version: r
                    .get(4)
                    .and_then(FsqlCell::as_str)
                    .unwrap_or(DEFAULT_CHECKPOINT_SCHEMA_VERSION)
                    .to_owned(),
                updated_at_ms: r
                    .get(5)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
            })
            .collect())
    }

    /// Read ordered events starting at `from_ordinal` (inclusive), validating
    /// payload JSON integrity on every row so malformed historical rows surface
    /// as [`FsqlError::MalformedData`] with the exact offending ordinal.
    pub fn read_events_from(
        &self,
        from_ordinal: u64,
        limit: usize,
    ) -> Result<Vec<RecordedEventRecord>, FsqlError> {
        let rows = self.engine.query_map_cells(
            "SELECT ordinal, event_id, pane_id, session_id, sequence,
                    segment_id, byte_offset, occurred_at_ms, recorded_at_ms,
                    payload_json, payload_bytes, redacted_text, batch_id
             FROM recorder_events
             WHERE ordinal >= ?1
             ORDER BY ordinal ASC
             LIMIT ?2",
            &[
                FsqlCell::Integer(i64::try_from(from_ordinal).unwrap_or(i64::MAX)),
                FsqlCell::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
            ],
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let ordinal = row
                .first()
                .and_then(FsqlCell::as_i64)
                .and_then(|v| u64::try_from(v).ok())
                .ok_or_else(|| FsqlError::MalformedData {
                    ordinal: None,
                    detail: "missing or negative ordinal in recorder_events".to_owned(),
                })?;
            let payload_json = row
                .get(9)
                .and_then(FsqlCell::as_str)
                .ok_or_else(|| FsqlError::MalformedData {
                    ordinal: Some(ordinal),
                    detail: "non-text payload_json in recorder_events".to_owned(),
                })?
                .to_owned();
            // Validate historical JSON payload integrity on read.
            serde_json::from_str::<serde_json::Value>(&payload_json).map_err(|err| {
                FsqlError::MalformedData {
                    ordinal: Some(ordinal),
                    detail: format!(
                        "malformed historical payload_json at ordinal {ordinal}: {err}"
                    ),
                }
            })?;
            out.push(RecordedEventRecord {
                ordinal,
                event_id: row
                    .get(1)
                    .and_then(FsqlCell::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                pane_id: row
                    .get(2)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                session_id: row.get(3).and_then(FsqlCell::as_str).map(ToOwned::to_owned),
                sequence: row
                    .get(4)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                segment_id: row
                    .get(5)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                byte_offset: row
                    .get(6)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                occurred_at_ms: row
                    .get(7)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                recorded_at_ms: row
                    .get(8)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                payload_json,
                payload_bytes: row
                    .get(10)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                redacted_text: row
                    .get(11)
                    .and_then(FsqlCell::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                batch_id: row
                    .get(12)
                    .and_then(FsqlCell::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
        Ok(out)
    }

    /// Full-text search over redacted event text using FrankenSQLite's native FTS5 index.
    pub fn search_fts(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RecorderSearchHit>, FsqlError> {
        let rows = self.engine.query_map_cells(
            "SELECT e.ordinal, e.event_id, e.pane_id, e.redacted_text
             FROM recorder_events_fts f
             JOIN recorder_events e ON e.ordinal = f.rowid
             WHERE recorder_events_fts MATCH ?1
             ORDER BY e.ordinal ASC
             LIMIT ?2",
            &[
                FsqlCell::Text(query.to_owned()),
                FsqlCell::Integer(i64::try_from(limit).unwrap_or(i64::MAX)),
            ],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| RecorderSearchHit {
                ordinal: r
                    .first()
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                event_id: r
                    .get(1)
                    .and_then(FsqlCell::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                pane_id: r
                    .get(2)
                    .and_then(FsqlCell::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0),
                redacted_text: r
                    .get(3)
                    .and_then(FsqlCell::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect())
    }

    /// Audit all historical rows in this recorder store and report exact
    /// [`FsqlRecoveryState`].
    #[must_use]
    pub fn audit_recovery_state(&self) -> FsqlRecoveryState {
        let path = Path::new(self.engine.path());
        let base = FrankenSqliteEngine::inspect_path_recovery_state(path, self.engine.config());
        if !matches!(base, FsqlRecoveryState::Clean { .. }) {
            return base;
        }
        if let Err(FsqlError::MalformedData { ordinal, detail }) =
            self.read_events_from(0, usize::MAX)
        {
            return FsqlRecoveryState::MalformedHistoricalRow {
                db_path: self.engine.path().to_owned(),
                ordinal,
                detail,
            };
        }
        base
    }
}
