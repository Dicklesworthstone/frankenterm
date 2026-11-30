//! ft-u6fba Phase 1b: extracted from storage.rs (mod tests).
//! Sibling submodule of `storage` — `use super::*;` resolves to
//! `crate::storage::*`.
//!
//! Renamed from `mod tests` (the original 3,158-line block) to
//! `policy_decision_tests` because `tests` is conventionally reserved for the
//! cargo test-binary entry name.

use super::*;
use rusqlite::{Connection, params};

#[test]
fn blocking_policy_denial_audit_never_creates_or_recreates_storage() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("audit.sqlite3");
    let record = PolicyDeniedAuditRecord {
        id: 0,
        ts_ms: 1_700_000_000_000,
        agent_id: None,
        tool_name: "wa.mission_pause".to_string(),
        intent_hash: Some("opaque-intent".to_string()),
        reason: "System kill switch blocks new actions".to_string(),
        reason_code: PolicyDeniedAuditRecord::REASON_CODE_DENIED.to_string(),
        rule_id: Some("policy.kill_switch".to_string()),
        decision: PolicyDeniedAuditRecord::DECISION_DENIED.to_string(),
    };

    assert!(record_policy_denial_audit_blocking(&path, &record).is_err());
    assert!(
        !path.exists(),
        "denial audit must not create workspace storage"
    );

    {
        let connection = Connection::open(&path).unwrap();
        initialize_schema(&connection).unwrap();
    }
    let id = record_policy_denial_audit_blocking(&path, &record).unwrap();
    {
        let connection =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let saved: (String, String, String, String) = connection
            .query_row(
                "SELECT tool_name, reason_code, rule_id, decision FROM policy_denied_audit WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(saved.0, record.tool_name);
        assert_eq!(saved.1, record.reason_code);
        assert_eq!(Some(saved.2), record.rule_id);
        assert_eq!(saved.3, record.decision);
    }

    // The authority path can disappear after admission. An existence check
    // before an OPEN_CREATE would recreate an unauthoritative database here.
    let relocated = directory.path().join("relocated.sqlite3");
    std::fs::rename(&path, &relocated).unwrap();
    let retained = std::fs::read(&relocated).unwrap();
    assert!(record_policy_denial_audit_blocking(&path, &record).is_err());
    assert!(
        !path.exists(),
        "denial audit must not recreate a moved database"
    );
    assert_eq!(std::fs::read(&relocated).unwrap(), retained);

    // A replacement that is not a database is also left untouched.
    let sentinel = b"replacement is not workspace storage";
    std::fs::write(&path, sentinel).unwrap();
    assert!(record_policy_denial_audit_blocking(&path, &record).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), sentinel);
    assert_eq!(std::fs::read(&relocated).unwrap(), retained);
}

fn record_audit_action_for_conn(conn: &mut Connection, action: &AuditActionRecord) -> Result<i64> {
    with_test_storage_backend(conn, |backend| record_audit_action_backend(backend, action))
}

fn upsert_fts_pane_progress_for_conn(
    conn: &mut Connection,
    progress: &FtsPaneProgress,
) -> Result<()> {
    with_test_storage_backend(conn, |backend| {
        upsert_fts_pane_progress_backend(backend, progress)
    })
}

fn get_fts_pane_progress_for_conn(
    conn: &mut Connection,
    pane_id: u64,
) -> Result<Option<FtsPaneProgress>> {
    with_test_storage_backend(conn, |backend| {
        get_fts_pane_progress_backend(backend, pane_id)
    })
}

fn sync_fts_for_pane_for_conn(
    conn: &mut Connection,
    pane_id: u64,
    config: &FtsSyncConfig,
) -> Result<(u64, u64)> {
    with_test_storage_backend(conn, |backend| {
        sync_fts_for_pane_backend(backend, pane_id, config)
    })
}

fn check_and_recover_wal_for_conn(conn: Connection, db_path: &str) -> Result<Connection> {
    let backend = RusqliteBackend::new(conn)
        .map_err(|error| storage_backend_error("Initialize WAL recovery backend", error))?;
    check_and_recover_wal(&backend, db_path)?;
    backend
        .into_connection()
        .map_err(|error| storage_backend_error("Reclaim WAL recovery connection", error).into())
}

fn typed_decision_context_json(
    action: crate::policy::ActionKind,
    actor: crate::policy::ActorKind,
    surface: crate::policy::PolicySurface,
) -> String {
    let mut context = crate::policy::DecisionContext::empty();
    context.action = action;
    context.actor = actor;
    context.surface = surface;
    context.set_determining_rule("policy.allow");
    context.add_evidence("surface", surface.as_str());
    serde_json::to_string(&context).unwrap()
}

fn typed_sensitive_decision_context_json(
    action: crate::policy::ActionKind,
    actor: crate::policy::ActorKind,
    surface: crate::policy::PolicySurface,
    secret: &str,
) -> String {
    let mut context = crate::policy::DecisionContext::empty();
    context.action = action;
    context.actor = actor;
    context.surface = surface;
    context.text_summary = Some(format!("token {secret}"));
    context.set_determining_rule("policy.allow");
    context.add_evidence("token", secret);
    serde_json::to_string(&context).unwrap()
}

// =========================================================================
// Schema Initialization Tests
// =========================================================================

/// ft-k542h: a fault between v0-init steps must roll back the entire
/// triple atomically. The fault-injection setter forces a synthetic
/// failure after `repair_existing_v0_tables_before_schema_sql`; we then
/// assert that user_version is still 0, no migration rows were
/// recorded, and a subsequent (un-faulted) `initialize_schema` call
/// completes the migration cleanly. This proves the BEGIN IMMEDIATE /
/// ROLLBACK wrapper around the v0 init path actually rolls back.
#[test]
fn v0_init_fault_after_repair_rolls_back_atomically() {
    // Build a minimal v0 database: a stale `audit_actions` table that
    // is missing the `correlation_id` column added in migration v12.
    // This is the exact shape `repair_existing_v0_tables_before_schema_sql`
    // would mutate via ALTER TABLE.
    let conn = Connection::open_in_memory().unwrap();
    // Bootstrap the canonical schema, then regress to the legacy v0
    // shape: drop `audit_actions.correlation_id` (added in migration v12)
    // and reset `user_version` to 0. This simulates an existing v0 DB
    // whose `audit_actions` table predates the column —
    // `repair_existing_v0_tables_before_schema_sql` will want to
    // re-add it via `ALTER TABLE`, which is exactly the change we're
    // asserting rolls back atomically on fault.
    let (preamble, body) = split_schema_sql_pragmas();
    if !preamble.trim().is_empty() {
        conn.execute_batch(&preamble).unwrap();
    }
    conn.execute_batch(&body).unwrap();
    // Drop the index that references correlation_id before dropping the
    // column itself; SQLite refuses DROP COLUMN while a dependent index
    // exists. The repair path will recreate both.
    conn.execute_batch("DROP INDEX IF EXISTS idx_audit_actions_correlation")
        .unwrap();
    conn.execute_batch("ALTER TABLE audit_actions DROP COLUMN correlation_id")
        .unwrap();
    conn.execute_batch("PRAGMA user_version = 0").unwrap();

    // Sanity check: we are starting on an existing v0 DB without the column.
    assert_eq!(get_user_version(&conn).unwrap(), 0);
    assert!(table_exists(&conn, "audit_actions").unwrap());
    assert!(!table_has_column(&conn, "audit_actions", "correlation_id").unwrap());
    assert!(!needs_initialization(&conn).unwrap());

    // Inject a fault that fires immediately after the repair step.
    set_v0_init_fault_for_test(Some(V0InitStep::RepairComplete));

    let err = initialize_schema(&conn).expect_err("fault must propagate");
    assert!(
        err.to_string()
            .contains("v0 init: migration mutation failed"),
        "the public error must identify the failed migration phase without exposing its internal cause, got: {err}"
    );

    // Atomicity invariants: the outer transaction rolled back, so:
    // - user_version is still 0 (no migration committed)
    // - the column the repair would have added is NOT present
    // - schema_migrations table either does not exist or holds no rows
    // - the connection is back in autocommit mode (no dangling BEGIN)
    assert_eq!(
        get_user_version(&conn).unwrap(),
        0,
        "user_version must be unchanged after rollback"
    );
    assert!(
        !table_has_column(&conn, "audit_actions", "correlation_id").unwrap(),
        "repair ALTER must have rolled back"
    );
    assert!(
        conn.is_autocommit(),
        "transaction must be closed after rollback (otherwise BEGIN leaked)"
    );

    // Second call (fault cleared by the helper after firing) must
    // succeed and leave the DB in a fully-migrated state. This proves
    // the partial state from the first attempt did not poison the DB.
    initialize_schema(&conn).expect("re-init after rollback must succeed");
    assert_eq!(get_user_version(&conn).unwrap(), SCHEMA_VERSION);
    assert!(
        table_has_column(&conn, "audit_actions", "correlation_id").unwrap(),
        "correlation_id must be present after successful re-init"
    );
}

#[test]
fn schema_initializes_on_fresh_db() {
    let conn = Connection::open_in_memory().unwrap();

    // Should need initialization
    assert!(needs_initialization(&conn).unwrap());

    // Initialize
    initialize_schema(&conn).unwrap();

    // Should not need initialization anymore
    assert!(!needs_initialization(&conn).unwrap());

    // Version should be recorded
    let version = get_schema_version(&conn).unwrap();
    assert_eq!(version, Some(SCHEMA_VERSION));
}

#[test]
fn schema_is_idempotent() {
    let conn = Connection::open_in_memory().unwrap();

    // Initialize twice
    initialize_schema(&conn).unwrap();
    initialize_schema(&conn).unwrap();

    // Should still be valid
    let version = get_schema_version(&conn).unwrap();
    assert_eq!(version, Some(SCHEMA_VERSION));
}

#[test]
fn all_tables_exist_after_init() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let expected_tables = [
        "schema_version",
        "panes",
        "output_segments",
        "segment_embeddings",
        "output_gaps",
        "events",
        "event_labels",
        "event_notes",
        "workflow_executions",
        "workflow_step_logs",
        "audit_actions",
        "action_undo",
        "approval_tokens",
        "config",
        "saved_searches",
        "maintenance_log",
        "pane_bookmarks",
    ];

    for table in &expected_tables {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "Table {table} should exist");
    }
}

#[test]
fn segment_embeddings_schema_is_canonical_after_init() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    assert!(segment_embeddings_table_is_canonical(&conn).unwrap());

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", 1_700_000_000_000i64, 1_700_000_000_000i64, 1],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![1i64, 1i64, 0i64, "segment", 7i64, 1_700_000_000_000i64],
        )
        .unwrap();

    conn.execute(
            "INSERT INTO segment_embeddings (segment_id, embedder_id, dimension, vector, embedded_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "hash", 8i64, vec![1u8, 2u8], 1_700_000_000i64],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO segment_embeddings (segment_id, embedder_id, dimension, vector, embedded_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "quality", 8i64, vec![3u8, 4u8], 1_700_000_001i64],
        )
        .unwrap();

    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM segment_embeddings WHERE segment_id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
}

// =========================================================================
// Migration Plan Tests
// =========================================================================

#[test]
fn migration_plan_empty_when_at_target() {
    let plan = build_migration_plan(SCHEMA_VERSION, SCHEMA_VERSION).unwrap();
    assert!(plan.steps.is_empty());
    assert_eq!(plan.from_version, SCHEMA_VERSION);
    assert_eq!(plan.to_version, SCHEMA_VERSION);
}

#[test]
fn downgrade_below_forward_only_floor_fails_closed() {
    // The newest forward-only migration defines the rollback floor from head.
    // V45 owns pending recorder-delivery evidence; v46 owns connector dispatch
    // and ingress evidence. Neither boundary may become reversible. A later
    // reversible tail may roll back to, but never below, the newest floor.
    // The historical v35 index-only tail remains independently reversible.
    for version in [45, 46] {
        let migration = MIGRATIONS
            .iter()
            .find(|migration| migration.version == version)
            .expect("durable delivery migrations must remain in the catalog");
        assert!(
            migration.down_sql.is_none(),
            "v{version} must not discard durable delivery authority on rollback"
        );
    }
    let forward_only_floor = MIGRATIONS
        .iter()
        .filter(|migration| migration.down_sql.is_none())
        .map(|migration| migration.version)
        .max()
        .expect("the v1 baseline is forward-only");
    let head_tail = build_migration_plan(SCHEMA_VERSION, forward_only_floor)
        .expect("head may roll back to the newest forward-only floor");
    assert_eq!(head_tail.from_version, SCHEMA_VERSION);
    assert_eq!(head_tail.to_version, forward_only_floor);
    let expected_tail: Vec<_> = MIGRATIONS
        .iter()
        .rev()
        .filter(|migration| {
            migration.version > forward_only_floor && migration.version <= SCHEMA_VERSION
        })
        .map(|migration| migration.version)
        .collect();
    assert_eq!(
        head_tail
            .steps
            .iter()
            .map(|step| step.migration_version)
            .collect::<Vec<_>>(),
        expected_tail,
        "every reversible migration above the floor must be planned exactly once"
    );
    assert!(head_tail.steps.iter().all(|step| {
        step.migration_version > forward_only_floor && step.resulting_version >= forward_only_floor
    }));

    let reversible_tail = build_migration_plan(35, 34)
        .expect("the historical v35 index-only tail must remain reversible");
    assert_eq!(reversible_tail.steps.len(), 1);
    assert_eq!(reversible_tail.steps[0].migration_version, 35);
    assert_eq!(reversible_tail.steps[0].resulting_version, 34);

    for target in 1..forward_only_floor {
        let err = build_migration_plan(SCHEMA_VERSION, target)
            .expect_err("downgrade from the forward-only head must fail closed");
        assert!(
            err.to_string().contains("Rollback not supported"),
            "downgrade to {target} must surface the forward-only rollback error, got: {err}"
        );
    }
}

#[test]
fn migration_v33_down_up_roundtrip_preserves_the_reversible_tail() {
    let conn = Connection::open_in_memory().expect("open in-memory sqlite");
    initialize_schema(&conn).expect("initialize current schema");
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS events_retention_delete_guard;
         DROP TRIGGER IF EXISTS events_id_update_guard;
         DROP TRIGGER IF EXISTS events_monotonic_id_advance;
         DROP TRIGGER IF EXISTS events_monotonic_id_guard;
         DROP TRIGGER IF EXISTS event_retention_intervals_delete_guard;
         DROP TRIGGER IF EXISTS event_retention_intervals_update_guard;
         DROP TRIGGER IF EXISTS event_retention_intervals_insert_guard;
         DROP TRIGGER IF EXISTS event_retention_state_monotonic_guard;
         DROP TRIGGER IF EXISTS event_retention_state_delete_guard;
         DROP INDEX IF EXISTS idx_events_segment_id;
         DROP INDEX IF EXISTS idx_workflows_trigger_event_id;
         DROP TABLE IF EXISTS event_retention_delete_authorizations;
         DROP TABLE IF EXISTS event_retention_rotation_authorizations;
         DROP TABLE IF EXISTS event_retention_intervals;
         DROP TABLE IF EXISTS event_retention_state;
         PRAGMA user_version = 33;",
    )
    .expect("construct exact v33 fixture without discarding real evidence");

    let down = build_migration_plan(33, 32).expect("build v33 -> v32 plan");
    apply_migration_plan(&conn, &down).expect("apply v33 down migration");
    assert_eq!(get_user_version(&conn).expect("v32 user_version"), 32);
    for column in [
        "delivery_lease_token",
        "delivery_lease_acquired_at",
        "delivery_lease_expires_at",
    ] {
        assert!(
            !table_has_column(&conn, "events", column).expect("inspect v32 events schema"),
            "v33 down migration must remove {column}"
        );
    }

    let up = build_migration_plan(32, 33).expect("build v32 -> v33 plan");
    apply_migration_plan(&conn, &up).expect("apply v33 up migration");
    assert_eq!(get_user_version(&conn).expect("v33 user_version"), 33);
    for column in [
        "delivery_lease_token",
        "delivery_lease_acquired_at",
        "delivery_lease_expires_at",
    ] {
        assert!(
            table_has_column(&conn, "events", column).expect("inspect v33 events schema"),
            "v33 up migration must restore {column}"
        );
    }
}

#[test]
fn migration_v18_preserves_existing_events() {
    // Downgrading head -> v17 is structurally impossible because v34 is now
    // the forward-only floor, so build the pre-v18 shape directly:
    // the minimal `panes` + `events` tables the frozen v18 migration
    // operates on, plus `schema_version` for the migration bookkeeping.
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE panes (
             pane_id INTEGER PRIMARY KEY,
             domain TEXT NOT NULL,
             first_seen_at INTEGER NOT NULL,
             last_seen_at INTEGER NOT NULL,
             observed INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             pane_id INTEGER NOT NULL REFERENCES panes(pane_id),
             rule_id TEXT NOT NULL,
             agent_type TEXT NOT NULL,
             event_type TEXT NOT NULL,
             severity TEXT NOT NULL,
             confidence REAL NOT NULL,
             detected_at INTEGER NOT NULL
         );
         CREATE TABLE schema_version (
             version INTEGER NOT NULL,
             applied_at INTEGER NOT NULL,
             description TEXT
         );",
    )
    .unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane + event using the pre-v18 schema (no triage columns/tables).
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    conn.execute(
            "INSERT INTO events (pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![1i64, "codex.usage_limit", "codex", "usage", "warning", 0.95, now_ms],
        )
        .unwrap();

    let count_before: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count_before, 1);

    // Apply the real v18 migration step and verify the event row survives.
    let migration = MIGRATIONS
        .iter()
        .find(|migration| migration.version == 18)
        .expect("v18 migration exists");
    apply_migration_step(
        &conn,
        &MigrationStep {
            migration_version: migration.version,
            resulting_version: migration.version,
            description: migration.description,
            direction: MigrationDirection::Up,
        },
    )
    .unwrap();
    assert_eq!(get_user_version(&conn).unwrap(), 18);

    let count_after: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count_after, 1);

    // New columns/tables should exist after the migration.
    let triage_state: Option<String> = conn
        .query_row("SELECT triage_state FROM events WHERE id = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(triage_state.is_none());

    let labels_table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='event_labels'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(labels_table, 1);
}

#[test]
fn fts_table_exists_after_init() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='output_segments_fts'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "FTS5 table should exist");
}

#[test]
fn action_history_view_exists_after_init() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='view' AND name='action_history'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "action_history view should exist");
}

#[test]
fn wal_mode_is_enabled() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    // In-memory databases use "memory" mode, but WAL works on file-based DBs
    assert!(mode == "memory" || mode == "wal");
}

// =========================================================================
// WAL Recovery Tests (wa-o8j)
// =========================================================================

#[test]
fn wal_recovery_passes_on_fresh_in_memory_db() {
    let conn = Connection::open_in_memory().unwrap();
    // Should pass without error on a fresh database
    // Note: in-memory DBs don't have WAL files, but the function should handle this
    check_and_recover_wal_for_conn(conn, ":memory:").unwrap();
}

#[test]
fn wal_recovery_passes_integrity_check() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();
    // After schema init, integrity check should still pass
    check_and_recover_wal_for_conn(conn, ":memory:").unwrap();
}

#[test]
fn wal_recovery_with_file_db() {
    use std::fs;
    let temp_dir = std::env::temp_dir();
    let db_path = temp_dir.join(format!("wa_test_wal_recovery_{}.db", std::process::id()));
    let db_path_str = db_path.to_string_lossy().to_string();

    // Create and populate a database
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        initialize_schema(&conn).unwrap();
        // Insert some data to ensure WAL activity
        conn.execute(
                "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at) VALUES (1, 'local', 0, 0)",
                [],
            ).unwrap();
    }

    // Re-open and run recovery
    {
        let conn = Connection::open(&db_path).unwrap();
        let conn = check_and_recover_wal_for_conn(conn, &db_path_str).unwrap();
        // Verify data is intact
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM panes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    // Cleanup
    let _ = fs::remove_file(&db_path);
    let _ = fs::remove_file(format!("{db_path_str}-wal"));
    let _ = fs::remove_file(format!("{db_path_str}-shm"));
}

// =========================================================================
// Migration System Tests
// =========================================================================

#[test]
fn user_version_set_on_fresh_db() {
    let conn = Connection::open_in_memory().unwrap();

    // Fresh DB should have user_version = 0
    let initial = get_user_version(&conn).unwrap();
    assert_eq!(initial, 0);

    // After init, should match SCHEMA_VERSION
    initialize_schema(&conn).unwrap();
    let after = get_user_version(&conn).unwrap();
    assert_eq!(after, SCHEMA_VERSION);
}

#[test]
fn user_version_and_schema_version_match() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let user_ver = get_user_version(&conn).unwrap();
    let schema_ver = get_schema_version(&conn).unwrap().unwrap();

    assert_eq!(user_ver, schema_ver);
    assert_eq!(user_ver, SCHEMA_VERSION);
}

#[test]
fn schema_version_audit_trail_recorded() {
    // ft-7tq4z: prior to the fix, fresh DBs took an early-return
    // branch that ran SCHEMA_SQL and recorded a single audit row
    // ("Initial schema", SCHEMA_VERSION). That branch was the
    // root cause of v24's policy_denied_audit table going missing
    // on fresh DBs. The fix routes fresh DBs through
    // run_v0_init_in_transaction → run_migrations(0) so EVERY
    // migration's `up_sql` runs. As a side effect the audit trail
    // now has one row per applied migration. This test pins the
    // new invariant: at least every migration version (>= 1) is
    // recorded with a non-null applied_at, the highest recorded
    // version is SCHEMA_VERSION, and the table is never empty.
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let mut stmt = conn
        .prepare("SELECT version, applied_at, description FROM schema_version")
        .unwrap();
    let rows: Vec<(i32, i64, String)> = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    assert!(
        !rows.is_empty(),
        "schema_version audit trail must not be empty"
    );
    for (version, applied_at, description) in &rows {
        assert!(
            *version >= 1 && *version <= SCHEMA_VERSION,
            "audit row version {version} out of range 1..={SCHEMA_VERSION}"
        );
        assert!(*applied_at > 0, "applied_at must be set for v{version}");
        assert!(
            !description.trim().is_empty(),
            "description must be set for v{version}"
        );
    }
    let max_recorded = rows.iter().map(|(v, _, _)| *v).max().unwrap();
    assert_eq!(
        max_recorded, SCHEMA_VERSION,
        "highest recorded version must equal SCHEMA_VERSION"
    );
}

#[test]
fn ft_meta_initialized_on_fresh_db() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let (schema_version, min_compatible, created_by, created_at): (i32, String, String, i64) = conn
        .query_row(
            "SELECT schema_version, min_compatible_ft, created_by_ft, created_at \
                 FROM ft_meta WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();

    assert_eq!(schema_version, SCHEMA_VERSION);
    assert_eq!(min_compatible, crate::VERSION);
    assert_eq!(created_by, crate::VERSION);
    assert!(created_at > 0, "created_at should be set");
}

#[test]
fn ft_version_parse_accepts_semver_core_with_optional_suffix() {
    assert_eq!(
        FtVersion::parse("1.2.3"),
        Some(FtVersion {
            major: 1,
            minor: 2,
            patch: 3
        })
    );
    assert_eq!(
        FtVersion::parse("1.2.3-alpha.1+build.7"),
        Some(FtVersion {
            major: 1,
            minor: 2,
            patch: 3
        })
    );
    assert_eq!(
        FtVersion::parse("4"),
        Some(FtVersion {
            major: 4,
            minor: 0,
            patch: 0
        })
    );
}

#[test]
fn ft_version_parse_rejects_extra_numeric_components() {
    assert!(FtVersion::parse("1.2.3.4").is_none());
    assert!(FtVersion::parse("1.2.3.4-alpha").is_none());
}

#[test]
fn ft_too_old_rejected_by_meta() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
        "UPDATE ft_meta SET min_compatible_ft = '99.0.0' WHERE id = 1",
        [],
    )
    .unwrap();

    let result = initialize_schema(&conn);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("requires FrankenTerm"),
        "Error should mention required ft version: {err}"
    );
}

#[test]
fn future_schema_version_rejected() {
    let conn = Connection::open_in_memory().unwrap();

    // Manually set user_version to a future version
    conn.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
        .unwrap();

    // Initialization should fail
    let result = initialize_schema(&conn);
    assert!(result.is_err());

    let err = result.unwrap_err();
    let err_str = err.to_string();
    assert!(
        err_str.contains("newer than supported"),
        "Error should mention version mismatch: {err_str}"
    );
}

#[test]
fn idempotent_init_preserves_version() {
    let conn = Connection::open_in_memory().unwrap();

    // Initialize
    initialize_schema(&conn).unwrap();
    let version1 = get_user_version(&conn).unwrap();
    let count_after_first: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
        .unwrap();

    // Initialize again (should be no-op).
    initialize_schema(&conn).unwrap();
    let version2 = get_user_version(&conn).unwrap();
    let count_after_second: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
        .unwrap();

    assert_eq!(version1, version2);
    assert_eq!(version1, SCHEMA_VERSION);

    // ft-7tq4z: the audit trail's row count is determined by the
    // number of migrations applied during the FIRST init (one row
    // per migration via run_migrations(0)). The second init must
    // be a true no-op — the count must NOT grow. Pin idempotency
    // by comparing snapshots, not by hard-coding a number that
    // changes every time MIGRATIONS gains a new entry.
    assert!(
        count_after_first > 0,
        "first init must record at least one migration"
    );
    assert_eq!(
        count_after_first, count_after_second,
        "re-running initialize_schema on an up-to-date DB must not add audit rows"
    );
}

#[test]
fn pending_migrations_empty_at_current_version() {
    let pending = pending_migrations(SCHEMA_VERSION);
    assert!(pending.is_empty());
}

#[test]
fn pending_migrations_includes_all_from_zero() {
    let pending = pending_migrations(0);
    assert_eq!(pending.len(), MIGRATIONS.len());
}

#[test]
fn migrations_are_sorted_by_version() {
    let mut prev_version = 0;
    for migration in MIGRATIONS {
        assert!(
            migration.version > prev_version,
            "Migration versions must be strictly increasing"
        );
        prev_version = migration.version;
    }
}

#[test]
fn migration_runner_simulated_upgrade() {
    // This test simulates what happens when we add a new migration
    let conn = Connection::open_in_memory().unwrap();

    // Create a minimal v1 schema without the new audit_actions column.
    conn.execute_batch(
        r"
            CREATE TABLE panes (
                pane_id INTEGER PRIMARY KEY,
                domain TEXT NOT NULL DEFAULT 'local',
                window_id INTEGER,
                tab_id INTEGER,
                title TEXT,
                cwd TEXT,
                tty_name TEXT,
                first_seen_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL,
                observed INTEGER NOT NULL DEFAULT 1,
                ignore_reason TEXT,
                last_decision_at INTEGER
            );

            CREATE TABLE audit_actions (
                id INTEGER PRIMARY KEY,
                ts INTEGER NOT NULL,
                actor_kind TEXT NOT NULL,
                actor_id TEXT,
                pane_id INTEGER REFERENCES panes(pane_id) ON DELETE SET NULL,
                domain TEXT,
                action_kind TEXT NOT NULL,
                policy_decision TEXT NOT NULL,
                decision_reason TEXT,
                rule_id TEXT,
                input_summary TEXT,
                verification_summary TEXT,
                result TEXT NOT NULL
            );

            CREATE TABLE workflow_step_logs (
                id INTEGER PRIMARY KEY,
                workflow_id TEXT NOT NULL,
                step_index INTEGER NOT NULL,
                step_name TEXT NOT NULL,
                result_type TEXT NOT NULL,
                result_data TEXT,
                started_at INTEGER NOT NULL,
                completed_at INTEGER NOT NULL,
                duration_ms INTEGER NOT NULL
            );

            CREATE TABLE events (
                id INTEGER PRIMARY KEY,
                pane_id INTEGER NOT NULL,
                rule_id TEXT NOT NULL,
                agent_type TEXT NOT NULL,
                event_type TEXT NOT NULL,
                severity TEXT NOT NULL,
                confidence REAL NOT NULL,
                extracted TEXT,
                matched_text TEXT,
                segment_id INTEGER,
                detected_at INTEGER NOT NULL,
                handled_at INTEGER,
                handled_by_workflow_id TEXT,
                handled_status TEXT,
                dedupe_key TEXT
            );

            CREATE TABLE approval_tokens (
                id INTEGER PRIMARY KEY,
                code_hash TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                used_at INTEGER,
                workspace_id TEXT NOT NULL,
                action_kind TEXT NOT NULL,
                pane_id INTEGER,
                action_fingerprint TEXT NOT NULL
            );
            ",
    )
    .unwrap();
    set_user_version(&conn, 0).unwrap();

    // Tables should exist but version should be 0
    assert!(!needs_initialization(&conn).unwrap());
    assert_eq!(get_user_version(&conn).unwrap(), 0);

    // Run initialization (should apply migrations)
    initialize_schema(&conn).unwrap();

    // Should now be at current version
    assert_eq!(get_user_version(&conn).unwrap(), SCHEMA_VERSION);
    assert_eq!(get_schema_version(&conn).unwrap(), Some(SCHEMA_VERSION));

    for (table, column) in [
        ("audit_actions", "decision_context"),
        ("audit_actions", "correlation_id"),
        ("panes", "pane_uuid"),
        ("workflow_step_logs", "audit_action_id"),
        ("workflow_step_logs", "step_id"),
        ("workflow_step_logs", "step_kind"),
        ("workflow_step_logs", "policy_summary"),
        ("workflow_step_logs", "verification_refs"),
        ("workflow_step_logs", "error_code"),
        ("events", "triage_state"),
        ("events", "triage_updated_at"),
        ("events", "triage_updated_by"),
        ("approval_tokens", "plan_hash"),
        ("approval_tokens", "plan_version"),
        ("approval_tokens", "risk_summary"),
    ] {
        assert!(
            table_has_column(&conn, table, column).unwrap(),
            "{table}.{column} should be repaired before v0 DB is marked current"
        );
    }

    let migration_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))
        .unwrap();
    assert!(
        usize::try_from(migration_rows).is_ok_and(|rows| rows >= MIGRATIONS.len()),
        "v0 partial repair should replay versioned migrations, not stamp a single current row"
    );
}

#[test]
fn migration_runner_sparse_v0_database_initializes() {
    let conn = Connection::open_in_memory().unwrap();

    conn.execute_batch(
        r"
            CREATE TABLE panes (
                pane_id INTEGER PRIMARY KEY,
                domain TEXT NOT NULL DEFAULT 'local',
                window_id INTEGER,
                tab_id INTEGER,
                title TEXT,
                cwd TEXT,
                tty_name TEXT,
                first_seen_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL,
                observed INTEGER NOT NULL DEFAULT 1,
                ignore_reason TEXT,
                last_decision_at INTEGER
            );
            ",
    )
    .unwrap();
    set_user_version(&conn, 0).unwrap();

    assert!(!needs_initialization(&conn).unwrap());
    initialize_schema(&conn).unwrap();

    assert_eq!(get_user_version(&conn).unwrap(), SCHEMA_VERSION);
    assert_eq!(get_schema_version(&conn).unwrap(), Some(SCHEMA_VERSION));

    for (table, column) in [
        ("audit_actions", "correlation_id"),
        ("events", "triage_state"),
        ("workflow_step_logs", "audit_action_id"),
    ] {
        assert!(
            table_has_column(&conn, table, column).unwrap(),
            "{table}.{column} should exist after sparse v0 initialization"
        );
    }
}

#[test]
fn fresh_db_init_creates_policy_denied_audit_via_v24_migration() {
    // ft-7tq4z regression fence. Before the fix, a fresh DB (no `panes`
    // table) took the early-return branch in `initialize_schema` that
    // ran `SCHEMA_SQL` and stamped `user_version = SCHEMA_VERSION`
    // directly, skipping `run_migrations(0)`. SCHEMA_SQL was last
    // regenerated before v24, so the `policy_denied_audit` table
    // (added via migration v24) silently never landed on fresh DBs
    // even though `user_version` claimed they were at HEAD.
    //
    // This test pins the fix: open a brand-new on-disk DB,
    // initialize_schema, then assert that BOTH conditions hold —
    // (i) user_version is at SCHEMA_VERSION, (ii) the v24
    // policy_denied_audit table exists with its documented column
    // shape. Either condition failing on its own is the v24-drift
    // bug.
    let db_path = std::env::temp_dir().join(format!(
        "frankenterm-policy-denied-audit-v24-{}-{}.sqlite3",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before Unix epoch")
            .as_nanos()
    ));
    let config = crate::storage_backend_trait::OpenConfig {
        wal_mode: false,
        ..crate::storage_backend_trait::OpenConfig::default()
    };
    let backend =
        RusqliteBackend::open_path(&db_path, &config).expect("open fresh policy_denied_audit DB");
    let conn = backend
        .into_connection()
        .expect("reclaim policy test connection");
    initialize_schema(&conn).unwrap();

    // Invariant 1: the version stamp matches the constant.
    assert_eq!(
        get_user_version(&conn).unwrap(),
        SCHEMA_VERSION,
        "fresh-DB init must end at SCHEMA_VERSION"
    );

    // Invariant 2: the v24 table exists.
    assert!(
        table_exists(&conn, "policy_denied_audit").unwrap(),
        "policy_denied_audit table must exist on a fresh DB at SCHEMA_VERSION"
    );

    // Invariant 3: the v24 table has the columns
    // PolicyDeniedAuditRecord serializes into. If a future migration
    // alters the table without updating SCHEMA_SQL, this catches the
    // column-shape drift in the same place as the table-existence
    // drift.
    for column in [
        "id",
        "ts_ms",
        "agent_id",
        "tool_name",
        "intent_hash",
        "reason",
        "reason_code",
        "rule_id",
        "decision",
    ] {
        assert!(
            table_has_column(&conn, "policy_denied_audit", column).unwrap(),
            "policy_denied_audit must expose column {column} on a fresh DB"
        );
    }

    // Invariant 4: a write through the documented blocking sync path
    // actually lands a row. This is the surface ft-cro2u's audit-persist
    // test exercises in production; if migrations didn't run on the
    // fresh path, the INSERT would fail with "no such table" and the
    // best-effort persist would warn-log + drop the audit silently.
    let record = PolicyDeniedAuditRecord {
        id: 0,
        ts_ms: 1_700_000_000_000,
        agent_id: None,
        tool_name: "wa.test".to_string(),
        intent_hash: None,
        reason: "test reason".to_string(),
        reason_code: PolicyDeniedAuditRecord::REASON_CODE_DENIED.to_string(),
        rule_id: None,
        decision: PolicyDeniedAuditRecord::DECISION_DENIED.to_string(),
    };
    drop(conn);
    let row_id = record_policy_denial_audit_blocking(&db_path, &record)
        .expect("policy_denied_audit insert must succeed on a fresh DB");
    assert!(row_id > 0);

    let read_backend =
        RusqliteBackend::open_path(&db_path, &config).expect("reopen policy_denied_audit DB");
    let read_conn = read_backend
        .into_connection()
        .expect("reclaim policy read connection");
    let matching_rows: i64 = read_conn
        .query_row(
            "SELECT COUNT(*)
             FROM policy_denied_audit
             WHERE id = ?1
               AND tool_name = ?2
               AND reason_code = ?3
               AND decision = ?4",
            rusqlite::params![
                row_id,
                &record.tool_name,
                &record.reason_code,
                &record.decision,
            ],
            |row| row.get(0),
        )
        .expect("query inserted policy_denied_audit row");
    assert_eq!(matching_rows, 1);
}

/// Full-fidelity round-trip for the policy-denial audit persistence path.
///
/// `fresh_db_init_creates_policy_denied_audit_via_v24_migration` (above) only
/// checks a denied record with all-None optionals lands a countable row by four
/// columns. This pins the rest of the persistence contract that the MCP gate
/// helpers (`persist_mcp_policy_denial`) and operator queries depend on:
///   - every column round-trips with EXACT values (id populated, ts_ms, reason),
///   - the three optional columns (agent_id, intent_hash, rule_id) persist their
///     Some(..) values rather than collapsing to NULL,
///   - the require_approval and require_approval_unsupported decision/reason_code
///     pairs persist as DISTINCT rows (operators must be able to separate a
///     dead-end unsupported-approval denial from a normal one).
#[test]
fn policy_denied_audit_roundtrips_all_fields_and_variants() {
    let db_path = std::env::temp_dir().join(format!(
        "frankenterm-policy-denied-audit-roundtrip-{}-{}.sqlite3",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before Unix epoch")
            .as_nanos()
    ));
    let config = crate::storage_backend_trait::OpenConfig {
        wal_mode: false,
        ..crate::storage_backend_trait::OpenConfig::default()
    };
    {
        let backend = RusqliteBackend::open_path(&db_path, &config)
            .expect("open fresh policy_denied_audit DB");
        let conn = backend
            .into_connection()
            .expect("reclaim policy test connection");
        initialize_schema(&conn).unwrap();
    }

    // Record with every optional field populated and the require_approval
    // decision/reason_code pair.
    let approval = PolicyDeniedAuditRecord {
        id: 0,
        ts_ms: 1_700_000_123_456,
        agent_id: Some("agent-42".to_string()),
        tool_name: "wa.tx_run".to_string(),
        intent_hash: Some("deadbeefcafef00d".to_string()),
        reason: "human approval required before mutating tx".to_string(),
        reason_code: PolicyDeniedAuditRecord::REASON_CODE_REQUIRE_APPROVAL.to_string(),
        rule_id: Some("policy.tx.require_approval".to_string()),
        decision: PolicyDeniedAuditRecord::DECISION_REQUIRE_APPROVAL.to_string(),
    };
    let approval_id = record_policy_denial_audit_blocking(&db_path, &approval)
        .expect("require_approval audit insert must succeed");
    assert!(approval_id > 0, "insert must populate an autoincrement id");

    // A second row using the unsupported-approval variant must persist as its
    // own distinct decision/reason_code, not collapse into the row above.
    let unsupported = PolicyDeniedAuditRecord {
        id: 0,
        ts_ms: 1_700_000_222_222,
        agent_id: None,
        tool_name: "wa.fleet_scale".to_string(),
        intent_hash: None,
        reason: "tool surface has no allow-once approval flow".to_string(),
        reason_code: PolicyDeniedAuditRecord::REASON_CODE_REQUIRE_APPROVAL_UNSUPPORTED.to_string(),
        rule_id: None,
        decision: PolicyDeniedAuditRecord::DECISION_REQUIRE_APPROVAL_UNSUPPORTED.to_string(),
    };
    let unsupported_id = record_policy_denial_audit_blocking(&db_path, &unsupported)
        .expect("require_approval_unsupported audit insert must succeed");
    assert_ne!(
        approval_id, unsupported_id,
        "each denial must occupy its own row"
    );

    let read_backend =
        RusqliteBackend::open_path(&db_path, &config).expect("reopen policy_denied_audit DB");
    let read_conn = read_backend
        .into_connection()
        .expect("reclaim policy read connection");

    // Read the require_approval row back column-for-column and assert exact
    // equality against what we wrote (with the id the insert returned).
    let got = read_conn
        .query_row(
            "SELECT id, ts_ms, agent_id, tool_name, intent_hash, reason, reason_code, rule_id, decision
             FROM policy_denied_audit WHERE id = ?1",
            rusqlite::params![approval_id],
            |row| {
                Ok(PolicyDeniedAuditRecord {
                    id: row.get(0)?,
                    ts_ms: row.get(1)?,
                    agent_id: row.get(2)?,
                    tool_name: row.get(3)?,
                    intent_hash: row.get(4)?,
                    reason: row.get(5)?,
                    reason_code: row.get(6)?,
                    rule_id: row.get(7)?,
                    decision: row.get(8)?,
                })
            },
        )
        .expect("read inserted require_approval row");
    let expected = PolicyDeniedAuditRecord {
        id: approval_id,
        ..approval
    };
    assert_eq!(
        got, expected,
        "every column (including the Some(..) optionals) must round-trip exactly"
    );

    // The two decision variants must be distinguishable in the table.
    let approval_rows: i64 = read_conn
        .query_row(
            "SELECT COUNT(*) FROM policy_denied_audit WHERE decision = ?1",
            rusqlite::params![PolicyDeniedAuditRecord::DECISION_REQUIRE_APPROVAL],
            |row| row.get(0),
        )
        .unwrap();
    let unsupported_rows: i64 = read_conn
        .query_row(
            "SELECT COUNT(*) FROM policy_denied_audit WHERE decision = ?1",
            rusqlite::params![PolicyDeniedAuditRecord::DECISION_REQUIRE_APPROVAL_UNSUPPORTED],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        approval_rows, 1,
        "require_approval row must be queryable on its own"
    );
    assert_eq!(
        unsupported_rows, 1,
        "require_approval_unsupported row must be queryable as a distinct class"
    );
}

#[test]
fn each_migration_step_can_be_reapplied_without_panicking() {
    // A fresh DB is SCHEMA_SQL + run_migrations(0): every migration step is
    // applied ON TOP of the full head schema, so re-application on
    // already-applied state is a load-bearing property of fresh-DB init —
    // an unguarded ADD COLUMN here kills startup with "duplicate column
    // name" (the v29 regression class, c24ce119c). Exercise the property
    // directly against the head schema, twice per step to cover both
    // fresh-head coexistence and replay-after-apply; v33's real down/up path is
    // covered separately above.
    for migration in MIGRATIONS.iter().skip(1) {
        let conn = Connection::open_in_memory().unwrap();
        // Build the head DDL directly, then replay prerequisites in order.
        // Calling `initialize_schema` here would run the complete migration
        // plan before the per-step assertion and turn any fresh-init
        // regression into an unhelpful generic setup failure. Later authority
        // migrations (notably v44) deliberately depend on earlier versioned
        // objects that are excluded from the base schema body.
        let (pragma_preamble, schema_body) = split_schema_sql_pragmas();
        conn.execute_batch(&pragma_preamble)
            .expect("apply schema PRAGMA preamble");
        conn.execute_batch(&schema_body)
            .expect("apply head schema body");

        for prerequisite in MIGRATIONS
            .iter()
            .skip(1)
            .take_while(|prerequisite| prerequisite.version < migration.version)
        {
            let prerequisite_step = MigrationStep {
                migration_version: prerequisite.version,
                resulting_version: prerequisite.version,
                description: prerequisite.description,
                direction: MigrationDirection::Up,
            };
            apply_migration_step(&conn, &prerequisite_step).unwrap_or_else(|err| {
                panic!(
                    "prerequisite v{} for v{} failed on head schema: {err}",
                    prerequisite.version, migration.version
                )
            });
        }

        let step = MigrationStep {
            migration_version: migration.version,
            resulting_version: migration.version,
            description: migration.description,
            direction: MigrationDirection::Up,
        };

        apply_migration_step(&conn, &step).unwrap_or_else(|err| {
            panic!(
                "apply on head schema failed for v{}: {err}",
                migration.version
            )
        });
        assert_eq!(get_user_version(&conn).unwrap(), migration.version);

        apply_migration_step(&conn, &step)
            .unwrap_or_else(|err| panic!("replay apply failed for v{}: {err}", migration.version));
        assert_eq!(get_user_version(&conn).unwrap(), migration.version);
    }
}

#[test]
fn v1_schema_includes_agent_sessions() {
    // Verify the v1 schema includes agent_sessions table
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='agent_sessions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "agent_sessions table should exist in v1 schema");
}

// =========================================================================
// Basic Insert/Query Tests (validates schema correctness)
// =========================================================================

#[test]
#[allow(clippy::cast_possible_wrap)]
fn can_insert_and_query_pane() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![42i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let (pane_id, domain): (i64, String) = conn
        .query_row(
            "SELECT pane_id, domain FROM panes WHERE pane_id = ?1",
            [42i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();

    assert_eq!(pane_id, 42);
    assert_eq!(domain, "local");
}

#[test]
fn query_pane_rejects_invalid_observed_flag() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            42i64,
            "local",
            1_700_000_000_000i64,
            1_700_000_000_000i64,
            2i64
        ],
    )
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let err = query_pane_backend(&backend, 42).expect_err("invalid observed flag");
    let message = err.to_string();
    assert!(message.contains("panes.observed"), "{message}");
    assert!(message.contains("must be 0 or 1"), "{message}");
}

#[test]
fn can_insert_segment_with_unique_constraint() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane first (foreign key)
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert segment
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, "hello", 5, now_ms],
        ).unwrap();

    // Duplicate should fail
    let result = conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, "world", 5, now_ms],
        );
    assert!(result.is_err(), "Duplicate (pane_id, seq) should fail");
}

#[test]
fn fts_trigger_syncs_on_insert() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert segment
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, "hello world test", 16, now_ms],
        ).unwrap();

    // Search via FTS
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM output_segments_fts WHERE output_segments_fts MATCH 'world'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "FTS should find the inserted content");
}

#[test]
fn fts_search_returns_snippet_and_highlight() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let content = "hello world from wezterm";
    let content_len = i64::try_from(content.len()).unwrap();
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, content, content_len, now_ms],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let results = search_fts_with_snippets_backend(&backend, "world", &SearchOptions::default())
        .expect("search should succeed");
    assert_eq!(results.len(), 1);

    let snippet = results[0].snippet.as_deref().expect("snippet");
    assert!(snippet.contains(">>>world<<<"));

    let highlight = results[0].highlight.as_deref().expect("highlight");
    assert!(highlight.contains(">>>world<<<"));
}

#[test]
fn fts_search_scopes_by_pane_and_limit() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    for pane_id in [1i64, 2i64] {
        conn.execute(
                "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![pane_id, "local", now_ms, now_ms, 1],
            )
            .unwrap();
    }

    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, "needle alpha", 12i64, now_ms],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![2i64, 0i64, "needle beta", 11i64, now_ms + 1000],
        )
        .unwrap();

    let options = SearchOptions {
        pane_id: Some(2),
        limit: Some(1),
        ..Default::default()
    };

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let results = search_fts_with_snippets_backend(&backend, "needle", &options)
        .expect("search should succeed");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].segment.pane_id, 2);
}

#[test]
fn fts_search_invalid_query_is_structured_error() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let err =
        search_fts_with_snippets_backend(&backend, "\"unterminated", &SearchOptions::default())
            .expect_err("expected invalid query error");

    match err {
        crate::Error::Storage(StorageError::FtsQueryError(msg)) => {
            assert!(msg.contains("Invalid FTS5 query syntax"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn fts_lint_detects_empty_query() {
    let lints = lint_fts_query("   ");
    assert!(
        lints.iter().any(|lint| lint.code == "empty_query"),
        "expected empty_query lint"
    );
    assert!(
        lints
            .iter()
            .any(|lint| lint.severity == SearchLintSeverity::Error),
        "expected error severity for empty query"
    );
}

#[test]
fn fts_lint_detects_unbalanced_quotes() {
    let lints = lint_fts_query("\"unterminated");
    assert!(
        lints.iter().any(|lint| lint.code == "unbalanced_quotes"),
        "expected unbalanced_quotes lint"
    );
}

#[test]
fn fts_lint_detects_operator_misuse() {
    let lints = lint_fts_query("AND error OR");
    assert!(
        lints.iter().any(|lint| lint.code == "leading_operator"),
        "expected leading_operator lint"
    );
    assert!(
        lints.iter().any(|lint| lint.code == "trailing_operator"),
        "expected trailing_operator lint"
    );
}

#[test]
fn fts_lint_warns_on_bad_wildcard_position() {
    let lints = lint_fts_query("err*or");
    assert!(
        lints.iter().any(|lint| lint.code == "wildcard_position"),
        "expected wildcard_position lint"
    );
}

#[test]
fn fts_lint_allows_quoted_phrase() {
    let lints = lint_fts_query("\"error code\"");
    assert!(
        lints
            .iter()
            .all(|lint| lint.severity != SearchLintSeverity::Error),
        "expected no error lints for quoted phrase"
    );
}

#[test]
fn fts_lint_allows_operator_query() {
    let lints = lint_fts_query("error OR warning");
    assert!(
        lints
            .iter()
            .all(|lint| lint.severity != SearchLintSeverity::Error),
        "expected no error lints for operator query"
    );
}

#[test]
fn fts_search_order_is_deterministic_on_ties() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let content = "tie breaker needle";
    let content_len = i64::try_from(content.len()).unwrap();
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, content, content_len, now_ms],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 1i64, content, content_len, now_ms + 1000],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let results = search_fts_with_snippets_backend(&backend, "needle", &SearchOptions::default())
        .expect("search should succeed");
    assert_eq!(results.len(), 2);
    assert!(results[0].segment.captured_at <= results[1].segment.captured_at);
}

#[test]
fn can_insert_event_and_mark_handled() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert unhandled event
    conn.execute(
            "INSERT INTO events (id, pane_id, rule_id, agent_type, event_type, severity, confidence, detected_at)
             SELECT max_event_id + 1, ?1, ?2, ?3, ?4, ?5, ?6, ?7
             FROM event_retention_state WHERE singleton = 1",
            params![1i64, "codex.usage_limit", "codex", "usage", "warning", 0.95, now_ms],
        ).unwrap();

    // Query unhandled
    let unhandled_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE handled_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unhandled_count, 1);

    // Mark as handled
    conn.execute(
        "UPDATE events SET handled_at = ?1, handled_status = ?2 WHERE id = 1",
        params![now_ms + 1000, "completed"],
    )
    .unwrap();

    // Query unhandled again
    let unhandled_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE handled_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unhandled_count, 0);
}

#[test]
fn can_insert_workflow_execution() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert workflow execution
    conn.execute(
            "INSERT INTO workflow_executions (id, workflow_name, pane_id, current_step, status, started_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params!["wf-001", "handle_compaction", 1i64, 0, "running", now_ms, now_ms],
        ).unwrap();

    // Query
    let (name, status): (String, String) = conn
        .query_row(
            "SELECT workflow_name, status FROM workflow_executions WHERE id = ?1",
            ["wf-001"],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();

    assert_eq!(name, "handle_compaction");
    assert_eq!(status, "running");
}

// =========================================================================
// Data Structure Serialization Tests
// =========================================================================

#[test]
fn segment_serializes() {
    let segment = Segment {
        id: 1,
        pane_id: 42,
        seq: 100,
        content: "Hello, world!".to_string(),
        content_len: 13,
        content_hash: Some("abc123".to_string()),
        captured_at: 1_234_567_890,
    };

    let json = serde_json::to_string(&segment).unwrap();
    assert!(json.contains("Hello, world!"));
    assert!(json.contains("content_len"));
}

#[test]
fn pane_record_serializes() {
    let pane = PaneRecord {
        pane_id: 1,
        pane_uuid: None,
        domain: "local".to_string(),
        window_id: Some(0),
        tab_id: Some(0),
        title: Some("bash".to_string()),
        cwd: Some("/home/user".to_string()),
        tty_name: None,
        first_seen_at: 1_700_000_000_000,
        last_seen_at: 1_700_000_001_000,
        observed: true,
        ignore_reason: None,
        last_decision_at: None,
    };

    let json = serde_json::to_string(&pane).unwrap();
    assert!(json.contains("local"));
    assert!(json.contains("bash"));
}

#[test]
fn stored_event_serializes() {
    let event = StoredEvent {
        id: 1,
        pane_id: 42,
        rule_id: "codex.usage_limit".to_string(),
        agent_type: "codex".to_string(),
        event_type: "usage".to_string(),
        severity: "warning".to_string(),
        confidence: 0.95,
        extracted: Some(serde_json::json!({"limit": 100})),
        matched_text: Some("Usage limit reached".to_string()),
        segment_id: Some(123),
        detected_at: 1_700_000_000_000,
        dedupe_key: None,
        handled_at: None,
        handled_by_workflow_id: None,
        handled_status: None,
    };

    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("codex.usage_limit"));
    assert!(json.contains("0.95"));
}

#[test]
fn workflow_record_serializes() {
    let workflow = WorkflowRecord {
        id: "wf-001".to_string(),
        workflow_name: "handle_compaction".to_string(),
        pane_id: 42,
        trigger_event_id: Some(1),
        current_step: 2,
        status: "running".to_string(),
        wait_condition: None,
        context: Some(serde_json::json!({"retry_count": 0})),
        result: None,
        error: None,
        started_at: 1_700_000_000_000,
        updated_at: 1_700_000_001_000,
        completed_at: None,
    };

    let json = serde_json::to_string(&workflow).unwrap();
    assert!(json.contains("handle_compaction"));
    assert!(json.contains("wf-001"));
}

// =========================================================================
// wa-4vx.3.8: Audit Actions Tests
// =========================================================================

#[test]
fn audit_action_record_serializes() {
    let action = AuditActionRecord {
        id: 1,
        ts: 1_700_000_000_000,
        actor_kind: "human".to_string(),
        actor_id: Some("user-1".to_string()),
        correlation_id: None,
        pane_id: Some(42),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("ok".to_string()),
        rule_id: Some("policy.allow".to_string()),
        input_summary: Some("echo hi".to_string()),
        verification_summary: Some("prompt_active".to_string()),
        decision_context: Some(typed_decision_context_json(
            crate::policy::ActionKind::SendText,
            crate::policy::ActorKind::Human,
            crate::policy::PolicySurface::Mux,
        )),
        result: "success".to_string(),
    };

    let json = serde_json::to_string(&action).unwrap();
    assert!(json.contains("send_text"));
    assert!(json.contains("policy_decision"));
    assert!(json.contains("decision_context"));
}

#[test]
fn audit_action_redacts_sensitive_fields() {
    let secret = "sk-abc123456789012345678901234567890123456789012345678901";
    let mut action = AuditActionRecord {
        id: 0,
        ts: 1_700_000_000_000,
        actor_kind: "robot".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some(
            "token sk-abc123456789012345678901234567890123456789012345678901".to_string(),
        ),
        rule_id: None,
        input_summary: Some(
            "API key sk-abc123456789012345678901234567890123456789012345678901".to_string(),
        ),
        verification_summary: Some("checked prompt".to_string()),
        decision_context: Some(typed_sensitive_decision_context_json(
            crate::policy::ActionKind::SendText,
            crate::policy::ActorKind::Robot,
            crate::policy::PolicySurface::Mux,
            secret,
        )),
        result: "success".to_string(),
    };

    let redactor = Redactor::new();
    action.redact_fields(&redactor);

    let reason = action.decision_reason.unwrap();
    let input = action.input_summary.unwrap();
    let context = action.decision_context.unwrap();

    assert!(reason.contains("[REDACTED]"));
    assert!(input.contains("[REDACTED]"));
    assert!(context.contains("[REDACTED]"));
    assert!(!reason.contains("sk-abc"));
    assert!(!input.contains("sk-abc"));
    assert!(!context.contains("sk-abc"));
}

#[test]
fn audit_stream_record_redacts_sensitive_fields() {
    let secret = "sk-abc123456789012345678901234567890";
    let action = AuditActionRecord {
        id: 42,
        ts: 1_700_000_000_123,
        actor_kind: "robot".to_string(),
        actor_id: Some("cli".to_string()),
        correlation_id: None,
        pane_id: Some(2),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("token sk-abc123456789012345678901234567890".to_string()),
        rule_id: None,
        input_summary: Some("API key sk-abc123456789012345678901234567890".to_string()),
        verification_summary: Some("prompt ok".to_string()),
        decision_context: Some(typed_sensitive_decision_context_json(
            crate::policy::ActionKind::SendText,
            crate::policy::ActorKind::Robot,
            crate::policy::PolicySurface::Mux,
            secret,
        )),
        result: "success".to_string(),
    };

    let redactor = Redactor::new();
    let record = AuditStreamRecord::from_action(action, &redactor);

    let reason = record.decision_reason.unwrap();
    let input = record.input_summary.unwrap();
    let context = record.decision_context.unwrap();

    assert!(reason.contains("[REDACTED]"));
    assert!(input.contains("[REDACTED]"));
    assert!(context.contains("[REDACTED]"));
    assert!(!reason.contains("sk-abc"));
    assert!(!input.contains("sk-abc"));
    assert!(!context.contains("sk-abc"));
}

#[test]
fn can_insert_and_query_audit_actions() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let action = AuditActionRecord {
        id: 0,
        ts: now_ms,
        actor_kind: "human".to_string(),
        actor_id: Some("cli".to_string()),
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("ok".to_string()),
        rule_id: None,
        input_summary: Some("echo hi".to_string()),
        verification_summary: Some("prompt".to_string()),
        decision_context: None,
        result: "success".to_string(),
    };

    let id = record_audit_action_for_conn(&mut conn, &action).unwrap();
    assert!(id > 0);

    let query = AuditQuery {
        pane_id: Some(1),
        actor_kind: Some("human".to_string()),
        action_kind: Some("send_text".to_string()),
        ..Default::default()
    };
    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let rows = query_audit_actions_backend(&backend, &query).unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actor_kind, "human");
    assert_eq!(rows[0].action_kind, "send_text");
    assert_eq!(rows[0].policy_decision, "allow");
}

#[test]
fn audit_target_identity_survives_missing_observation_and_pane_deletion() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();
    let mut action = make_send_audit_record_with_secret("benign");
    action.pane_id = Some(0);
    action.action_kind = "read_output".to_string();
    action.policy_decision = "deny".to_string();
    action.result = "denied".to_string();
    let unobserved_id = record_audit_action_for_conn(&mut conn, &action).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM panes", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    let identity: (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT pane_id, target_pane_id FROM audit_actions WHERE id = ?1",
            [unobserved_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(identity, (None, Some(0)));

    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
                  VALUES (7, 'local', 1, 1, 1)",
        [],
    )
    .unwrap();
    action.pane_id = Some(7);
    let observed_id = record_audit_action_for_conn(&mut conn, &action).unwrap();
    let identity: (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT pane_id, target_pane_id FROM audit_actions WHERE id = ?1",
            [observed_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(identity, (Some(7), Some(7)));
    conn.execute("DELETE FROM panes WHERE pane_id = 7", [])
        .unwrap();
    let identity: (Option<i64>, Option<i64>) = conn
        .query_row(
            "SELECT pane_id, target_pane_id FROM audit_actions WHERE id = ?1",
            [observed_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(identity, (None, Some(7)));
    assert!(
        conn.execute(
            "UPDATE audit_actions SET target_pane_id = 99 WHERE id = ?1",
            [observed_id]
        )
        .is_err()
    );

    let backend = RusqliteBackend::new(conn).unwrap();
    for pane_id in [0, 7, 99] {
        let expected_count = usize::from(pane_id != 99);
        let rows = query_audit_actions_backend(
            &backend,
            &AuditQuery {
                pane_id: Some(pane_id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rows.len(), expected_count);
        for row in rows {
            assert_eq!(row.pane_id, Some(pane_id));
            assert_eq!(row.policy_decision, "deny");
            assert_eq!(row.result, "denied");
        }
        let page = query_audit_actions_stream_backend(
            &backend,
            &AuditStreamQuery {
                pane_id: Some(pane_id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(page.records.len(), expected_count);
        assert!(page.records.iter().all(|row| row.pane_id == Some(pane_id)));
        let history = query_action_history_backend(
            &backend,
            &ActionHistoryQuery {
                pane_id: Some(pane_id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(history.len(), expected_count);
        assert!(history.iter().all(|row| row.pane_id == Some(pane_id)));
    }
}

#[test]
fn action_history_includes_undo_metadata() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let action = AuditActionRecord {
        id: 0,
        ts: now_ms,
        actor_kind: "human".to_string(),
        actor_id: Some("cli".to_string()),
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("ok".to_string()),
        rule_id: None,
        input_summary: Some("echo hi".to_string()),
        verification_summary: Some("prompt".to_string()),
        decision_context: None,
        result: "success".to_string(),
    };

    let action_id = record_audit_action_for_conn(&mut conn, &action).unwrap();

    let undo = ActionUndoRecord {
        audit_action_id: action_id,
        undoable: true,
        undo_strategy: "manual".to_string(),
        undo_hint: Some("run undo manually".to_string()),
        undo_payload: Some(r#"{"command":"undo"}"#.to_string()),
        undone_at: None,
        undone_by: None,
    };
    with_test_storage_backend(&mut conn, |backend| {
        upsert_action_undo_backend(backend, &undo)
    })
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let rows = query_action_history_backend(&backend, &ActionHistoryQuery::default()).unwrap();
    assert!(!rows.is_empty());

    let row = &rows[0];
    assert_eq!(row.id, action_id);
    assert_eq!(row.action_kind, "send_text");
    assert_eq!(row.undoable, Some(true));
    assert_eq!(row.undo_strategy.as_deref(), Some("manual"));
    assert_eq!(row.undo_hint.as_deref(), Some("run undo manually"));
    assert!(row.workflow_id.is_none());
    assert!(row.step_name.is_none());
}

#[test]
fn action_undo_index_exists_after_init() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_action_undo_undoable'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(count, 1, "idx_action_undo_undoable index should exist");
}

#[test]
fn action_history_orders_by_ts_and_id() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let base = AuditActionRecord {
        id: 0,
        ts: 1_000,
        actor_kind: "human".to_string(),
        actor_id: Some("cli".to_string()),
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("first".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };

    let id1 = record_audit_action_for_conn(&mut conn, &base).unwrap();
    let id2 = record_audit_action_for_conn(
        &mut conn,
        &AuditActionRecord {
            ts: 2_000,
            input_summary: Some("second".to_string()),
            ..base.clone()
        },
    )
    .unwrap();
    let id3 = record_audit_action_for_conn(
        &mut conn,
        &AuditActionRecord {
            ts: 2_000,
            input_summary: Some("third".to_string()),
            ..base
        },
    )
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let rows = query_action_history_backend(
        &backend,
        &ActionHistoryQuery {
            limit: Some(10),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].id, id3);
    assert_eq!(rows[1].id, id2);
    assert_eq!(rows[2].id, id1);
}

#[test]
fn action_history_filters_undoable() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let base = AuditActionRecord {
        id: 0,
        ts: 1_000,
        actor_kind: "human".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("first".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };

    let undoable_id = record_audit_action_for_conn(&mut conn, &base).unwrap();
    let non_undoable_id = record_audit_action_for_conn(
        &mut conn,
        &AuditActionRecord {
            ts: 2_000,
            input_summary: Some("second".to_string()),
            ..base
        },
    )
    .unwrap();

    with_test_storage_backend(&mut conn, |backend| {
        upsert_action_undo_backend(
            backend,
            &ActionUndoRecord {
                audit_action_id: undoable_id,
                undoable: true,
                undo_strategy: "manual".to_string(),
                undo_hint: None,
                undo_payload: None,
                undone_at: None,
                undone_by: None,
            },
        )
    })
    .unwrap();
    with_test_storage_backend(&mut conn, |backend| {
        upsert_action_undo_backend(
            backend,
            &ActionUndoRecord {
                audit_action_id: non_undoable_id,
                undoable: false,
                undo_strategy: "none".to_string(),
                undo_hint: None,
                undo_payload: None,
                undone_at: None,
                undone_by: None,
            },
        )
    })
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let undoable = query_action_history_backend(
        &backend,
        &ActionHistoryQuery {
            undoable: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(undoable.len(), 1);
    assert_eq!(undoable[0].id, undoable_id);

    let non_undoable = query_action_history_backend(
        &backend,
        &ActionHistoryQuery {
            undoable: Some(false),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(non_undoable.iter().any(|row| row.id == non_undoable_id));
}

#[test]
fn action_history_includes_workflow_step_info() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let action = AuditActionRecord {
        id: 0,
        ts: now_ms,
        actor_kind: "workflow".to_string(),
        actor_id: Some("wf-1".to_string()),
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "workflow_step".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("step".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };
    let action_id = record_audit_action_for_conn(&mut conn, &action).unwrap();

    conn.execute(
            "INSERT INTO workflow_executions (id, workflow_name, pane_id, current_step, status, started_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params!["wf-1", "test", 1i64, 0i64, "running", now_ms, now_ms],
        )
        .unwrap();

    conn.execute(
            "INSERT INTO workflow_step_logs (workflow_id, audit_action_id, step_index, step_name, result_type, started_at, completed_at, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params!["wf-1", action_id, 0i64, "step-0", "done", now_ms, now_ms, 0i64],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let rows = query_action_history_backend(&backend, &ActionHistoryQuery::default()).unwrap();
    let row = rows.iter().find(|row| row.id == action_id).unwrap();
    assert_eq!(row.workflow_id.as_deref(), Some("wf-1"));
    assert_eq!(row.step_name.as_deref(), Some("step-0"));
}

#[test]
fn action_undo_redaction_applied() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let action = AuditActionRecord {
        id: 0,
        ts: now_ms,
        actor_kind: "human".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("hi".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };
    let action_id = record_audit_action_for_conn(&mut conn, &action).unwrap();

    let secret = "sk-abc123456789012345678901234567890123456789012345678901";
    let mut undo = ActionUndoRecord {
        audit_action_id: action_id,
        undoable: true,
        undo_strategy: "manual".to_string(),
        undo_hint: Some(format!("token {secret}")),
        undo_payload: Some(format!(r#"{{"token":"{secret}"}}"#)),
        undone_at: None,
        undone_by: None,
    };
    let redactor = Redactor::new();
    undo.redact_fields(&redactor);
    with_test_storage_backend(&mut conn, |backend| {
        upsert_action_undo_backend(backend, &undo)
    })
    .unwrap();

    let (hint, payload): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT undo_hint, undo_payload FROM action_undo WHERE audit_action_id = ?1",
            params![action_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();

    let hint = hint.expect("undo_hint missing");
    let payload = payload.expect("undo_payload missing");
    assert!(hint.contains("[REDACTED]"));
    assert!(payload.contains("[REDACTED]"));
    assert!(!hint.contains("sk-abc"));
    assert!(!payload.contains("sk-abc"));
}

#[test]
fn purge_audit_actions_removes_old_entries() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", 1i64, 1i64, 1],
        )
        .unwrap();

    let older = AuditActionRecord {
        id: 0,
        ts: 1_000,
        actor_kind: "human".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("old".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };
    let newer = AuditActionRecord {
        ts: 2_000,
        input_summary: Some("new".to_string()),
        ..older.clone()
    };

    record_audit_action_for_conn(&mut conn, &older).unwrap();
    record_audit_action_for_conn(&mut conn, &newer).unwrap();

    // br-ft-l1jgo: purge_audit_actions_sync was migrated to
    // purge_audit_actions_backend at c64527d9c. Wrap the test
    // conn into a RusqliteBackend for the backend-trait call.
    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let deleted =
        purge_audit_actions_backend(&backend, 1_500, AUXILIARY_RETENTION_DELETE_BATCH_MAX).unwrap();
    assert_eq!(deleted, 1);

    let rows = query_audit_actions_backend(&backend, &AuditQuery::default()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ts, 2_000);
}

#[test]
fn audit_query_filters_and_limits() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", 1i64, 1i64, 1],
        )
        .unwrap();

    let allow = AuditActionRecord {
        id: 0,
        ts: 1_000,
        actor_kind: "human".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("ok".to_string()),
        rule_id: None,
        input_summary: Some("echo hi".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };
    let deny = AuditActionRecord {
        ts: 2_000,
        actor_kind: "workflow".to_string(),
        actor_id: Some("wf-123".to_string()),
        action_kind: "workflow_run".to_string(),
        policy_decision: "deny".to_string(),
        decision_reason: Some("blocked".to_string()),
        result: "denied".to_string(),
        ..allow.clone()
    };

    record_audit_action_for_conn(&mut conn, &allow).unwrap();
    record_audit_action_for_conn(&mut conn, &deny).unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let last_one = query_audit_actions_backend(
        &backend,
        &AuditQuery {
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(last_one.len(), 1);
    assert_eq!(last_one[0].ts, 2_000);

    let by_pane = query_audit_actions_backend(
        &backend,
        &AuditQuery {
            pane_id: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_pane.len(), 2);

    let by_workflow = query_audit_actions_backend(
        &backend,
        &AuditQuery {
            actor_id: Some("wf-123".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(by_workflow.len(), 1);
    assert_eq!(by_workflow[0].actor_kind, "workflow");

    let denied = query_audit_actions_backend(
        &backend,
        &AuditQuery {
            policy_decision: Some("deny".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].policy_decision, "deny");
}

#[test]
fn audit_stream_query_pages_with_cursor() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", 1i64, 1i64, 1],
        )
        .unwrap();

    let base = AuditActionRecord {
        id: 0,
        ts: 1_000,
        actor_kind: "human".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("first".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };

    let id1 = record_audit_action_for_conn(&mut conn, &base).unwrap();
    let id2 = record_audit_action_for_conn(
        &mut conn,
        &AuditActionRecord {
            ts: 2_000,
            input_summary: Some("second".to_string()),
            ..base.clone()
        },
    )
    .unwrap();
    let id3 = record_audit_action_for_conn(
        &mut conn,
        &AuditActionRecord {
            ts: 3_000,
            input_summary: Some("third".to_string()),
            ..base.clone()
        },
    )
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let page1 = query_audit_actions_stream_backend(
        &backend,
        &AuditStreamQuery {
            limit: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page1.records.len(), 2);
    assert!(page1.records[0].id < page1.records[1].id);
    assert_eq!(page1.records[0].id, id1);
    assert_eq!(page1.records[1].id, id2);
    assert_eq!(page1.next_cursor, Some(id2));

    let page2 = query_audit_actions_stream_backend(
        &backend,
        &AuditStreamQuery {
            cursor: page1.next_cursor,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(page2.records.len(), 1);
    assert_eq!(page2.records[0].id, id3);
    assert_eq!(page2.next_cursor, Some(id3));
}

#[test]
fn audit_stream_query_empty_returns_none_cursor() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let page = query_audit_actions_stream_backend(&backend, &AuditStreamQuery::default()).unwrap();
    assert!(page.records.is_empty());
    assert!(page.next_cursor.is_none());
}

#[test]
fn audit_stream_query_respects_limit() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", 1i64, 1i64, 1],
        )
        .unwrap();

    let action = AuditActionRecord {
        id: 0,
        ts: 1_000,
        actor_kind: "human".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(1),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: None,
        rule_id: None,
        input_summary: Some("hi".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "success".to_string(),
    };

    record_audit_action_for_conn(&mut conn, &action).unwrap();
    record_audit_action_for_conn(
        &mut conn,
        &AuditActionRecord {
            ts: 2_000,
            input_summary: Some("second".to_string()),
            ..action.clone()
        },
    )
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let page = query_audit_actions_stream_backend(
        &backend,
        &AuditStreamQuery {
            limit: Some(1),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(page.records.len(), 1);
    assert_eq!(page.next_cursor, Some(page.records[0].id));
}

#[test]
fn audit_stream_record_serializes_json_schema() {
    let action = AuditActionRecord {
        id: 7,
        ts: 1_700_000_000_999,
        actor_kind: "workflow".to_string(),
        actor_id: Some("wf-123".to_string()),
        correlation_id: Some("corr-1".to_string()),
        pane_id: Some(3),
        domain: Some("local".to_string()),
        action_kind: "workflow_run".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("ok".to_string()),
        rule_id: Some("rule-1".to_string()),
        input_summary: Some("input".to_string()),
        verification_summary: Some("verify".to_string()),
        decision_context: Some(typed_decision_context_json(
            crate::policy::ActionKind::WorkflowRun,
            crate::policy::ActorKind::Workflow,
            crate::policy::PolicySurface::Workflow,
        )),
        result: "success".to_string(),
    };

    let redactor = Redactor::new();
    let record = AuditStreamRecord::from_action(action, &redactor);
    let value = serde_json::to_value(&record).unwrap();

    assert!(value.get("id").is_some());
    assert!(value.get("ts").is_some());
    assert!(value.get("actor_kind").is_some());
    assert!(value.get("action_kind").is_some());
    assert!(value.get("policy_decision").is_some());
    assert!(value.get("result").is_some());
}

#[test]
fn approval_token_record_serializes() {
    let token = ApprovalTokenRecord {
        id: 1,
        code_hash: "sha256:abc123".to_string(),
        created_at: 1_700_000_000_000,
        expires_at: 1_700_000_010_000,
        used_at: None,
        workspace_id: "workspace-a".to_string(),
        action_kind: "send_text".to_string(),
        pane_id: Some(42),
        action_fingerprint: "sha256:fingerprint".to_string(),
        plan_hash: None,
        plan_version: None,
        risk_summary: None,
    };

    let json = serde_json::to_string(&token).unwrap();
    assert!(json.contains("sha256:abc123"));
    assert!(json.contains("workspace-a"));
}

// =========================================================================
// wa-4vx.3.6: Retention & Maintenance Tests
// =========================================================================

#[test]
fn retention_prunes_old_segments_and_fts() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, "old content", 11, now_ms - 1000],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 1i64, "new content", 11, now_ms + 1000],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let deleted =
        prune_segments_backend(&backend, now_ms, SEGMENT_RETENTION_DELETE_BATCH_MAX).unwrap();
    assert_eq!(deleted, 1);
    let conn = backend
        .into_connection()
        .expect("reclaim policy test connection");

    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM output_segments", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 1);

    let fts_old: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM output_segments_fts WHERE output_segments_fts MATCH 'old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fts_old, 0);
}

// [ft-znu6v] Deferred-FTS retention used to strand `last_indexed_seq`
// past a seq reset: `append_segment_sync` restarts a fully-pruned pane
// at seq=0 via `COALESCE(MAX(seq) + 1, 0)`, but `sync_fts_for_pane`
// still read the pre-prune progress row and used the strict
// `seq > last_indexed_seq` filter, silently skipping the reset row
// forever. The prune-time progress rewind in `prune_segments_sync`
// deletes any progress row that points past the surviving MAX(seq)
// (or past the empty set), so the next sync re-enters the
// `include_from_zero` branch and picks seq=0 back up.
#[test]
fn prune_segments_rewinds_stranded_fts_progress_ft_znu6v() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let old_ts = 1_700_000_000_000i64;
    let pane: i64 = 1;

    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        params![pane, "local", old_ts, old_ts, 1],
    )
    .unwrap();

    for seq in 0..=5i64 {
        conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            params![pane, seq, format!("old {seq}"), 5, old_ts - 10],
        )
        .unwrap();
    }

    upsert_fts_pane_progress_for_conn(
        &mut conn,
        &FtsPaneProgress {
            pane_id: pane as u64,
            last_indexed_seq: 5,
            indexed_count: 6,
            last_indexed_at: old_ts - 5,
        },
    )
    .unwrap();

    let progress_before = get_fts_pane_progress_for_conn(&mut conn, pane as u64)
        .unwrap()
        .expect("progress row present before prune");
    assert_eq!(progress_before.last_indexed_seq, 5);

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let deleted =
        prune_segments_backend(&backend, old_ts, SEGMENT_RETENTION_DELETE_BATCH_MAX).unwrap();
    assert_eq!(deleted, 6, "full pre-prune chain must be removed");
    let mut conn = backend
        .into_connection()
        .expect("reclaim policy test connection");

    let progress_after = get_fts_pane_progress_for_conn(&mut conn, pane as u64).unwrap();
    assert!(
        progress_after.is_none(),
        "ft-znu6v: prune must rewind stranded FTS progress, got {:?}",
        progress_after,
    );

    // Allocate the ID the way the writer does. A bare rowid insert would
    // reuse ID 1 after this full prune, which the v53 stream trigger refuses.
    let new_ts = old_ts + 1000;
    let postreset_id: i64 = conn
        .query_row(
            "INSERT INTO output_segments (id, pane_id, seq, content, content_len, captured_at) \
                 SELECT max_segment_id + 1, ?1, ?2, ?3, ?4, ?5 \
                 FROM segment_stream_state WHERE singleton = 1 \
                 RETURNING id",
            params![pane, 0i64, "postreset zero", 15, new_ts],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        postreset_id, 7,
        "pruned segment IDs 1..=6 are never reissued"
    );

    let config = FtsSyncConfig::default();
    let (indexed, final_seq) = sync_fts_for_pane_for_conn(&mut conn, pane as u64, &config).unwrap();
    assert_eq!(
        indexed, 1,
        "ft-znu6v: post-reset seq=0 must be picked up by incremental sync"
    );
    assert_eq!(
        final_seq, 0,
        "ft-znu6v: incremental sync high-water mark must match the reset chain"
    );

    let fts_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM output_segments_fts \
                 WHERE output_segments_fts MATCH 'postreset'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        fts_hits, 1,
        "ft-znu6v: the reset-chain row must be searchable after sync"
    );
}

// Partial-prune sibling: retention chops off seqs 3..=5 but leaves
// 0..=2. Without the rewind, a future seq=3 append (MAX(seq)+1 = 3)
// would be skipped by the strict incremental filter. The rewind
// predicate `last_indexed_seq > COALESCE(MAX(seq), -1)` catches
// this truncation case too.
#[test]
fn prune_segments_rewinds_when_partial_prune_truncates_tail_ft_znu6v() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let pane: i64 = 7;
    let boundary_ts = 1_700_000_000_000i64;

    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        params![pane, "local", boundary_ts - 100, boundary_ts, 1],
    )
    .unwrap();

    for (seq, ts) in [
        (0i64, boundary_ts),
        (1, boundary_ts + 1),
        (2, boundary_ts + 2),
        (3, boundary_ts - 10),
        (4, boundary_ts - 9),
        (5, boundary_ts - 8),
    ] {
        conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            params![pane, seq, format!("tail {seq}"), 6, ts],
        )
        .unwrap();
    }

    upsert_fts_pane_progress_for_conn(
        &mut conn,
        &FtsPaneProgress {
            pane_id: pane as u64,
            last_indexed_seq: 5,
            indexed_count: 6,
            last_indexed_at: boundary_ts,
        },
    )
    .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let deleted =
        prune_segments_backend(&backend, boundary_ts, SEGMENT_RETENTION_DELETE_BATCH_MAX).unwrap();
    assert_eq!(deleted, 3, "only pre-boundary rows must be pruned");
    let mut conn = backend
        .into_connection()
        .expect("reclaim policy test connection");

    let progress_after = get_fts_pane_progress_for_conn(&mut conn, pane as u64).unwrap();
    assert!(
        progress_after.is_none(),
        "ft-znu6v: partial prune that leaves MAX(seq)=2 must delete the \
             stranded progress row (last_indexed_seq=5)",
    );
}

#[test]
fn maintenance_log_records_event() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();
    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    let record = MaintenanceRecord {
        id: 0,
        event_type: "retention_cleanup".to_string(),
        message: Some("cleanup complete".to_string()),
        metadata: Some("{\"deleted\": 1}".to_string()),
        timestamp: 0,
    };

    let id = record_maintenance_backend(&backend, &record).unwrap();
    assert!(id > 0);

    let conn = backend
        .into_connection()
        .expect("reclaim policy test connection");
    let event_type: String = conn
        .query_row(
            "SELECT event_type FROM maintenance_log WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(event_type, "retention_cleanup");
}

#[test]
fn secret_scan_report_roundtrip() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();
    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    let record = SecretScanReportRecord {
        id: 0,
        scope_hash: "scope-hash".to_string(),
        scope_json: "{\"pane_id\":1}".to_string(),
        report_version: 1,
        last_segment_id: Some(42),
        report_json: "{\"report_version\":1}".to_string(),
        created_at: 1_700_000_000_000,
    };

    let id = record_secret_scan_report_backend(&backend, &record).unwrap();
    assert!(id > 0);

    let fetched = query_latest_secret_scan_report_backend(&backend, "scope-hash")
        .unwrap()
        .expect("report should exist");
    assert_eq!(fetched.scope_hash, "scope-hash");
    assert_eq!(fetched.last_segment_id, Some(42));
    assert_eq!(fetched.report_version, 1);
    assert_eq!(fetched.report_json, "{\"report_version\":1}");
    assert_eq!(fetched.id, id);
}

#[test]
fn saved_search_roundtrip() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let record = SavedSearchRecord::new(
        "errors".to_string(),
        "error OR warning".to_string(),
        Some(1),
        25,
        SAVED_SEARCH_SINCE_MODE_LAST_RUN.to_string(),
        None,
    );
    with_test_storage_backend(&mut conn, |backend| {
        insert_saved_search_backend(backend, &record)
    })
    .unwrap();

    let fetched = with_test_storage_backend(&mut conn, |backend| {
        query_saved_search_by_name_backend(backend, "errors")
    })
    .unwrap()
    .expect("saved search should exist");
    assert_eq!(fetched.name, "errors");
    assert_eq!(fetched.query, "error OR warning");
    assert_eq!(fetched.pane_id, Some(1));
    assert_eq!(fetched.limit, 25);
    assert_eq!(fetched.since_mode, SAVED_SEARCH_SINCE_MODE_LAST_RUN);

    with_test_storage_backend(&mut conn, |backend| {
        update_saved_search_schedule_backend(backend, &fetched.id, true, Some(60_000))
    })
    .unwrap();
    let scheduled = with_test_storage_backend(&mut conn, |backend| {
        query_saved_search_by_name_backend(backend, "errors")
    })
    .unwrap()
    .expect("saved search should exist");
    assert!(scheduled.enabled);
    assert_eq!(scheduled.schedule_interval_ms, Some(60_000));

    let record2 = SavedSearchRecord::new(
        "alpha".to_string(),
        "panic".to_string(),
        None,
        10,
        SAVED_SEARCH_SINCE_MODE_FIXED.to_string(),
        Some(1_700_000_000_000),
    );
    with_test_storage_backend(&mut conn, |backend| {
        insert_saved_search_backend(backend, &record2)
    })
    .unwrap();

    let list = with_test_storage_backend(&mut conn, list_saved_searches_backend).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].name, "alpha");
    assert_eq!(list[1].name, "errors");

    let run_ts = now_ms();
    with_test_storage_backend(&mut conn, |backend| {
        update_saved_search_run_backend(backend, &fetched.id, run_ts, Some(3), None)
    })
    .unwrap();
    let updated = with_test_storage_backend(&mut conn, |backend| {
        query_saved_search_by_name_backend(backend, "errors")
    })
    .unwrap()
    .expect("saved search should exist");
    assert_eq!(updated.last_run_at, Some(run_ts));
    assert_eq!(updated.last_result_count, Some(3));
    assert!(updated.last_error.is_none());

    let deleted = with_test_storage_backend(&mut conn, |backend| {
        delete_saved_search_backend(backend, "errors")
    })
    .unwrap();
    assert_eq!(deleted, 1);
    let missing = with_test_storage_backend(&mut conn, |backend| {
        query_saved_search_by_name_backend(backend, "errors")
    })
    .unwrap();
    assert!(missing.is_none());
}

#[test]
fn saved_search_alert_and_cursor_commit_together_across_failures_and_retries() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();
    conn.execute(
        "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed)
         VALUES (1, 'local', 0, 0, 1)",
        [],
    )
    .unwrap();
    let backend = RusqliteBackend::new(conn).unwrap();
    let mut search = SavedSearchRecord::new(
        "builds".to_owned(),
        "failure".to_owned(),
        Some(1),
        20,
        SAVED_SEARCH_SINCE_MODE_LAST_RUN.to_owned(),
        None,
    );
    search.enabled = true;
    search.schedule_interval_ms = Some(60_000);
    insert_saved_search_backend(&backend, &search).unwrap();
    let read = || {
        query_saved_search_by_name_backend(&backend, "builds")
            .unwrap()
            .unwrap()
    };

    // Even a first-ever failed query must leave its whole window available.
    update_saved_search_run_backend(&backend, &search.id, 10, None, Some("read failed")).unwrap();
    assert_eq!(read().last_run_at, None);
    assert_eq!(read().last_error.as_deref(), Some("read failed"));

    let mut event = StoredEvent {
        id: 0,
        pane_id: u64::MAX, // Refused by record_event_backend after the cursor update.
        rule_id: "wezterm.saved_search.alert".to_owned(),
        agent_type: "wezterm".to_owned(),
        event_type: "saved_search.alert".to_owned(),
        severity: "info".to_owned(),
        confidence: 1.0,
        extracted: None,
        matched_text: None,
        segment_id: None,
        detected_at: 15,
        dedupe_key: Some("ss_alert:builds:0".to_owned()),
        handled_at: None,
        handled_by_workflow_id: None,
        handled_status: None,
    };
    let commit =
        |event: &StoredEvent| commit_saved_search_alert_backend(&backend, &search.id, 2, event);
    assert!(commit(&event).is_err());
    assert_eq!(read().last_run_at, None);
    assert_eq!(count_events_backend(&backend).unwrap(), 0);

    event.pane_id = 1;
    let committed = commit(&event).unwrap().unwrap();
    assert!(committed.inserted_event_id().is_some());
    assert_eq!(read().last_run_at, Some(15));
    assert!(read().last_error.is_none());
    // A later empty/manual result can checkpoint before an older positive
    // query finishes. Persist the observed alert and keep the newer cursor.
    update_saved_search_run_backend(&backend, &search.id, 20, Some(0), None).unwrap();
    event.detected_at = 18;
    event.dedupe_key = Some("ss_alert:builds:1".to_owned());
    let late = commit(&event).unwrap().unwrap();
    assert!(late.inserted_event_id().is_some());
    assert_eq!(read().last_run_at, Some(20));
    assert_eq!(read().last_result_count, Some(0));

    // A retry against that alert's original dedupe key cannot publish again.
    event.detected_at = 22;
    let duplicate = commit(&event).unwrap().unwrap();
    assert_eq!(duplicate.event_id(), late.event_id());
    assert!(duplicate.inserted_event_id().is_none());
    assert_eq!(read().last_run_at, Some(22));
    assert_eq!(count_events_backend(&backend).unwrap(), 2);

    update_saved_search_run_backend(&backend, &search.id, 25, None, Some("read failed")).unwrap();
    assert_eq!(read().last_run_at, Some(22));
    assert_eq!(read().last_result_count, Some(2));
    update_saved_search_run_backend(&backend, &search.id, 5, Some(0), None).unwrap();
    assert_eq!(read().last_run_at, Some(22));
    assert_eq!(read().last_result_count, Some(2));

    update_saved_search_schedule_backend(&backend, &search.id, false, None).unwrap();
    event.detected_at = 30;
    assert!(commit(&event).unwrap().is_none());
    assert_eq!(read().last_run_at, Some(22));
}

#[test]
fn saved_search_query_rejects_negative_pane_id() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now = now_ms();
    conn.execute(
        "INSERT INTO saved_searches (
                id, name, query, pane_id, \"limit\", since_mode, since_ms,
                schedule_interval_ms, enabled, last_run_at, last_result_count, last_error,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            "ss-bad-pane",
            "bad-pane",
            "panic",
            -1i64,
            10i64,
            SAVED_SEARCH_SINCE_MODE_LAST_RUN,
            Option::<i64>::None,
            Option::<i64>::None,
            0i64,
            Option::<i64>::None,
            Option::<i64>::None,
            Option::<String>::None,
            now,
            now,
        ],
    )
    .unwrap();

    let err = with_test_storage_backend(&mut conn, |backend| {
        query_saved_search_by_name_backend(backend, "bad-pane")
    })
    .expect_err("negative pane id");
    let message = err.to_string();
    assert!(message.contains("saved_searches.pane_id"), "{message}");
    assert!(message.contains("-1"), "{message}");
}

#[test]
fn saved_search_query_rejects_invalid_enabled_flag() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now = now_ms();
    conn.execute(
        "INSERT INTO saved_searches (
                id, name, query, pane_id, \"limit\", since_mode, since_ms,
                schedule_interval_ms, enabled, last_run_at, last_result_count, last_error,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            "ss-bad-enabled",
            "bad-enabled",
            "panic",
            Option::<i64>::None,
            10i64,
            SAVED_SEARCH_SINCE_MODE_LAST_RUN,
            Option::<i64>::None,
            Option::<i64>::None,
            2i64,
            Option::<i64>::None,
            Option::<i64>::None,
            Option::<String>::None,
            now,
            now,
        ],
    )
    .unwrap();

    let err = with_test_storage_backend(&mut conn, |backend| {
        query_saved_search_by_name_backend(backend, "bad-enabled")
    })
    .expect_err("invalid enabled");
    let message = err.to_string();
    assert!(message.contains("saved_searches.enabled"), "{message}");
    assert!(message.contains("must be 0 or 1"), "{message}");
}

#[test]
fn can_insert_and_consume_approval_token() {
    let mut conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", 1i64, 1i64, 1],
        )
        .unwrap();

    let now = now_ms();
    let token = ApprovalTokenRecord {
        id: 0,
        code_hash: "sha256:tokenhash".to_string(),
        created_at: now,
        expires_at: now + 5_000,
        used_at: None,
        workspace_id: "ws".to_string(),
        action_kind: "send_text".to_string(),
        pane_id: Some(1),
        action_fingerprint: "sha256:fp".to_string(),
        plan_hash: None,
        plan_version: None,
        risk_summary: None,
    };

    let _token_id = with_test_storage_backend(&mut conn, |backend| {
        insert_approval_token_backend(backend, &token)
    })
    .unwrap();

    let consumed = with_test_storage_backend(&mut conn, |backend| {
        consume_approval_token_backend(
            backend,
            "sha256:tokenhash",
            "ws",
            "send_text",
            Some(1),
            "sha256:fp",
        )
    })
    .unwrap();
    assert!(consumed.is_some());
    assert!(consumed.unwrap().used_at.is_some());

    let second = with_test_storage_backend(&mut conn, |backend| {
        consume_approval_token_backend(
            backend,
            "sha256:tokenhash",
            "ws",
            "send_text",
            Some(1),
            "sha256:fp",
        )
    })
    .unwrap();
    assert!(second.is_none());
}

#[test]
fn approval_token_query_rejects_negative_pane_id() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    // Temporarily disable foreign keys to insert a row with an invalid
    // negative pane_id — the test validates that the *query* function
    // detects and rejects this corruption.
    let now = now_ms();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO approval_tokens (
                code_hash, created_at, expires_at, used_at, workspace_id, action_kind, pane_id,
                action_fingerprint, plan_hash, plan_version, risk_summary
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            "sha256:bad-token",
            now,
            now + 10_000,
            Option::<i64>::None,
            "ws",
            "send_text",
            -3i64,
            "sha256:fp",
            Option::<String>::None,
            Option::<i64>::None,
            Option::<String>::None,
        ],
    )
    .unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();

    // br-ft-l1jgo slice: migrate this final #[cfg(test)] caller of the
    // legacy direct-rusqlite helper to the StorageBackend trait surface.
    // Wrap the populated `Connection` into a `RusqliteBackend` (consumes
    // it — `conn` is not used past this point) and call the backend
    // sibling `query_approval_token_by_hash_backend` defined alongside
    // it in storage.rs. Reduces direct rusqlite::Connection refs by 1.
    let backend = crate::storage_backend_trait::RusqliteBackend::new(conn)
        .expect("initialize policy test backend");
    let err = query_approval_token_by_hash_backend(&backend, "sha256:bad-token")
        .expect_err("negative approval pane id");
    let message = err.to_string();
    assert!(message.contains("approval_tokens.pane_id"), "{message}");
    assert!(message.contains("-3"), "{message}");
}

// =========================================================================
// wa-4vx.3.3: Gap Recording Tests
// =========================================================================

#[test]
fn can_record_gap_on_discontinuity() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert some segments (seq 0, 1, 2)
    for seq in 0..3 {
        conn.execute(
                "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![1i64, seq, format!("content {}", seq), 10, now_ms + seq * 100],
            ).unwrap();
    }

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    // Record a gap (simulating a discontinuity detected)
    let gap = record_gap_backend(&backend, 1, "sequence_jump", None)
        .unwrap()
        .expect("should return gap");

    // Verify gap was recorded
    assert_eq!(gap.pane_id, 1);
    assert_eq!(gap.seq_before, 2); // Last seq was 2
    assert_eq!(gap.seq_after, 3); // Next expected would be 3
    assert_eq!(gap.reason, "sequence_jump");

    let conn = backend
        .into_connection()
        .expect("reclaim policy test connection");

    // Query the gap from the database
    let (id, pane_id, seq_before, seq_after, reason): (i64, i64, i64, i64, String) = conn
        .query_row(
            "SELECT id, pane_id, seq_before, seq_after, reason FROM output_gaps WHERE pane_id = ?1",
            [1i64],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();

    assert!(id > 0);
    assert_eq!(pane_id, 1);
    assert_eq!(seq_before, 2);
    assert_eq!(seq_after, 3);
    assert_eq!(reason, "sequence_jump");
}

#[test]
fn gap_reasons_are_stable() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert initial segment so gaps can be computed (needs seq_before)
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0, "initial content", 15, now_ms],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    // Record gaps with different reasons
    let reasons = vec![
        "sequence_jump",
        "overlap_detected",
        "cursor_truncation",
        "session_restart",
    ];

    for reason in &reasons {
        record_gap_backend(&backend, 1, reason, None).unwrap();
    }

    let conn = backend
        .into_connection()
        .expect("reclaim policy test connection");

    // Verify all gaps were recorded with stable reasons
    let mut stmt = conn
        .prepare("SELECT reason FROM output_gaps WHERE pane_id = ?1 ORDER BY id")
        .unwrap();
    let recorded_reasons: Vec<String> = stmt
        .query_map([1i64], |row| row.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    assert_eq!(recorded_reasons, reasons);
}

#[test]
fn distributed_explicit_gap_reason_preserves_reported_bounds() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "distributed:agent-a:prod", now_ms, now_ms, 1],
        )
        .unwrap();
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 1i64, "before gap", 10, now_ms],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    let gap = record_gap_backend(&backend, 1, "distributed_gap:timeout:1:4", None)
        .unwrap()
        .expect("distributed explicit gap should be recorded");

    assert_eq!(gap.seq_before, 1);
    assert_eq!(gap.seq_after, 4);
    assert_eq!(gap.reason, "distributed_gap:timeout:1:4");
}

#[test]
fn distributed_explicit_gap_reason_records_start_of_stream_gap() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "distributed:agent-a:prod", now_ms, now_ms, 1],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    let gap = record_gap_backend(&backend, 1, "distributed_gap:startup_replay:0:3", None)
        .unwrap()
        .expect("explicit distributed gaps must not be dropped at stream start");

    assert_eq!(gap.seq_before, 0);
    assert_eq!(gap.seq_after, 3);
    assert_eq!(gap.reason, "distributed_gap:startup_replay:0:3");
}

#[test]
fn distributed_explicit_gap_reason_allows_colons_in_reason_text() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "distributed:agent-a:prod", now_ms, now_ms, 1],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    let gap = record_gap_backend(&backend, 1, "distributed_gap:session:restart:4:9", None)
        .unwrap()
        .expect("colon-bearing distributed gap reason should still parse bounds");

    assert_eq!(gap.seq_before, 4);
    assert_eq!(gap.seq_after, 9);
    assert_eq!(gap.reason, "distributed_gap:session:restart:4:9");
}

#[test]
fn explicit_bounds_record_leading_gap_with_equal_seqs_and_verbatim_reason() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();
    // The pane's first segment (seq 0) has already been appended.
    conn.execute(
            "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, 0i64, "post-gap snapshot", 17, now_ms],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    // ft-5yi36: an explicit `(0, 0)` leading gap must be stored verbatim rather
    // than deriving `(0, 1)` from MAX(seq). The reason stays unmangled.
    let gap = record_gap_backend(&backend, 1, "overlap_not_found", Some((0, 0)))
        .unwrap()
        .expect("leading gap with explicit bounds must be recorded");

    assert_eq!(gap.seq_before, 0);
    assert_eq!(gap.seq_after, 0);
    assert_eq!(gap.reason, "overlap_not_found");

    let conn = backend
        .into_connection()
        .expect("reclaim policy test connection");
    let (seq_before, seq_after, reason): (i64, i64, String) = conn
        .query_row(
            "SELECT seq_before, seq_after, reason FROM output_gaps WHERE pane_id = ?1",
            [1i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(seq_before, 0);
    assert_eq!(seq_after, 0);
    assert_eq!(reason, "overlap_not_found");
}

#[test]
fn explicit_bounds_reject_strictly_decreasing_seqs() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        )
        .unwrap();

    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");

    // `seq_after < seq_before` is still malformed after the ft-5yi36 relaxation.
    let err = record_gap_backend(&backend, 1, "overlap_not_found", Some((3, 2)))
        .expect_err("strictly decreasing explicit bounds must be rejected");
    assert!(
        err.to_string().contains("out of order"),
        "unexpected error for decreasing bounds: {err}"
    );
}

// =========================================================================
// wa-4vx.3.3: Last-N Query Tests
// =========================================================================

#[test]
fn last_n_segments_returns_deterministic_order() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    // Insert pane
    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Insert segments out of order (seq: 5, 2, 8, 1, 3)
    let insert_order = vec![5, 2, 8, 1, 3];
    for seq in insert_order {
        conn.execute(
                "INSERT INTO output_segments (pane_id, seq, content, content_len, captured_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![1i64, seq, format!("segment-{}", seq), 10, now_ms + seq * 100],
            ).unwrap();
    }

    // Query last 3 segments
    let backend = RusqliteBackend::new(conn).expect("initialize policy test backend");
    let segments = query_segments_backend(&backend, 1, 3).unwrap();

    // Should return in descending seq order: 8, 5, 3
    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0].seq, 8);
    assert_eq!(segments[1].seq, 5);
    assert_eq!(segments[2].seq, 3);

    // Query all segments
    let all_segments = query_segments_backend(&backend, 1, 100).unwrap();
    assert_eq!(all_segments.len(), 5);

    // Verify strictly descending order
    for window in all_segments.windows(2) {
        assert!(
            window[0].seq > window[1].seq,
            "Segments should be in strictly descending seq order"
        );
    }
}

#[test]
fn last_n_query_is_indexed() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    // Verify the index exists using EXPLAIN QUERY PLAN
    let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id, pane_id, seq, content, content_len, content_hash, captured_at
                 FROM output_segments WHERE pane_id = 1 ORDER BY seq DESC LIMIT 10",
                [],
                |row| row.get(3),
            )
            .unwrap();

    // The query plan should use the idx_segments_pane_seq index
    assert!(
        plan.contains("idx_segments_pane_seq") || plan.contains("USING INDEX"),
        "Query should use the pane_seq index, got: {plan}"
    );
}

// =========================================================================
// wa-4vx.3.5: Agent Sessions Storage Tests
// =========================================================================

#[test]
fn can_insert_agent_session() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    let session = AgentSessionRecord {
        id: 0,
        pane_id: 1,
        agent_type: "claude_code".to_string(),
        session_id: Some("sess-123".to_string()),
        external_id: Some("ext-456".to_string()),
        external_meta: None,
        started_at: now_ms,
        ended_at: None,
        end_reason: None,
        total_tokens: None,
        input_tokens: None,
        output_tokens: None,
        cached_tokens: None,
        reasoning_tokens: None,
        model_name: Some("opus-4.5".to_string()),
        estimated_cost_usd: None,
    };

    let backend = crate::storage_backend_trait::RusqliteBackend::new(conn)
        .expect("initialize policy test backend");
    let session_id = upsert_agent_session_backend(&backend, &session).unwrap();
    assert!(session_id > 0, "Session should have been assigned an ID");

    let retrieved = query_agent_session_backend(&backend, session_id)
        .unwrap()
        .unwrap();
    assert_eq!(retrieved.pane_id, 1);
    assert_eq!(retrieved.agent_type, "claude_code");
}

#[test]
fn can_update_agent_session() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    let backend = crate::storage_backend_trait::RusqliteBackend::new(conn)
        .expect("initialize policy test backend");
    let session = AgentSessionRecord::new_start(1, "codex");
    let session_id = upsert_agent_session_backend(&backend, &session).unwrap();

    let mut updated = AgentSessionRecord::new_start(1, "codex");
    updated.id = session_id;
    updated.ended_at = Some(now_ms + 60_000);
    updated.total_tokens = Some(5000);

    upsert_agent_session_backend(&backend, &updated).unwrap();

    let retrieved = query_agent_session_backend(&backend, session_id)
        .unwrap()
        .unwrap();
    assert_eq!(retrieved.total_tokens, Some(5000));
}

#[test]
fn query_active_sessions_filters_ended() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let now_ms = 1_700_000_000_000i64;

    conn.execute(
            "INSERT INTO panes (pane_id, domain, first_seen_at, last_seen_at, observed) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![1i64, "local", now_ms, now_ms, 1],
        ).unwrap();

    // Active session
    let backend = crate::storage_backend_trait::RusqliteBackend::new(conn)
        .expect("initialize policy test backend");
    let active = AgentSessionRecord::new_start(1, "claude");
    upsert_agent_session_backend(&backend, &active).unwrap();

    // Ended session
    let mut ended = AgentSessionRecord::new_start(1, "codex");
    ended.ended_at = Some(now_ms);
    upsert_agent_session_backend(&backend, &ended).unwrap();

    let results = query_active_sessions_backend(&backend).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].agent_type, "claude");
}

#[test]
fn agent_sessions_table_exists() {
    let conn = Connection::open_in_memory().unwrap();
    initialize_schema(&conn).unwrap();

    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='agent_sessions'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

// ─── PooledReadConn Drop guard (eb61dcef) ─────────────────────────────
//
// The Drop impl on PooledReadConn discards a connection that left a
// transaction open instead of returning it to the per-`db_path` LIFO
// read pool. Pre-fix, a closure that panicked or returned mid-tx
// could leak its open transaction state into the next pool consumer
// (partial read view, locks held, unrolled-back state).
//
// These tests pin the contract:
//   - clean (autocommit) connections still recycle into the pool
//   - dirty (open-tx) connections are discarded on Drop, not pooled
//   - the next acquire() on the same path opens a fresh handle in
//     autocommit mode (proving the dirty conn never reached the pool)
//
// Each test uses a unique tempdir path so they cannot collide with
// each other or with any other pool-touching test running in parallel.

#[test]
fn pooled_read_conn_drop_returns_clean_connection_to_pool() {
    let temp = tempfile::tempdir().unwrap();
    let db_file = temp.path().join("clean.db");
    let db_path = db_file.to_string_lossy().into_owned();

    {
        let pooled = PooledReadConn::acquire(&db_path).unwrap();
        let is_autocommit = pooled.with_borrowed_backend(|backend| {
            backend
                .with_connection(|conn| conn.is_autocommit())
                .expect("pooled backend autocommit probe")
        });
        assert!(
            is_autocommit,
            "fresh backend connection must start in autocommit"
        );
        // No transaction opened — drop should recycle into the pool.
    }

    let pool = read_pool().lock().unwrap();
    let entry = pool.get(&db_path).expect("pool entry must exist for path");
    assert_eq!(
        entry.len(),
        1,
        "clean connection must be recycled to the pool"
    );
}

#[test]
fn pooled_read_conn_drop_discards_connection_with_open_tx() {
    let temp = tempfile::tempdir().unwrap();
    let db_file = temp.path().join("open_tx.db");
    let db_path = db_file.to_string_lossy().into_owned();

    {
        let pooled = PooledReadConn::acquire(&db_path).unwrap();
        // Mimic a borrowing closure that BEGIN'd and then panicked or
        // returned early without COMMIT/ROLLBACK. After this, the
        // Connection's autocommit flag is false — exactly the state
        // the Drop guard must detect.
        let began_tx = pooled.with_borrowed_backend(|backend| {
            backend
                .with_connection(|conn| {
                    conn.execute_batch("BEGIN").unwrap();
                    !conn.is_autocommit()
                })
                .expect("pooled backend open-transaction probe")
        });
        assert!(began_tx, "BEGIN must put the conn out of autocommit mode");
        // Drop fires here.
    }

    let pool = read_pool().lock().unwrap();
    let pooled = pool.get(&db_path).map(|v| v.len()).unwrap_or(0);
    assert_eq!(
        pooled, 0,
        "connection with open transaction must NOT be returned to pool"
    );
}

#[test]
fn pooled_read_conn_acquire_after_dirty_drop_yields_fresh_autocommit_conn() {
    let temp = tempfile::tempdir().unwrap();
    let db_file = temp.path().join("reacquire.db");
    let db_path = db_file.to_string_lossy().into_owned();

    {
        let pooled = PooledReadConn::acquire(&db_path).unwrap();
        pooled.with_borrowed_backend(|backend| {
            backend
                .with_connection(|conn| conn.execute_batch("BEGIN").unwrap())
                .expect("pooled backend begin");
        });
        // Drop with open tx → guard discards.
    }

    // Subsequent acquire must open a fresh connection (the dirty one
    // never reached the pool). The fresh handle must be in autocommit
    // mode — i.e. the open transaction state did not leak.
    let next = PooledReadConn::acquire(&db_path).unwrap();
    let is_autocommit = next.with_borrowed_backend(|backend| {
        backend
            .with_connection(|conn| conn.is_autocommit())
            .expect("post-discard autocommit probe")
    });
    assert!(
        is_autocommit,
        "post-discard re-acquire must yield a clean autocommit connection"
    );
}

// =========================================================================
// ft-0ctwe: pin redactor coverage on the `ft robot send` audit path
// =========================================================================
//
// The `ft robot send <pane> "<text>"` CLI handler in main.rs persists an
// AuditActionRecord through `record_audit_action_redacted_with_cx`, which
// calls `action.redact_fields(&Redactor::new())` before the storage write.
// This test pins the invariant directly on `redact_fields` so a refactor
// that removes the redactor call from the storage helper still fails this
// test: the contract is "every secret-bearing field on a send-path audit
// record gets scrubbed before persistence."
//
// Mirrors the redactor coverage shipped in ft-3se13 (decision-log scrub)
// and ft-3xek9 (newer-provider tokens). When a new provider lands in
// Redactor::new(), this test gains a row.
fn make_send_audit_record_with_secret(secret: &str) -> AuditActionRecord {
    AuditActionRecord {
        id: 0,
        ts: 1_700_000_000_000,
        actor_kind: "robot".to_string(),
        actor_id: Some("test-robot".to_string()),
        correlation_id: None,
        pane_id: Some(7),
        domain: Some("local".to_string()),
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some(format!("send authorized; payload begins with {secret}")),
        rule_id: Some("policy.allow.send_text".to_string()),
        input_summary: Some(format!(
            "ft robot send 7 'export OPENAI_KEY={secret} && run_agent'"
        )),
        verification_summary: Some(format!("post-send echo: {secret}")),
        decision_context: Some(format!("{{\"text_summary\":\"{secret}\"}}")),
        result: "ok".to_string(),
    }
}

fn assert_no_plaintext(record: &AuditActionRecord, secret: &str, label: &str) {
    for (field_name, value) in [
        ("decision_reason", record.decision_reason.as_deref()),
        ("input_summary", record.input_summary.as_deref()),
        (
            "verification_summary",
            record.verification_summary.as_deref(),
        ),
        ("decision_context", record.decision_context.as_deref()),
    ] {
        if let Some(v) = value {
            assert!(
                !v.contains(secret),
                "ft-0ctwe ({label}): field `{field_name}` still contains \
                     plaintext secret after redact_fields. value={v:?}"
            );
        }
    }
}

#[test]
fn ft_0ctwe_send_audit_redacts_anthropic_key() {
    let secret = "sk-ant-api03-DEADBEEFCAFEBABE0123456789ABCDEF";
    let mut record = make_send_audit_record_with_secret(secret);
    record.redact_fields(&Redactor::new());
    assert_no_plaintext(&record, secret, "anthropic");
    // At least one field should have been actively scrubbed (i.e. show
    // the [REDACTED] marker), not just absent — proves the redactor
    // fired rather than the secret simply not being present.
    let any_redacted = [
        &record.decision_reason,
        &record.input_summary,
        &record.verification_summary,
        &record.decision_context,
    ]
    .into_iter()
    .filter_map(|f| f.as_deref())
    .any(|s| s.contains("[REDACTED]"));
    assert!(
        any_redacted,
        "ft-0ctwe: redact_fields must mark at least one field [REDACTED]"
    );
}

#[test]
fn ft_0ctwe_send_audit_redacts_openai_key() {
    let secret = "sk-proj-1234567890ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij";
    let mut record = make_send_audit_record_with_secret(secret);
    record.redact_fields(&Redactor::new());
    assert_no_plaintext(&record, secret, "openai-proj");
}

#[test]
fn ft_0ctwe_send_audit_redacts_github_pat() {
    let secret = "github_pat_11ABCDEFG0aBcDeFg_HiJkLmNoPqRsTuVwXyZ1234567890ABCDE";
    let mut record = make_send_audit_record_with_secret(secret);
    record.redact_fields(&Redactor::new());
    assert_no_plaintext(&record, secret, "github-pat");
}

#[test]
fn ft_0ctwe_send_audit_preserves_clean_text() {
    // Negative case — a benign send must NOT be corrupted by the
    // redactor (no false positives). Pre-fix this would also have
    // worked; the assertion is a safety net against an over-eager
    // future redactor pattern.
    let mut record = AuditActionRecord {
        id: 0,
        ts: 1_700_000_000_000,
        actor_kind: "robot".to_string(),
        actor_id: None,
        correlation_id: None,
        pane_id: Some(0),
        domain: None,
        action_kind: "send_text".to_string(),
        policy_decision: "allow".to_string(),
        decision_reason: Some("send authorized".to_string()),
        rule_id: None,
        input_summary: Some("ft robot send 0 'ls -la'".to_string()),
        verification_summary: None,
        decision_context: None,
        result: "ok".to_string(),
    };
    record.redact_fields(&Redactor::new());
    assert_eq!(record.decision_reason.as_deref(), Some("send authorized"));
    assert_eq!(
        record.input_summary.as_deref(),
        Some("ft robot send 0 'ls -la'")
    );
}
