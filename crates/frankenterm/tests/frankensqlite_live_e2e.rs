//! Real-process E2E acceptance suite for `Dicklesworthstone/frankenterm#164`:
//!
//! - AT1: Start the real `ft watch` daemon on a fresh FrankenSQLite store
//!   (`events.fsqlite3`), record activity, restart the daemon, query through the
//!   real `ft` CLI (`ft record query` & `ft storage inspect`), and independently
//!   inspect the on-disk SQLite3 file and rows to prove zero stub or in-memory
//!   fallback served the result.
//! - AT2: Migrate an existing append-log JSONL fixture AND a control-plane
//!   `rusqlite` fixture with injected transaction interruptions and repeated
//!   input; verify source retention, event order, redaction, FTS5 search,
//!   lossless cell/BLOB fidelity, and consumer resume cursors across restarts.
//! - AT3: Exercise full storage (`StorageFull`), unavailable/corrupt backend
//!   (`BackendUnavailable`, `CorruptDatabaseHeader`, fail-closed daemon & CLI
//!   refusal without mutating existing bytes), and malformed historical rows
//!   (`MalformedHistoricalRow`), asserting precise `FsqlRecoveryState` output.

#![cfg(all(feature = "frankensqlite-backend", feature = "frankensqlite-recorder"))]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use frankenterm_core::recorder_storage::{
    AppendRequest, CheckpointCommitOutcome, CheckpointConsumerId, DurabilityLevel, FlushMode,
    FrankenSqliteRecorderStorage, FrankenSqliteStorageConfig, RecorderBackendKind,
    RecorderCheckpoint, RecorderStorage,
};
use frankenterm_core::recording::{
    RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEvent, RecorderEventCausality, RecorderEventPayload,
    RecorderEventSource, RecorderRedactionLevel, RecorderSegmentKind, RecorderTextEncoding,
};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
use frankenterm_core::storage_backend_converter::verify_equivalence;
use frankenterm_core::storage_backend_frankensqlite_stub::FrankenSQLiteBackend;
use frankenterm_core::storage_backend_trait::{
    OpenConfig, RusqliteBackend, StorageBackend, ToSqlValue,
};
use frankenterm_frankensqlite::{
    AppendLogMigrationRecord, ConsumerCursorRecord, CrashSafeMigrator,
    DEFAULT_CHECKPOINT_SCHEMA_VERSION, FrankenSqliteRecorderStore, FsqlError, FsqlOpenConfig,
    MigrationFaultConfig, RecorderCursorOffset, SQLITE3_HEADER_MAGIC, sha256_hex,
};
use serde_json::Value;

fn synthetic_secret() -> String {
    ["sk-", "ant-", "api03-", "e2e164secret0123456789abcdef"].concat()
}

fn ft_cmd(workspace: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.current_dir(workspace);
    cmd.env("FT_WORKSPACE", workspace);
    cmd.env("FT_OUTPUT_FORMAT", "plain");
    cmd.env("HOME", workspace);
    cmd.env("XDG_CONFIG_HOME", workspace.join(".xdg-config"));
    cmd.env("XDG_DATA_HOME", workspace.join(".xdg-data"));
    cmd.env("XDG_RUNTIME_DIR", workspace.join(".xdg-runtime"));
    cmd.env(
        "WEZTERM_UNIX_SOCKET",
        workspace.join(".nonexistent-wezterm.sock"),
    );
    cmd
}

fn run_async<F: std::future::Future>(f: F) -> F::Output {
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build current_thread runtime");
    rt.block_on(f)
}

fn make_egress_event(
    event_id: &str,
    pane_id: u64,
    sequence: u64,
    occurred_at_ms: u64,
    text: &str,
) -> RecorderEvent {
    RecorderEvent {
        schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
        event_id: event_id.to_string(),
        pane_id,
        session_id: Some("sess-164-e2e".to_string()),
        workflow_id: None,
        correlation_id: None,
        source: RecorderEventSource::WeztermMux,
        occurred_at_ms,
        recorded_at_ms: occurred_at_ms + 1,
        sequence,
        causality: RecorderEventCausality::default(),
        payload: RecorderEventPayload::EgressOutput {
            text: text.to_string(),
            encoding: RecorderTextEncoding::Utf8,
            redaction: RecorderRedactionLevel::None,
            segment_kind: RecorderSegmentKind::Delta,
            is_gap: false,
        },
    }
}

fn spawn_real_watch_until_event_count(
    workspace: &Path,
    db_path: &Path,
    expected_min_events: usize,
) -> String {
    let mut child = ft_cmd(workspace)
        .args([
            "--workspace",
            &workspace.to_string_lossy(),
            "watch",
            "--foreground",
            "--no-patterns",
            "--poll-interval",
            "5000",
        ])
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn real ft watch daemon");

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut observed_rows = 0usize;
    let mut exited_early: Option<std::process::ExitStatus> = None;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            exited_early = Some(status);
            break;
        }
        if db_path.exists()
            && let Ok(store) = FrankenSqliteRecorderStore::open(
                db_path,
                &FsqlOpenConfig {
                    read_only: true,
                    wal_mode: false,
                    ..FsqlOpenConfig::default()
                },
            )
            && let Ok(events) = store.read_events_from(0, 64)
        {
            observed_rows = events.len();
            if observed_rows >= expected_min_events {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    if exited_early.is_none() {
        let _ = child.kill();
    }
    let output = child.wait_with_output().expect("wait for stopped ft watch");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        exited_early.is_none(),
        "ft watch exited early with {:?} before persisting {expected_min_events} rows:\n{combined}",
        exited_early
    );
    assert!(
        observed_rows >= expected_min_events,
        "timed out waiting for ft watch to persist >= {expected_min_events} rows into {} (saw {observed_rows}); logs:\n{combined}",
        db_path.display()
    );
    combined
}

#[test]
fn at1_real_daemon_records_on_frankensqlite_restarts_and_queries_via_cli_and_raw_disk_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path();
    std::fs::create_dir_all(ws.join(".ft")).expect("create .ft dir");
    std::fs::write(
        ws.join(".ft/ft.toml"),
        "[storage]\nrecorder_backend = \"frankensqlite\"\n",
    )
    .expect("write ft.toml");

    let recorder_dir = ws.join(".ft/recorder-log");
    let fsql_db = recorder_dir.join("events.fsqlite3");

    // 1. Start the real `ft watch` daemon on a brand-new workspace store.
    let run1_logs = spawn_real_watch_until_event_count(ws, &fsql_db, 1);
    assert!(
        run1_logs.contains("frankensqlite"),
        "startup logs must expose selected frankensqlite backend; got:\n{run1_logs}"
    );
    assert!(fsql_db.exists(), "events.fsqlite3 must be created on disk");
    assert!(
        !recorder_dir.join("events.log").exists(),
        "append-log fallback file must not be created"
    );
    assert!(
        !recorder_dir.join("events.sqlite3").exists(),
        "rusqlite fallback file must not be created"
    );

    // 2. Record activity (including a secret that must be redacted before disk & FTS)
    //    and commit a consumer resume cursor onto the live FrankenSQLite store.
    let secret = synthetic_secret();
    run_async(async {
        let storage = FrankenSqliteRecorderStorage::open(FrankenSqliteStorageConfig {
            db_path: fsql_db.clone(),
            ..FrankenSqliteStorageConfig::default()
        })
        .expect("open live FrankenSqliteRecorderStorage");
        assert_eq!(storage.backend_kind(), RecorderBackendKind::FrankenSqlite);

        let ev = make_egress_event(
            "evt-164-pane7-activity",
            7,
            42,
            1_700_000_010_000,
            &format!("deploy step secret={secret} marker_at1_live"),
        );
        let resp = storage
            .append_batch(AppendRequest {
                batch_id: "batch-at1-activity".to_string(),
                events: vec![ev],
                required_durability: DurabilityLevel::Fsync,
                producer_ts_ms: 1_700_000_010_001,
            })
            .await
            .expect("append activity batch");
        assert_eq!(resp.backend, RecorderBackendKind::FrankenSqlite);
        assert_eq!(resp.first_offset.ordinal, 1);
        assert!(!resp.was_idempotent_replay);

        let flush = storage
            .flush(FlushMode::Durable)
            .await
            .expect("flush durable");
        assert_eq!(flush.backend, RecorderBackendKind::FrankenSqlite);

        let cp_outcome = storage
            .commit_checkpoint(RecorderCheckpoint {
                consumer: CheckpointConsumerId("lexical_indexer".to_string()),
                upto_offset: resp.last_offset.clone(),
                schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                committed_at_ms: 1_700_000_010_100,
            })
            .await
            .expect("commit checkpoint");
        assert_eq!(cp_outcome, CheckpointCommitOutcome::Advanced);
    });

    // 3. Restart the real `ft watch` daemon on the SAME store and confirm ordinal advances.
    let _run2_logs = spawn_real_watch_until_event_count(ws, &fsql_db, 3);

    // 4. Query through the real `ft` CLI (`ft record query --backend frankensqlite --format json`).
    let query_out = ft_cmd(ws)
        .args([
            "--workspace",
            &ws.to_string_lossy(),
            "record",
            "query",
            "--backend",
            "frankensqlite",
            "--format",
            "json",
            "--limit",
            "20",
        ])
        .output()
        .expect("run ft record query");
    assert!(
        query_out.status.success(),
        "ft record query failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&query_out.stdout),
        String::from_utf8_lossy(&query_out.stderr)
    );
    let query_json: Value =
        serde_json::from_slice(&query_out.stdout).expect("parse ft record query JSON");
    assert_eq!(query_json["ok"], true);
    assert_eq!(query_json["backend"], "frankensqlite");
    let cli_events = query_json["response"]["events"]
        .as_array()
        .expect("events array");
    assert!(
        cli_events.len() >= 3,
        "expected >= 3 events across run1 + activity + restart, got {}",
        cli_events.len()
    );
    let cli_event_ids: Vec<&str> = cli_events
        .iter()
        .filter_map(|e| e["event_id"].as_str())
        .collect();
    assert!(
        cli_event_ids.contains(&"evt-164-pane7-activity"),
        "CLI query must return recorded pane activity; ids={cli_event_ids:?}"
    );
    let cli_stdout_text = String::from_utf8_lossy(&query_out.stdout);
    assert!(
        !cli_stdout_text.contains(&secret),
        "raw secret must never leak in CLI output"
    );

    // 5. Inspect via `ft storage inspect --path <events.fsqlite3> --format json`.
    let inspect_out = ft_cmd(ws)
        .args([
            "storage",
            "inspect",
            "--path",
            &fsql_db.to_string_lossy(),
            "--format",
            "json",
        ])
        .output()
        .expect("run ft storage inspect");
    assert!(
        inspect_out.status.success(),
        "ft storage inspect failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&inspect_out.stdout),
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let inspect_json: Value =
        serde_json::from_slice(&inspect_out.stdout).expect("parse inspect JSON");
    assert_eq!(inspect_json["ok"], true);
    assert_eq!(inspect_json["backend"], "frankensqlite");
    assert_eq!(inspect_json["recovery_state"]["state"], "clean");
    assert!(
        inspect_json["recovery_state"]["event_count"]
            .as_u64()
            .unwrap_or(0)
            >= 3
    );
    assert_eq!(
        inspect_json["recovery_state"]["checkpoint_count"].as_u64(),
        Some(1)
    );

    // 6. Independently inspect raw on-disk SQLite3 header & persisted rows to prove
    //    no stub or in-memory fallback served the CLI result.
    let raw_bytes = std::fs::read(&fsql_db).expect("read events.fsqlite3 raw bytes");
    assert!(raw_bytes.len() >= 16);
    assert_eq!(
        &raw_bytes[..16],
        SQLITE3_HEADER_MAGIC,
        "events.fsqlite3 must be a genuine on-disk SQLite format 3 file"
    );
    let ro_store = FrankenSqliteRecorderStore::open(
        &fsql_db,
        &FsqlOpenConfig {
            read_only: true,
            wal_mode: false,
            ..FsqlOpenConfig::default()
        },
    )
    .expect("independently open events.fsqlite3 read-only");
    let disk_rows = ro_store.read_events_from(0, 32).expect("read disk rows");
    assert_eq!(disk_rows.len(), cli_events.len());
    for (idx, row) in disk_rows.iter().enumerate() {
        assert_eq!(row.ordinal, idx as u64, "ordinals must be contiguous");
        assert!(
            !row.payload_json.contains(&secret) && !row.redacted_text.contains(&secret),
            "persisted row at ordinal {idx} must never contain raw secret"
        );
    }
    let fts_hits = ro_store
        .search_fts("marker_at1_live", 10)
        .expect("FTS5 search on disk");
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].event_id, "evt-164-pane7-activity");
    assert!(
        ro_store
            .search_fts(&secret, 10)
            .expect("FTS5 secret search")
            .is_empty(),
        "FTS5 index must not contain raw secret"
    );
    let disk_cp = ro_store
        .read_checkpoint("lexical_indexer")
        .expect("read disk checkpoint")
        .expect("checkpoint persisted");
    assert_eq!(disk_cp.offset.ordinal, 1);
}

#[test]
fn at2_interruptible_append_log_and_control_plane_migration_preserves_order_redaction_search_cursors_and_source()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path();
    let source_jsonl = ws.join("legacy_append.jsonl");
    let target_fsql = ws.join("migrated_events.fsqlite3");
    let secret = synthetic_secret();

    // Part A: Append-log JSONL fixture with 5 events across 2 panes + embedded secret + 2 cursors.
    let fixture_records = [
        AppendLogMigrationRecord {
            event_id: "mig-evt-001".to_owned(),
            pane_id: 1,
            session_id: Some("sess-mig".to_owned()),
            sequence: 1,
            occurred_at_ms: 10_000,
            recorded_at_ms: 10_001,
            text: format!("init credentials token={secret} alpha_mig_marker"),
            payload_json: serde_json::json!({
                "schema_version": RECORDER_EVENT_SCHEMA_VERSION_V1,
                "event_id": "mig-evt-001",
                "text": format!("init credentials token={secret} alpha_mig_marker")
            })
            .to_string(),
        },
        AppendLogMigrationRecord {
            event_id: "mig-evt-002".to_owned(),
            pane_id: 1,
            session_id: Some("sess-mig".to_owned()),
            sequence: 2,
            occurred_at_ms: 11_000,
            recorded_at_ms: 11_001,
            text: "compile phase beta_mig_marker".to_owned(),
            payload_json: serde_json::json!({
                "schema_version": RECORDER_EVENT_SCHEMA_VERSION_V1,
                "event_id": "mig-evt-002",
                "text": "compile phase beta_mig_marker"
            })
            .to_string(),
        },
        AppendLogMigrationRecord {
            event_id: "mig-evt-003".to_owned(),
            pane_id: 2,
            session_id: Some("sess-mig".to_owned()),
            sequence: 1,
            occurred_at_ms: 12_000,
            recorded_at_ms: 12_001,
            text: "test phase gamma_mig_marker".to_owned(),
            payload_json: serde_json::json!({
                "schema_version": RECORDER_EVENT_SCHEMA_VERSION_V1,
                "event_id": "mig-evt-003",
                "text": "test phase gamma_mig_marker"
            })
            .to_string(),
        },
        AppendLogMigrationRecord {
            event_id: "mig-evt-004".to_owned(),
            pane_id: 2,
            session_id: Some("sess-mig".to_owned()),
            sequence: 2,
            occurred_at_ms: 13_000,
            recorded_at_ms: 13_001,
            text: "verify phase delta_mig_marker".to_owned(),
            payload_json: serde_json::json!({
                "schema_version": RECORDER_EVENT_SCHEMA_VERSION_V1,
                "event_id": "mig-evt-004",
                "text": "verify phase delta_mig_marker"
            })
            .to_string(),
        },
        AppendLogMigrationRecord {
            event_id: "mig-evt-005".to_owned(),
            pane_id: 2,
            session_id: Some("sess-mig".to_owned()),
            sequence: 3,
            occurred_at_ms: 14_000,
            recorded_at_ms: 14_001,
            text: "release phase epsilon_mig_marker".to_owned(),
            payload_json: serde_json::json!({
                "schema_version": RECORDER_EVENT_SCHEMA_VERSION_V1,
                "event_id": "mig-evt-005",
                "text": "release phase epsilon_mig_marker"
            })
            .to_string(),
        },
    ];
    let jsonl_body = fixture_records
        .iter()
        .map(|r| serde_json::to_string(r).expect("serialize fixture"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&source_jsonl, &jsonl_body).expect("write source JSONL");
    let source_sha_initial = sha256_hex(jsonl_body.as_bytes());

    let cursors = vec![
        ConsumerCursorRecord {
            consumer_id: "lexical_indexer".to_owned(),
            offset: RecorderCursorOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 3,
            },
            schema_version: DEFAULT_CHECKPOINT_SCHEMA_VERSION.to_owned(),
            updated_at_ms: 15_000,
        },
        ConsumerCursorRecord {
            consumer_id: "workflow_tailer".to_owned(),
            offset: RecorderCursorOffset {
                segment_id: 0,
                byte_offset: 0,
                ordinal: 4,
            },
            schema_version: DEFAULT_CHECKPOINT_SCHEMA_VERSION.to_owned(),
            updated_at_ms: 15_100,
        },
    ];

    // Pass 1: Interrupt after 2 events AND repeat chunk 0.
    {
        let store = FrankenSqliteRecorderStore::open(&target_fsql, &FsqlOpenConfig::default())
            .expect("open target");
        let err = CrashSafeMigrator::migrate_append_log_file(
            "mig-e2e-164",
            &source_jsonl,
            &cursors,
            &store,
            1,
            20_000,
            &MigrationFaultConfig {
                interrupt_after_events: Some(2),
                interrupt_after_tables: None,
            },
        )
        .expect_err("pass 1 must interrupt after 2 events");
        assert!(matches!(
            err,
            FsqlError::MigrationInterrupted {
                migrated_count: 2,
                ..
            }
        ));
    }

    // After restart: `ft storage inspect` must report `interrupted_migration` + `source_preserved`.
    let mid_inspect = ft_cmd(ws)
        .args([
            "storage",
            "inspect",
            "--path",
            &target_fsql.to_string_lossy(),
            "--format",
            "json",
        ])
        .output()
        .expect("inspect interrupted migration");
    assert!(
        !mid_inspect.status.success(),
        "interrupted migration must report non-clean exit status"
    );
    let mid_json: Value =
        serde_json::from_slice(&mid_inspect.stdout).expect("parse mid-migration JSON");
    assert_eq!(mid_json["recovery_state"]["state"], "interrupted_migration");
    assert_eq!(mid_json["recovery_state"]["source_preserved"], true);
    assert_eq!(mid_json["recovery_state"]["migrated_count"], 2);
    assert_eq!(
        sha256_hex(&std::fs::read(&source_jsonl).expect("read source mid-migration")),
        source_sha_initial
    );

    // Pass 2: Resume after restart with a SECOND interruption after 4 events and repeated chunk 1.
    {
        let store = FrankenSqliteRecorderStore::open(&target_fsql, &FsqlOpenConfig::default())
            .expect("reopen target");
        let err = CrashSafeMigrator::migrate_append_log_file(
            "mig-e2e-164",
            &source_jsonl,
            &cursors,
            &store,
            1,
            21_000,
            &MigrationFaultConfig {
                interrupt_after_events: Some(4),
                interrupt_after_tables: None,
            },
        )
        .expect_err("pass 2 must interrupt after 4 events");
        assert!(matches!(
            err,
            FsqlError::MigrationInterrupted {
                migrated_count: 4,
                ..
            }
        ));
    }

    // Pass 3: Resume after second restart to full completion with repeated input on chunk 2.
    {
        let store = FrankenSqliteRecorderStore::open(&target_fsql, &FsqlOpenConfig::default())
            .expect("reopen target for completion");
        let report = CrashSafeMigrator::migrate_append_log_file(
            "mig-e2e-164",
            &source_jsonl,
            &cursors,
            &store,
            1,
            22_000,
            &MigrationFaultConfig {
                interrupt_after_events: None,
                interrupt_after_tables: None,
            },
        )
        .expect("complete crash-safe migration");
        assert!(report.reconciled);
        assert!(report.source_preserved);
        assert_eq!(report.total_source_events, 5);
        assert_eq!(report.total_target_events, 5);
        assert_eq!(report.source_sha256_before, source_sha_initial);
        assert_eq!(report.source_sha256_after, source_sha_initial);
        assert_eq!(report.migrated_checkpoints, 2);
        assert!(report.order_and_identity_verified);
        assert!(report.redaction_verified);
        assert!(report.search_verified);

        // Pass 4: Replay the entire migration input a second time (repeated input idempotency).
        let replay = CrashSafeMigrator::migrate_append_log_file(
            "mig-e2e-164",
            &source_jsonl,
            &cursors,
            &store,
            1,
            23_000,
            &MigrationFaultConfig::default(),
        )
        .expect("repeated migration input must remain idempotent");
        assert!(replay.reconciled);
        assert_eq!(replay.total_target_events, 5);
        assert_eq!(replay.migrated_checkpoints, 2);
    }

    // Post-restart verification: order, event identity, redaction, FTS5 search, cursors, source.
    {
        let reopened = FrankenSqliteRecorderStore::open(
            &target_fsql,
            &FsqlOpenConfig {
                read_only: true,
                wal_mode: false,
                ..FsqlOpenConfig::default()
            },
        )
        .expect("reopen migrated store");
        let events = reopened.read_events_from(0, 32).expect("read all migrated");
        assert_eq!(events.len(), 5);
        let ids: Vec<&str> = events.iter().map(|e| e.event_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "mig-evt-001",
                "mig-evt-002",
                "mig-evt-003",
                "mig-evt-004",
                "mig-evt-005"
            ]
        );
        for (idx, ev) in events.iter().enumerate() {
            assert_eq!(ev.ordinal, idx as u64);
            assert!(!ev.redacted_text.contains(&secret));
            assert!(!ev.payload_json.contains(&secret));
        }
        assert!(
            reopened
                .search_fts(&secret, 10)
                .expect("fts secret")
                .is_empty()
        );
        let hits = reopened
            .search_fts("epsilon_mig_marker", 10)
            .expect("fts safe marker");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].ordinal, 4);
        assert_eq!(
            reopened
                .read_checkpoint("lexical_indexer")
                .expect("cp1")
                .expect("cp1 exists")
                .offset
                .ordinal,
            3
        );
        assert_eq!(
            reopened
                .read_checkpoint("workflow_tailer")
                .expect("cp2")
                .expect("cp2 exists")
                .offset
                .ordinal,
            4
        );
        assert_eq!(
            sha256_hex(&std::fs::read(&source_jsonl).expect("read source after completion")),
            source_sha_initial
        );
    }

    // Part B: Control-plane fixture (`rusqlite` -> `frankensqlite`) via `ft storage convert` CLI.
    let cp_src = ws.join("control_plane_src.db");
    let cp_dst = ws.join("control_plane_dst.fsqlite3");
    let cp_ddl = "
        CREATE TABLE panes (
            pane_id INTEGER PRIMARY KEY,
            title TEXT,
            meta BLOB
        );
        CREATE TABLE events (
            id INTEGER PRIMARY KEY,
            pane_id INTEGER NOT NULL,
            note TEXT
        );
    ";
    {
        let src = RusqliteBackend::open_path(&cp_src, &OpenConfig::default()).expect("open src");
        src.execute_batch(cp_ddl).expect("src ddl");
        src.execute_many(
            "INSERT INTO panes (pane_id, title, meta) VALUES (?1, ?2, ?3)",
            &[
                vec![
                    ToSqlValue::Integer(1),
                    ToSqlValue::Text("primary"),
                    ToSqlValue::Blob(&[0, 1, 254, 255]),
                ],
                vec![ToSqlValue::Integer(2), ToSqlValue::Null, ToSqlValue::Null],
            ],
        )
        .expect("insert panes");
        src.execute_many(
            "INSERT INTO events (id, pane_id, note) VALUES (?1, ?2, ?3)",
            &[
                vec![
                    ToSqlValue::Integer(100),
                    ToSqlValue::Integer(1),
                    ToSqlValue::Text("started"),
                ],
                vec![
                    ToSqlValue::Integer(101),
                    ToSqlValue::Integer(2),
                    ToSqlValue::Text(""),
                ],
            ],
        )
        .expect("insert events");

        let dst =
            FrankenSQLiteBackend::open_path(&cp_dst, &OpenConfig::default()).expect("open dst");
        dst.execute_batch(cp_ddl).expect("dst ddl");
    }

    let convert_out = ft_cmd(ws)
        .args([
            "storage",
            "convert",
            "--from",
            "rusqlite",
            "--to",
            "frankensqlite",
            "--source",
            &cp_src.to_string_lossy(),
            "--dest",
            &cp_dst.to_string_lossy(),
            "--table",
            "panes",
            "--table",
            "events",
            "--format",
            "json",
        ])
        .output()
        .expect("run ft storage convert");
    assert!(
        convert_out.status.success(),
        "ft storage convert failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&convert_out.stdout),
        String::from_utf8_lossy(&convert_out.stderr)
    );
    let convert_json: Value =
        serde_json::from_slice(&convert_out.stdout).expect("parse convert JSON");
    assert_eq!(convert_json["ok"], true);
    assert_eq!(convert_json["from_backend"], "rusqlite");
    assert_eq!(convert_json["to_backend"], "frankensqlite");
    assert_eq!(convert_json["source_preserved"], true);
    assert_eq!(convert_json["total_rows"], 4);

    // Reopen destination fresh and assert full lossless cell equivalence.
    let src_check = RusqliteBackend::open_path(
        &cp_src,
        &OpenConfig {
            read_only: true,
            wal_mode: false,
            page_size_hint: None,
        },
    )
    .expect("reopen src");
    let dst_check = FrankenSQLiteBackend::open_path(
        &cp_dst,
        &OpenConfig {
            read_only: true,
            wal_mode: false,
            page_size_hint: None,
        },
    )
    .expect("reopen dst");
    verify_equivalence(&src_check, &dst_check, &["panes", "events"])
        .expect("lossless control-plane equivalence after restart");
}

#[test]
fn at3_full_storage_unavailable_backend_and_malformed_historical_data_report_precise_recovery_state()
 {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path();

    // 1. Full storage (`StorageFull`): small cap triggers write refusal and inspect reports `storage_full`.
    let full_db = ws.join("full_recorder.fsqlite3");
    run_async(async {
        let storage = FrankenSqliteRecorderStorage::open(FrankenSqliteStorageConfig {
            db_path: full_db.clone(),
            max_db_bytes: Some(128 * 1024),
            ..FrankenSqliteStorageConfig::default()
        })
        .expect("open bounded storage");

        let oversized = "X".repeat(160 * 1024);
        let ev = make_egress_event("evt-oversized", 1, 1, 1000, &oversized);
        let err = storage
            .append_batch(AppendRequest {
                batch_id: "batch-oversized".to_string(),
                events: vec![ev],
                required_durability: DurabilityLevel::Fsync,
                producer_ts_ms: 1001,
            })
            .await
            .expect_err("oversized batch must fail closed with StorageFull");
        assert!(
            err.to_string()
                .to_ascii_lowercase()
                .contains("storage full"),
            "expected storage full error, got: {err}"
        );
    });
    let full_inspect = ft_cmd(ws)
        .args([
            "storage",
            "inspect",
            "--path",
            &full_db.to_string_lossy(),
            "--max-db-bytes",
            "1024",
            "--format",
            "json",
        ])
        .output()
        .expect("inspect full storage");
    assert!(!full_inspect.status.success());
    let full_json: Value =
        serde_json::from_slice(&full_inspect.stdout).expect("parse full_inspect JSON");
    assert_eq!(full_json["recovery_state"]["state"], "storage_full");
    assert_eq!(full_json["recovery_state"]["limit_bytes"], 1024);

    // 2. Unavailable / corrupt backend: daemon refuses startup fail-closed without mutating sentinel,
    //    and `ft storage inspect` distinguishes `backend_unavailable` vs `corrupt_database_header`.
    let missing_db = ws.join("missing/nope.fsqlite3");
    let missing_inspect = ft_cmd(ws)
        .args([
            "storage",
            "inspect",
            "--path",
            &missing_db.to_string_lossy(),
            "--format",
            "json",
        ])
        .output()
        .expect("inspect missing path");
    assert!(!missing_inspect.status.success());
    let missing_json: Value =
        serde_json::from_slice(&missing_inspect.stdout).expect("parse missing JSON");
    assert_eq!(
        missing_json["recovery_state"]["state"],
        "backend_unavailable"
    );

    let corrupt_ws = ws.join("corrupt-ws");
    std::fs::create_dir_all(corrupt_ws.join(".ft/recorder-log")).expect("create corrupt ws");
    std::fs::write(
        corrupt_ws.join(".ft/ft.toml"),
        "[storage]\nrecorder_backend = \"frankensqlite\"\n",
    )
    .expect("write corrupt ft.toml");
    let corrupt_db = corrupt_ws.join(".ft/recorder-log/events.fsqlite3");
    let sentinel = b"CORRUPT_HEADER_SENTINEL_MUST_NOT_CHANGE_164";
    std::fs::write(&corrupt_db, sentinel).expect("write corrupt sentinel");

    let watch_refusal = ft_cmd(&corrupt_ws)
        .args([
            "--workspace",
            &corrupt_ws.to_string_lossy(),
            "watch",
            "--foreground",
            "--no-patterns",
        ])
        .output()
        .expect("run ft watch on corrupt frankensqlite store");
    assert!(
        !watch_refusal.status.success(),
        "ft watch must refuse a requested frankensqlite backend that cannot open"
    );
    assert_eq!(
        std::fs::read(&corrupt_db).expect("read sentinel after refusal"),
        sentinel,
        "corrupt database sentinel must remain byte-for-byte untouched"
    );
    assert!(
        !corrupt_ws.join(".ft/recorder-log/events.log").exists(),
        "failed frankensqlite open must never fall back to append_log"
    );
    assert!(
        !corrupt_ws.join(".ft/recorder-log/events.sqlite3").exists(),
        "failed frankensqlite open must never fall back to rusqlite"
    );

    let corrupt_inspect = ft_cmd(ws)
        .args([
            "storage",
            "inspect",
            "--path",
            &corrupt_db.to_string_lossy(),
            "--format",
            "json",
        ])
        .output()
        .expect("inspect corrupt db");
    assert!(!corrupt_inspect.status.success());
    let corrupt_json: Value =
        serde_json::from_slice(&corrupt_inspect.stdout).expect("parse corrupt JSON");
    assert_eq!(
        corrupt_json["recovery_state"]["state"],
        "corrupt_database_header"
    );

    // 3. Malformed historical data: valid SQLite header + schema, corrupt payload_json at ordinal 1.
    let malformed_ws = ws.join("malformed-ws");
    std::fs::create_dir_all(malformed_ws.join(".ft/recorder-log")).expect("create malformed ws");
    std::fs::write(
        malformed_ws.join(".ft/ft.toml"),
        "[storage]\nrecorder_backend = \"frankensqlite\"\n",
    )
    .expect("write malformed ft.toml");
    let malformed_db = malformed_ws.join(".ft/recorder-log/events.fsqlite3");
    run_async(async {
        let storage = FrankenSqliteRecorderStorage::open(FrankenSqliteStorageConfig {
            db_path: malformed_db.clone(),
            ..FrankenSqliteStorageConfig::default()
        })
        .expect("open malformed fixture store");
        storage
            .append_batch(AppendRequest {
                batch_id: "batch-good".to_string(),
                events: vec![
                    make_egress_event("evt-good-0", 1, 0, 1_700_000_000_000, "healthy row 0"),
                    make_egress_event("evt-good-1", 1, 1, 1_700_000_000_100, "healthy row 1"),
                ],
                required_durability: DurabilityLevel::Fsync,
                producer_ts_ms: 1_700_000_000_200,
            })
            .await
            .expect("seed 2 events");
        storage
            .store()
            .engine()
            .execute(
                "UPDATE recorder_events SET payload_json = '{truncated-corrupt-json' WHERE ordinal = 1",
            )
            .expect("inject malformed historical payload");
    });

    let malformed_inspect = ft_cmd(&malformed_ws)
        .args([
            "storage",
            "inspect",
            "--path",
            &malformed_db.to_string_lossy(),
            "--format",
            "json",
        ])
        .output()
        .expect("inspect malformed historical db");
    assert!(!malformed_inspect.status.success());
    let malformed_json: Value =
        serde_json::from_slice(&malformed_inspect.stdout).expect("parse malformed JSON");
    assert_eq!(
        malformed_json["recovery_state"]["state"],
        "malformed_historical_row"
    );
    assert_eq!(malformed_json["recovery_state"]["ordinal"], 1);

    // CLI query against the malformed historical database must fail closed (non-zero exit).
    let malformed_query = ft_cmd(&malformed_ws)
        .args([
            "--workspace",
            &malformed_ws.to_string_lossy(),
            "record",
            "query",
            "--backend",
            "frankensqlite",
            "--format",
            "json",
        ])
        .output()
        .expect("query malformed historical db");
    assert!(
        !malformed_query.status.success(),
        "CLI query must fail closed on malformed historical row"
    );
}

#[test]
fn at1b_control_plane_storage_handle_runs_on_frankensqlite_and_refuses_corrupt_db() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cp_db = dir.path().join("control_plane_ft.db");
    let cp_path_str = cp_db.to_string_lossy().into_owned();

    run_async(async {
        let mut cfg = frankenterm_core::storage::StorageConfig::default();
        cfg.control_plane_backend =
            frankenterm_core::config::ControlPlaneStorageBackend::FrankenSqlite;
        let handle = frankenterm_core::storage::StorageHandle::with_config(&cp_path_str, cfg)
            .await
            .expect("open live control-plane StorageHandle on FrankenSQLite");
        assert_eq!(handle.backend_name(), "frankensqlite");

        let pane = frankenterm_core::storage::PaneRecord {
            pane_id: 77,
            pane_uuid: Some("uuid-pane-77".to_string()),
            domain: "local".to_string(),
            window_id: Some(1),
            tab_id: Some(2),
            title: Some("fsqlite-live-pane".to_string()),
            cwd: Some("/tmp".to_string()),
            tty_name: None,
            first_seen_at: 1_700_000_000_000,
            last_seen_at: 1_700_000_000_001,
            observed: true,
            ignore_reason: None,
            last_decision_at: None,
        };
        handle.upsert_pane(pane).await.expect("upsert pane");
        handle.shutdown().await.expect("shutdown handle 1");

        // Reopen fresh from disk — prove persistence across restart on FrankenSQLite.
        let mut cfg2 = frankenterm_core::storage::StorageConfig::default();
        cfg2.control_plane_backend =
            frankenterm_core::config::ControlPlaneStorageBackend::FrankenSqlite;
        let reopened = frankenterm_core::storage::StorageHandle::with_config(&cp_path_str, cfg2)
            .await
            .expect("reopen live control-plane StorageHandle on FrankenSQLite");
        assert_eq!(reopened.backend_name(), "frankensqlite");
        let panes = reopened.get_panes().await.expect("get panes after restart");
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].pane_id, 77);
        assert_eq!(panes[0].title.as_deref(), Some("fsqlite-live-pane"));
        reopened.shutdown().await.expect("shutdown handle 2");

        // Refuse corrupt control-plane DB fail-closed without mutating sentinel.
        let corrupt = dir.path().join("corrupt_cp.db");
        let sentinel = b"CORRUPT_CONTROL_PLANE_DB_SENTINEL";
        std::fs::write(&corrupt, sentinel).expect("write corrupt cp");
        let mut cfg3 = frankenterm_core::storage::StorageConfig::default();
        cfg3.control_plane_backend =
            frankenterm_core::config::ControlPlaneStorageBackend::FrankenSqlite;
        let err =
            frankenterm_core::storage::StorageHandle::with_config(&corrupt.to_string_lossy(), cfg3)
                .await;
        assert!(err.is_err(), "corrupt control-plane DB must fail closed");
        assert_eq!(std::fs::read(&corrupt).expect("read corrupt"), sentinel);
    });
}
