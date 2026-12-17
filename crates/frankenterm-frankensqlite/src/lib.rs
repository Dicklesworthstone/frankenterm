//! Pure-Rust FrankenSQLite storage, recorder, and crash-safe migration engine
//! for FrankenTerm (`Dicklesworthstone/frankenterm#164`).
//!
//! # Embedded Graph Guarantee
//!
//! This crate enforces `#![forbid(unsafe_code)]`, runs on `fsqlite = "=0.5.1"`
//! aligned with the workspace's single `asupersync = "=0.6.2"` runtime, and
//! pulls **zero** bundled C SQLite (`rusqlite` / `libsqlite3-sys`) dependencies.

#![forbid(unsafe_code)]

pub mod engine;
pub mod migrator;
pub mod recorder;
pub mod types;

pub use engine::{
    BACKEND_NAME, FrankenSqliteEngine, FrankenSqliteTx, db_family_disk_bytes,
    validate_sqlite_file_header,
};
pub use migrator::{
    AppendLogMigrationRecord, AppendLogMigrationReport, ControlPlaneMigrationReport,
    CrashSafeMigrator, MigrationFaultConfig,
};
pub use recorder::{
    CheckpointCommitStatus, ConsumerCursorRecord, DEFAULT_CHECKPOINT_SCHEMA_VERSION,
    FrankenSqliteRecorderStore, RECORDER_FSQL_SCHEMA_SQL, RecordedEventRecord,
    RecorderBatchReceipt, RecorderCursorOffset, RecorderEventInput, RecorderSearchHit,
};
pub use types::{
    FsqlCell, FsqlError, FsqlOpenConfig, FsqlRecoveryState, FsqlTransactionState,
    SQLITE_USER_VERSION_MAX, SQLITE3_HEADER_MAGIC, sha256_hex,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_persists_lossless_cells_transactions_and_refuses_corrupt_or_unavailable_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("control_plane.db");
        let cfg = FsqlOpenConfig::default();

        // 1. Create, write NULL + BLOB + TEXT + INTEGER + REAL inside a transaction, restart, verify.
        {
            let engine = FrankenSqliteEngine::open(&db_path.to_string_lossy(), &cfg).expect("open");
            assert_eq!(engine.backend_name(), "frankensqlite");
            engine
                .execute_batch(
                    "CREATE TABLE kv (
                        k TEXT PRIMARY KEY,
                        v_int INTEGER,
                        v_real REAL,
                        v_text TEXT,
                        v_blob BLOB
                    );",
                )
                .expect("create table");
            engine.set_user_version(42).expect("set user_version");
            assert_eq!(engine.user_version().expect("user_version"), 42);

            engine
                .with_transaction(|tx| {
                    tx.execute_params(
                        "INSERT INTO kv VALUES (?1, ?2, ?3, ?4, ?5)",
                        &[
                            FsqlCell::Text("alpha".to_owned()),
                            FsqlCell::Integer(7),
                            FsqlCell::Real(2.5),
                            FsqlCell::Null,
                            FsqlCell::Blob(vec![0, 1, 2, 255]),
                        ],
                    )?;
                    // Also verify DML through `query_row_cells` (used by `StorageBackend::execute_typed`).
                    let dml_row = tx.query_row_cells(
                        "UPDATE kv SET v_int = ?1 WHERE k = ?2",
                        &[FsqlCell::Integer(7), FsqlCell::Text("alpha".to_owned())],
                    )?;
                    assert!(dml_row.is_none());
                    Ok(())
                })
                .expect("commit tx");

            // Rolled-back transaction must leave zero persisted changes.
            let rb: Result<(), FsqlError> = engine.with_transaction(|tx| {
                tx.execute_params(
                    "INSERT INTO kv VALUES (?1, ?2, ?3, ?4, ?5)",
                    &[
                        FsqlCell::Text("rolled_back".to_owned()),
                        FsqlCell::Integer(99),
                        FsqlCell::Null,
                        FsqlCell::Text("nope".to_owned()),
                        FsqlCell::Null,
                    ],
                )?;
                Err(FsqlError::Other("intentional abort".to_owned()))
            });
            assert!(rb.is_err());
            assert_eq!(
                engine.transaction_state().expect("tx state"),
                FsqlTransactionState::Autocommit
            );
        }

        // Reopen fresh from disk — prove genuine persistence, zero in-memory fallback.
        {
            let reopened =
                FrankenSqliteEngine::open(&db_path.to_string_lossy(), &cfg).expect("reopen");
            assert_eq!(reopened.user_version().expect("reopened version"), 42);
            let rows = reopened
                .query_map_cells(
                    "SELECT k, v_int, v_real, v_text, v_blob FROM kv ORDER BY k",
                    &[],
                )
                .expect("query kv");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0][0], FsqlCell::Text("alpha".to_owned()));
            assert_eq!(rows[0][1], FsqlCell::Integer(7));
            assert_eq!(rows[0][2], FsqlCell::Real(2.5));
            assert_eq!(rows[0][3], FsqlCell::Null);
            assert_eq!(rows[0][4], FsqlCell::Blob(vec![0, 1, 2, 255]));
        }

        // Refuse unavailable missing parent directory and corrupt non-SQLite header.
        let missing = dir.path().join("no_such_dir/test.db");
        assert!(matches!(
            FrankenSqliteEngine::open(&missing.to_string_lossy(), &cfg),
            Err(FsqlError::Unavailable(_))
        ));

        let corrupt = dir.path().join("corrupt.db");
        std::fs::write(&corrupt, b"NOT_A_VALID_SQLITE_FILE_HEADER_DATA").expect("write corrupt");
        assert!(matches!(
            FrankenSqliteEngine::open(&corrupt.to_string_lossy(), &cfg),
            Err(FsqlError::MalformedData { .. })
        ));
        assert!(matches!(
            FrankenSqliteEngine::inspect_path_recovery_state(&corrupt, &cfg),
            FsqlRecoveryState::CorruptDatabaseHeader { .. }
        ));
    }

    #[test]
    fn interruptible_append_log_migration_preserves_source_redaction_order_fts_and_cursors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source_log = dir.path().join("legacy_append.jsonl");
        let target_db = dir.path().join("recorder_fsqlite.db");
        let secret = [
            "sk-",
            "ant-",
            "api03-",
            "abcdefghijklmnopqrstuvwxyz1234567890",
        ]
        .concat();

        let records = [
            AppendLogMigrationRecord {
                event_id: "evt-001".to_owned(),
                pane_id: 1,
                session_id: Some("sess-1".to_owned()),
                sequence: 1,
                occurred_at_ms: 1_000,
                recorded_at_ms: 1_001,
                text: format!("deploy token={secret} alpha_marker"),
                payload_json: serde_json::json!({"text": format!("token={secret}")}).to_string(),
            },
            AppendLogMigrationRecord {
                event_id: "evt-002".to_owned(),
                pane_id: 1,
                session_id: Some("sess-1".to_owned()),
                sequence: 2,
                occurred_at_ms: 2_000,
                recorded_at_ms: 2_001,
                text: "build succeeded beta_marker".to_owned(),
                payload_json: serde_json::json!({"text": "build succeeded beta_marker"})
                    .to_string(),
            },
            AppendLogMigrationRecord {
                event_id: "evt-003".to_owned(),
                pane_id: 2,
                session_id: Some("sess-1".to_owned()),
                sequence: 1,
                occurred_at_ms: 3_000,
                recorded_at_ms: 3_001,
                text: "tests passed gamma_marker".to_owned(),
                payload_json: serde_json::json!({"text": "tests passed gamma_marker"}).to_string(),
            },
        ];
        let jsonl = records
            .iter()
            .map(|r| serde_json::to_string(r).expect("ser"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&source_log, &jsonl).expect("write source log");

        let checkpoints = vec![ConsumerCursorRecord {
            consumer_id: "lexical_indexer".to_owned(),
            offset: RecorderCursorOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 2,
            },
            schema_version: DEFAULT_CHECKPOINT_SCHEMA_VERSION.to_owned(),
            updated_at_ms: 3_500,
        }];

        // Pass 1: Interrupt mid-migration after 1 event.
        {
            let store = FrankenSqliteRecorderStore::open(&target_db, &FsqlOpenConfig::default())
                .expect("open target");
            let err = CrashSafeMigrator::migrate_append_log_file(
                "mig-164",
                &source_log,
                &checkpoints,
                &store,
                1,
                4_000,
                &MigrationFaultConfig {
                    interrupt_after_events: Some(1),
                    interrupt_after_tables: None,
                },
            )
            .expect_err("must interrupt after 1 event");
            assert!(matches!(
                err,
                FsqlError::MigrationInterrupted {
                    migrated_count: 1,
                    ..
                }
            ));
            assert!(matches!(
                store.audit_recovery_state(),
                FsqlRecoveryState::InterruptedMigration {
                    source_preserved: true,
                    migrated_count: 1,
                    ..
                }
            ));
        }

        // Pass 2: Restart from disk and resume to completion (replays chunk 0 idempotently!).
        let report = {
            let store = FrankenSqliteRecorderStore::open(&target_db, &FsqlOpenConfig::default())
                .expect("reopen target");
            CrashSafeMigrator::migrate_append_log_file(
                "mig-164",
                &source_log,
                &checkpoints,
                &store,
                1,
                5_000,
                &MigrationFaultConfig::default(),
            )
            .expect("resume migration")
        };
        assert!(report.reconciled);
        assert!(report.source_preserved);
        assert!(report.redaction_verified);
        assert!(report.search_verified);
        assert_eq!(report.total_target_events, 3);

        // Pass 3: Re-run again (repeated input) after restart — zero duplicate rows!
        {
            let store = FrankenSqliteRecorderStore::open(&target_db, &FsqlOpenConfig::default())
                .expect("reopen after completion");
            let repeat = CrashSafeMigrator::migrate_append_log_file(
                "mig-164",
                &source_log,
                &checkpoints,
                &store,
                1,
                6_000,
                &MigrationFaultConfig::default(),
            )
            .expect("idempotent repeat migration");
            assert_eq!(repeat.total_target_events, 3);
            assert!(matches!(
                store.audit_recovery_state(),
                FsqlRecoveryState::Clean {
                    event_count: 3,
                    checkpoint_count: 1,
                    ..
                }
            ));
            let events = store.read_events_from(0, 10).expect("read events");
            assert_eq!(events.len(), 3);
            assert!(!events[0].redacted_text.contains(&secret));
            assert!(!events[0].payload_json.contains(&secret));
            let hits = store.search_fts("beta_marker", 10).expect("fts search");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].event_id, "evt-002");
            // Secret must NOT be searchable in FTS5!
            let secret_hits = store
                .search_fts("abcdefghijklmnopqrstuvwxyz1234567890", 10)
                .expect("fts secret check");
            assert!(secret_hits.is_empty());
        }
    }

    #[test]
    fn full_storage_and_malformed_historical_row_report_precise_recovery_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("capped.db");
        let capped_cfg = FsqlOpenConfig {
            max_db_bytes: Some(128 * 1024),
            ..FsqlOpenConfig::default()
        };
        let store = FrankenSqliteRecorderStore::open(&db_path, &capped_cfg).expect("open");
        let oversized = "X".repeat(128 * 1024);
        let err = store
            .append_batch(
                "big-batch",
                &[RecorderEventInput {
                    event_id: "evt-big".to_owned(),
                    pane_id: 1,
                    session_id: None,
                    sequence: 1,
                    occurred_at_ms: 1,
                    recorded_at_ms: 1,
                    raw_text: oversized.clone(),
                    payload_json: serde_json::json!({"text": oversized}).to_string(),
                }],
                10,
            )
            .expect_err("oversized batch must hit StorageFull");
        assert!(matches!(err, FsqlError::StorageFull { .. }));

        // Also verify inspect_path_recovery_state reports StorageFull when cap < file size.
        let tighter_cfg = FsqlOpenConfig {
            max_db_bytes: Some(1024),
            ..FsqlOpenConfig::default()
        };
        assert!(matches!(
            FrankenSqliteEngine::inspect_path_recovery_state(&db_path, &tighter_cfg),
            FsqlRecoveryState::StorageFull { .. }
        ));

        // Corrupt a historical payload row in a separate store and confirm exact ordinal reporting.
        let malformed_db = dir.path().join("malformed.db");
        let store2 = FrankenSqliteRecorderStore::open(&malformed_db, &FsqlOpenConfig::default())
            .expect("open malformed db");
        store2
            .append_batch(
                "b1",
                &[RecorderEventInput {
                    event_id: "e1".to_owned(),
                    pane_id: 1,
                    session_id: None,
                    sequence: 1,
                    occurred_at_ms: 1,
                    recorded_at_ms: 1,
                    raw_text: "ok".to_owned(),
                    payload_json: "{\"ok\":true}".to_owned(),
                }],
                1,
            )
            .expect("insert valid row");
        store2
            .engine()
            .execute("UPDATE recorder_events SET payload_json = '{truncated' WHERE ordinal = 0")
            .expect("inject malformed historical row");
        assert!(matches!(
            store2.audit_recovery_state(),
            FsqlRecoveryState::MalformedHistoricalRow {
                ordinal: Some(0),
                ..
            }
        ));
    }
}
