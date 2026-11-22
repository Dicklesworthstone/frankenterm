//! Config-honoring conformance (ft-m5hvl).
//!
//! Locks in the 5 reality-check "configured-but-ignored" fixes by asserting that
//! each config field, when set to a non-default value, ACTUALLY affects runtime
//! behavior — it is never silently ignored:
//!
//!   * safety        (ft-1t4o4) — `[safety.redaction|capabilities|reservations|
//!                                 semantic_shock]` + `approval.require_reapproval_on_failure`
//!   * retention     (ft-rrqhm) — `storage.retention_max_mb`
//!   * ingest        (ft-ta5as) — `ingest.backpressure_threshold|gap_detection|
//!                                 gap_detection_threshold_percent|max_segment_bytes`
//!   * snapshots     (ft-0yuxe) — `[snapshots.session_retention]`
//!   * search.daemon (ft-v46vj) — `search.daemon.socket_path|auto_spawn|
//!                                 worker_scan_interval_secs|worker_batch_size` (+ `enabled`)
//!
//! Two honoring mechanisms are exercised, both of which mean "not silently
//! ignored":
//!
//!   (A) BEHAVIORAL wiring — the field's value changes what the runtime DOES.
//!       Proven by running the real consumer (eviction / session cleanup) and
//!       observing different outcomes for different config values.
//!   (B) FAIL-CLOSED validation — a field with no production consumer, when set
//!       to a non-default value, makes `Config::validate()` FAIL LOUDLY (naming
//!       the key) instead of silently taking no effect. Proven by asserting the
//!       rejection.
//!
//! If a future change un-wires a behavioral fix, or drops a fail-closed
//! validate-reject, the corresponding assertion here fails.

// The real checkpoint future nests runtime timeout and storage operations.
// Match the snapshot integration tests so Clippy can prove its Send bound.
#![recursion_limit = "256"]

use rusqlite::Connection;

use frankenterm_core::config::{Config, SessionRetentionConfig};

// ===========================================================================
// (B) Fail-closed validation matrix — pure `Config`, no DB / runtime needed.
// ===========================================================================

/// Apply `mutate` to a default config and assert `validate()` REJECTS it
/// fail-closed, naming `key` in the error (so the operator learns which setting
/// is unhonored rather than getting a silent no-op).
fn assert_rejects(area: &str, key: &str, mutate: impl FnOnce(&mut Config)) {
    let mut config = Config::default();
    mutate(&mut config);
    let err = config.validate().expect_err(&format!(
        "[{area}] setting `{key}` to a non-default value must be REJECTED fail-closed, not silently ignored"
    ));
    let msg = err.to_string();
    assert!(
        msg.contains(key),
        "[{area}] the fail-closed rejection must name `{key}` so the operator can act; got: {msg}"
    );
}

/// Parse a TOML config snippet and assert `Config::from_toml()` REJECTS it
/// fail-closed (via a retired presence tombstone), naming `key` in the error.
fn assert_toml_rejects(area: &str, key: &str, toml_snippet: &str) {
    let err = Config::from_toml(toml_snippet).expect_err(&format!(
        "[{area}] retired key `{key}` must be REJECTED fail-closed at parse time, not silently ignored:\n{toml_snippet}"
    ));
    let msg = err.to_string();
    assert!(
        msg.contains(key),
        "[{area}] the fail-closed rejection must name `{key}` so the operator can act; got: {msg}"
    );
}

/// Apply `mutate` to a default config and assert `validate()` ACCEPTS it — used
/// for fields that ARE consumed in production, so they must NOT be fail-closed
/// (accepting a custom value is part of honoring it).
fn assert_accepts(label: &str, mutate: impl FnOnce(&mut Config)) {
    let mut config = Config::default();
    mutate(&mut config);
    let result = config.validate();
    assert!(
        result.is_ok(),
        "[{label}] a consumed/honored config field must be ACCEPTED by validate, got error: {:?}",
        result.err()
    );
}

/// Precondition for every `assert_accepts` below: the default config validates,
/// so any single-field acceptance failure is attributable to that field.
#[test]
fn config_default_validates() {
    Config::default()
        .validate()
        .expect("Config::default() must validate (precondition for the accept assertions)");
}

#[test]
fn safety_blocks_are_not_silently_ignored() {
    // ft-mgy5t2.17 / ft-1t4o4: disabling mandatory secret redaction remains
    // fail-closed, while the 4 dead safety settings are retired with presence
    // tombstones so BOTH non-default AND explicit old-default values fail
    // closed at TOML parse time.
    assert_rejects("safety", "safety.redaction", |c| {
        c.safety.redaction.enabled = !c.safety.redaction.enabled;
    });
    assert_toml_rejects(
        "safety",
        "safety.capabilities",
        "[safety.capabilities]\nallow_control_chars = false\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.capabilities",
        "[safety.capabilities]\nallow_control_chars = true\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.reservations",
        "[safety.reservations]\nauto_release_on_complete = false\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.reservations",
        "[safety.reservations]\ndefault_ttl_secs = 300\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.semantic_shock",
        "[safety.semantic_shock]\nenabled = false\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.semantic_shock",
        "[safety.semantic_shock]\nenabled = true\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.approval.require_reapproval_on_failure",
        "[safety.approval]\nrequire_reapproval_on_failure = false\n",
    );
    assert_toml_rejects(
        "safety",
        "safety.approval.require_reapproval_on_failure",
        "[safety.approval]\nrequire_reapproval_on_failure = true\n",
    );

    // ft-mgy5t2.17: safety.redaction custom patterns and placeholder are now
    // wired into PolicyEngine::from_safety_config -> Redactor, while disabling
    // redaction remains fail-closed above.
    assert_accepts("safety.redaction custom patterns + placeholder", |c| {
        c.safety.redaction.patterns = vec![r"ACME-[0-9]{6}".to_string()];
        c.safety.redaction.placeholder = "[MASKED]".to_string();
    });
    assert_rejects("safety", "safety.redaction.patterns", |c| {
        c.safety.redaction.patterns = vec!["a*".to_string()];
    });
    assert_rejects("safety", "safety.redaction.patterns", |c| {
        c.safety.redaction.patterns = vec!["   ".to_string()];
    });
    let mut redaction_cfg = Config::default();
    redaction_cfg.safety.redaction.patterns = vec![r"ACME-[0-9]{6}".to_string()];
    redaction_cfg.safety.redaction.placeholder = "[MASKED:$0]".to_string();
    let engine = frankenterm_core::policy::PolicyEngine::from_safety_config(&redaction_cfg.safety);
    // Replacement placeholder must use NoExpand so `$0` never re-emits the raw secret.
    assert_eq!(
        engine.redact_secrets("token=ACME-123456"),
        "token=[MASKED:$0]",
        "safety.redaction custom patterns and placeholder must alter PolicyEngine redaction output without expanding $0"
    );
    let custom_redactor =
        frankenterm_core::redactor::Redactor::with_custom_patterns_and_placeholder(
            &redaction_cfg.safety.redaction.patterns,
            Some(redaction_cfg.safety.redaction.placeholder.as_str()),
        )
        .expect("valid custom redactor");
    assert!(custom_redactor.contains_secrets("token=ACME-123456"));
    let detections = custom_redactor.detect("token=ACME-123456");
    assert_eq!(
        detections,
        vec![("custom_pattern", 6, 17)],
        "Redactor::detect must surface custom pattern spans consistently with contains_secrets/redact"
    );
}

#[test]
fn ingest_fields_are_not_silently_ignored() {
    // ft-mgy5t2.17 / ft-ta5as: the 3 dead [ingest] fields are retired with
    // presence tombstones so both non-default and old-default values fail
    // closed at TOML parse time.
    assert_toml_rejects(
        "ingest",
        "ingest.backpressure_threshold",
        "[ingest]\nbackpressure_threshold = 2000\n",
    );
    assert_toml_rejects(
        "ingest",
        "ingest.backpressure_threshold",
        "[ingest]\nbackpressure_threshold = 1000\n",
    );
    assert_toml_rejects(
        "ingest",
        "ingest.gap_detection",
        "[ingest]\ngap_detection = false\n",
    );
    assert_toml_rejects(
        "ingest",
        "ingest.gap_detection",
        "[ingest]\ngap_detection = true\n",
    );
    assert_toml_rejects(
        "ingest",
        "ingest.gap_detection_threshold_percent",
        "[ingest]\ngap_detection_threshold_percent = 75\n",
    );
    assert_toml_rejects(
        "ingest",
        "ingest.gap_detection_threshold_percent",
        "[ingest]\ngap_detection_threshold_percent = 50\n",
    );

    // ft-mgy5t2.17: ingest.max_segment_bytes is now wired into runtime
    // persistence via Config::effective_tuning(), with fail-closed bounds
    // (>= 1024) and conflict checks against tuning.ingest.max_persist_segment_bytes.
    assert_accepts("ingest.max_segment_bytes custom ceiling", |c| {
        c.ingest.max_segment_bytes = 4096;
    });
    assert_rejects("ingest", "ingest.max_segment_bytes", |c| {
        c.ingest.max_segment_bytes = 512;
    });
    assert_rejects("ingest", "ingest.max_segment_bytes", |c| {
        c.ingest.max_segment_bytes = 4096;
        c.tuning.ingest.max_persist_segment_bytes = 8192;
    });
    let mut seg_cfg = Config::default();
    seg_cfg.ingest.max_segment_bytes = 4096;
    assert_eq!(
        seg_cfg.effective_max_persist_segment_bytes(),
        4096,
        "ingest.max_segment_bytes must propagate to effective_max_persist_segment_bytes"
    );
    assert_eq!(
        seg_cfg.effective_tuning().ingest.max_persist_segment_bytes,
        4096,
        "ingest.max_segment_bytes must propagate to effective_tuning().ingest.max_persist_segment_bytes"
    );
}

#[test]
fn workflows_audit_steps_is_not_silently_ignored() {
    // ft-mgy5t2.17 / ft-7h5da.5.7: workflows.audit_steps is retired with a
    // presence tombstone so both false and true fail closed at TOML parse time.
    assert_toml_rejects(
        "workflows",
        "workflows.audit_steps",
        "[workflows]\naudit_steps = false\n",
    );
    assert_toml_rejects(
        "workflows",
        "workflows.audit_steps",
        "[workflows]\naudit_steps = true\n",
    );
}

#[test]
fn inert_workspace_sync_direction_and_pack_extra_are_not_silently_ignored() {
    // ft-mgy5t2.17: general.workspace is now wired into Config::resolve_workspace_root
    // (precedence: --workspace > FT_WORKSPACE > general.workspace > cwd);
    // whitespace-only values still fail closed.
    assert_accepts("general.workspace non-empty path", |c| {
        c.general.workspace = Some("/tmp/ft-conformance-workspace".to_string());
    });
    assert_rejects("general", "general.workspace", |c| {
        c.general.workspace = Some("   ".to_string());
    });
    if std::env::var_os("FT_WORKSPACE").is_none() {
        let mut ws_cfg = Config::default();
        ws_cfg.general.workspace = Some("/tmp/ft-conformance-workspace".to_string());
        let resolved = ws_cfg
            .resolve_workspace_root(None)
            .expect("resolve configured general.workspace");
        assert!(
            resolved.ends_with("ft-conformance-workspace"),
            "general.workspace must take effect in Config::resolve_workspace_root(None); got {}",
            resolved.display()
        );
        let explicit = ws_cfg
            .resolve_workspace_root(Some(std::path::Path::new("/tmp/ft-explicit-override")))
            .expect("explicit CLI workspace override");
        assert!(
            explicit.ends_with("ft-explicit-override"),
            "explicit --workspace must override general.workspace; got {}",
            explicit.display()
        );
    }

    // ft-mgy5t2.17 / ft-l3m07: sync.targets[].default_direction and
    // patterns.pack_overrides.<pack>.extra are retired with presence tombstones.
    assert_toml_rejects(
        "sync",
        "sync.targets[].default_direction",
        "[[sync.targets]]\nname = \"backup\"\nendpoint = \"user@host\"\nroot = \"/srv/ft\"\ndefault_direction = \"pull\"\n",
    );
    assert_toml_rejects(
        "sync",
        "sync.targets[].default_direction",
        "[[sync.targets]]\nname = \"backup\"\nendpoint = \"user@host\"\nroot = \"/srv/ft\"\ndefault_direction = \"push\"\n",
    );
    assert_toml_rejects(
        "patterns",
        "patterns.pack_overrides.<pack>.extra",
        "[patterns.pack_overrides.\"builtin:core\"]\nextra = { threshold = 3 }\n",
    );
    assert_toml_rejects(
        "patterns",
        "patterns.pack_overrides.<pack>.extra",
        "[patterns.pack_overrides.\"builtin:core\".extra]\nthreshold = 3\n",
    );

    // The honored parts of the same sections stay accepted.
    assert_accepts("sync target without retired default_direction", |c| {
        c.sync
            .targets
            .push(frankenterm_core::config::SyncTargetConfig {
                name: "backup".to_string(),
                endpoint: "user@host".to_string(),
                root: "/srv/ft".to_string(),
                ..Default::default()
            });
    });
    assert_accepts("pack override without extra", |c| {
        let mut pack = frankenterm_core::config::PackOverride::default();
        pack.disabled_rules.push("codex.usage.reached".to_string());
        c.patterns
            .pack_overrides
            .insert("builtin:core".to_string(), pack);
    });
}

#[test]
fn search_daemon_unconsumed_fields_are_not_silently_ignored() {
    // ft-mgy5t2.17 / ft-v46vj: only search.daemon.enabled is consumed (ipc flips
    // background_job_status). The four sibling fields are retired with presence
    // tombstones so both default and non-default TOML values fail closed.
    assert_toml_rejects(
        "search.daemon",
        "search.daemon.socket_path",
        "[search.daemon]\nsocket_path = \"custom-conformance.sock\"\n",
    );
    assert_toml_rejects(
        "search.daemon",
        "search.daemon.auto_spawn",
        "[search.daemon]\nauto_spawn = false\n",
    );
    assert_toml_rejects(
        "search.daemon",
        "search.daemon.worker_scan_interval_secs",
        "[search.daemon]\nworker_scan_interval_secs = 15\n",
    );
    assert_toml_rejects(
        "search.daemon",
        "search.daemon.worker_batch_size",
        "[search.daemon]\nworker_batch_size = 128\n",
    );
    assert_toml_rejects("search", "search.mode", "[search]\nmode = \"fts5\"\n");

    // enabled IS consumed, so it must be accepted (honored), not rejected.
    assert_accepts("search.daemon.enabled", |c| {
        c.search.daemon.enabled = true;
    });
}

#[test]
fn search_reranker_enabled_is_not_silently_ignored() {
    // ft-mgy5t2.17 / ft-vyg9y: search.reranker_enabled is retired with a
    // presence tombstone so both true and false fail closed at TOML parse time.
    assert_toml_rejects(
        "search.reranker",
        "search.reranker_enabled",
        "[search]\nreranker_enabled = true\n",
    );
    assert_toml_rejects(
        "search.reranker",
        "search.reranker_enabled",
        "[search]\nreranker_enabled = false\n",
    );
}

#[test]
fn wired_retention_and_snapshot_fields_are_accepted_not_fail_closed() {
    // retention_max_mb (ft-rrqhm) and session_retention (ft-0yuxe) are genuinely
    // wired, so validate must NOT fail-close a custom value — they are honored,
    // not ignored. (The behavioral proofs that the VALUE changes runtime
    // behavior live in the tests below.)
    assert_accepts("storage.retention_max_mb", |c| {
        c.storage.retention_max_mb = 1000;
    });
    assert_accepts("snapshots.session_retention", |c| {
        c.snapshots.session_retention.cleanup_interval_hours = 12;
        c.snapshots.session_retention.max_age_days = 10;
        c.snapshots.session_retention.max_closed_sessions = 5;
        c.snapshots.session_retention.max_total_size_mb = 100;
    });
}

// ===========================================================================
// (A) Behavioral wiring — the configured VALUE changes what the runtime does.
// ===========================================================================

/// Run an async body on an ungated current-thread compat runtime (mirrors the
/// `tests/web.rs` harness; not gated behind `asupersync-runtime`).
fn run_async<F>(future: F)
where
    F: std::future::Future<Output = ()>,
{
    use frankenterm_core::runtime_async::CompatRuntime;
    let runtime = frankenterm_core::runtime_async::RuntimeBuilder::current_thread()
        .enable_all()
        .build()
        .expect("failed to build test runtime");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(future);
    }));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(runtime)));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        frankenterm_core::runtime_async::clear_runtime_handle();
    }));
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

/// retention (ft-rrqhm): `storage.retention_max_mb` is honored behaviorally —
/// the configured cap value drives actual segment eviction. A `0` cap (the
/// "unset/no-limit" default) evicts nothing; a small positive cap evicts the
/// over-cap data and shrinks the live database size. Different config values =>
/// different runtime behavior, the inverse of a silent ignore.
#[test]
fn retention_max_mb_value_drives_eviction() {
    use frankenterm_core::storage::{PaneRecord, StorageConfig, StorageHandle};

    run_async(async {
        let db_path =
            std::env::temp_dir().join(format!("ft_m5hvl_retention_{}.db", std::process::id()));
        let db_str = db_path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&db_path);

        let storage = StorageHandle::with_config(&db_str, StorageConfig::default())
            .await
            .expect("open storage");

        // Segments carry a foreign key to their pane row, so register the pane
        // before appending (matches the live capture path: discovery upserts
        // the pane, then captures append segments).
        storage
            .upsert_pane(PaneRecord {
                pane_id: 7,
                pane_uuid: None,
                domain: "local".to_string(),
                window_id: None,
                tab_id: None,
                title: Some("pane-7".to_string()),
                cwd: Some("/tmp/pane-7".to_string()),
                tty_name: None,
                first_seen_at: 1_710_000_000_000,
                last_seen_at: 1_710_000_000_000,
                observed: true,
                ignore_reason: None,
                last_decision_at: Some(1_710_000_000_000),
            })
            .await
            .expect("upsert pane 7");

        // ~4 MiB of low-cardinality content keeps the FTS index tiny so segment
        // content dominates the live size; comfortably over a 1 MiB cap.
        let big = "x".repeat(16 * 1024);
        for i in 0..256u64 {
            storage
                .append_segment(7, &format!("seg-{i}-{big}"), None)
                .await
                .expect("append segment");
        }
        storage.checkpoint().await.expect("checkpoint");

        // retention_max_mb = 0 (the default "no limit"): no eviction.
        let disabled = storage.enforce_size_limit(0).await.expect("enforce 0");
        assert_eq!(
            disabled.deleted_segments, 0,
            "retention_max_mb=0 must evict nothing"
        );

        // retention_max_mb = 1 MiB: the value drives real eviction.
        let capped = storage.enforce_size_limit(1).await.expect("enforce 1");
        assert!(
            capped.deleted_segments > 0,
            "retention_max_mb=1 must evict over-cap segments (the value is honored), got {capped:?}"
        );
        assert!(
            capped.used_bytes_after < capped.used_bytes_before,
            "live database size must shrink after size-cap eviction: {capped:?}"
        );

        storage.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_str}-wal"));
        let _ = std::fs::remove_file(format!("{db_str}-shm"));
    });
}

fn make_session_db() -> (tempfile::NamedTempFile, Connection) {
    let file = tempfile::NamedTempFile::new().expect("session database");
    let conn = Connection::open(file.path()).expect("open session db");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable fks");
    conn.execute_batch(frankenterm_core::storage::SCHEMA_SQL)
        .expect("apply schema");
    (file, conn)
}

async fn create_closed_session(path: &std::path::Path, created_at: i64) -> String {
    use frankenterm_core::config::SnapshotConfig;
    use frankenterm_core::snapshot_engine::SnapshotEngine;
    let engine = SnapshotEngine::new(
        std::sync::Arc::new(path.to_str().expect("fixture path").to_string()),
        SnapshotConfig::default(),
    );
    let receipt = engine
        .shutdown_checkpoint(&[], std::time::Duration::from_secs(10))
        .await
        .unwrap_or_else(|error| panic!("persist clean session created_at={created_at}: {error:?}"));
    receipt.session_id
}

fn count_sessions(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM mux_sessions", [], |row| row.get(0))
        .expect("count sessions")
}

/// snapshots (ft-0yuxe): `snapshots.session_retention.max_closed_sessions` is
/// honored behaviorally — the configured value drives how many closed sessions
/// survive cleanup. `0` (unlimited) deletes nothing; a positive cap evicts the
/// excess. Different config values => different deletion outcomes.
///
/// This exercises the cleanup engine that ft-0yuxe wired into the live snapshot
/// scheduler (previously it had no production caller, so the whole
/// `[snapshots.session_retention]` block was dead).
#[test]
fn session_retention_max_closed_sessions_drives_cleanup() {
    use frankenterm_core::session_retention::cleanup_sessions;

    let (file, conn) = make_session_db();
    // All writes belong to one runtime lifecycle, matching the live scheduler.
    run_async(async {
        for i in 0..5 {
            let created_at = 1_000 + i64::from(i);
            let session_id = create_closed_session(file.path(), created_at).await;
            // Model a closed process rather than the still-live test process.
            // Preserve the real checkpoint witness and clean authority, and
            // keep this non-Sync SQLite connection out of the async helper.
            conn.execute(
                "UPDATE mux_sessions SET created_at = ?2, host_id = NULL,
                 owner_pid = NULL, owner_process_start = NULL, owner_heartbeat_at = NULL
                 WHERE session_id = ?1",
                rusqlite::params![session_id, created_at],
            )
            .expect("mark fixture session owner closed");
        }
    });
    assert_eq!(
        count_sessions(&conn),
        5,
        "fixture: 5 closed sessions inserted"
    );

    // Only exercise the count policy: disable age + size so this assertion is
    // attributable solely to max_closed_sessions.
    let unlimited = SessionRetentionConfig {
        max_age_days: 0,
        max_closed_sessions: 0, // unlimited
        max_total_size_mb: 0,
        cleanup_interval_hours: 24,
    };
    let r0 = cleanup_sessions(&conn, &unlimited).expect("cleanup unlimited");
    assert_eq!(
        r0.deleted_by_count, 0,
        "max_closed_sessions=0 (unlimited) must delete nothing by count"
    );
    assert_eq!(
        count_sessions(&conn),
        5,
        "unlimited cleanup retains all sessions"
    );

    let capped = SessionRetentionConfig {
        max_age_days: 0,
        max_closed_sessions: 2,
        max_total_size_mb: 0,
        cleanup_interval_hours: 24,
    };
    let mut r1 = cleanup_sessions(&conn, &capped).expect("cleanup capped");
    // Recovery authority is reconciled in bounded batches across cleanup ticks.
    // Five rows need at most three phases each plus terminal empty batches.
    let mut deleted = r1.deleted_by_count;
    for _ in 0..21 {
        if !r1.recovery_reconciliation_pending {
            break;
        }
        r1 = cleanup_sessions(&conn, &capped).expect("reconcile then clean up");
        deleted += r1.deleted_by_count;
    }
    assert!(
        !r1.recovery_reconciliation_pending,
        "finite fixture must reconcile"
    );
    assert_eq!(
        deleted, 3,
        "max_closed_sessions=2 must evict the 3 excess closed sessions"
    );
    assert_eq!(
        count_sessions(&conn),
        2,
        "exactly max_closed_sessions=2 sessions must remain"
    );
}
