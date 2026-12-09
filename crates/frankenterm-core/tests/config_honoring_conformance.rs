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
    // The remaining unsupported safety controls fail closed individually.
    // Custom redaction patterns and input capability restrictions now have
    // real consumers; rejecting those would disable supported functionality.
    assert_rejects("safety", "safety.redaction", |c| {
        c.safety.redaction.enabled = !c.safety.redaction.enabled;
    });
    assert_rejects("safety", "safety.capabilities.allow_non_agent_panes", |c| {
        c.safety.capabilities.allow_non_agent_panes = true;
    });
    assert_rejects(
        "safety",
        "safety.capabilities.confirm_dangerous_patterns",
        |c| c.safety.capabilities.confirm_dangerous_patterns = false,
    );
    assert_rejects("safety", "safety.reservations.conflict_behavior", |c| {
        c.safety.reservations.conflict_behavior = "force".to_string();
    });
    assert_rejects("safety", "safety.semantic_shock", |c| {
        c.safety.semantic_shock.enabled = !c.safety.semantic_shock.enabled;
    });
    assert_rejects(
        "safety",
        "safety.approval.require_reapproval_on_failure",
        |c| {
            c.safety.approval.require_reapproval_on_failure =
                !c.safety.approval.require_reapproval_on_failure;
        },
    );
}

#[test]
fn reservation_completion_config_reaches_storage_policy() {
    for enabled in [false, true] {
        let config = Config::from_toml(&format!(
            "[safety.reservations]\nauto_release_on_complete = {enabled}\n"
        ))
        .expect("workflow reservation cleanup supports both settings");
        let storage = frankenterm_core::storage::StorageConfig::from(&config);
        assert_eq!(storage.reservation_config.auto_release_on_complete, enabled);
    }
}

#[test]
fn input_capability_config_changes_production_policy_decisions() {
    use frankenterm_core::policy::{
        ActionKind, ActorKind, PaneCapabilities, PolicyEngine, PolicyInput,
    };

    let mut config = Config::from_toml(
        r"
        [safety.capabilities]
        allow_control_chars = false
        allow_arbitrary_text = false
        ",
    )
    .expect("supported capability controls must load from TOML");
    let mut caps = PaneCapabilities::prompt();
    caps.is_reserved = Some(false);
    let text = PolicyInput::new(ActionKind::SendText, ActorKind::Robot)
        .with_pane(1)
        .with_command_text("continue")
        .with_capabilities(caps.clone());
    let control = PolicyInput::new(ActionKind::SendCtrlC, ActorKind::Human)
        .with_pane(1)
        .with_capabilities(caps);
    let mut restricted = PolicyEngine::from_safety_config(&config.safety);
    for (input, expected_rule) in [
        (&text, "policy.capabilities.arbitrary_text"),
        (&control, "policy.capabilities.control_chars"),
    ] {
        let decision = restricted.authorize(input);
        assert!(decision.is_denied());
        assert_eq!(decision.rule_id(), Some(expected_rule));
    }

    config.safety.capabilities.allow_control_chars = true;
    config.safety.capabilities.allow_arbitrary_text = true;
    config
        .validate()
        .expect("default input capabilities validate");
    let mut unrestricted = PolicyEngine::from_safety_config(&config.safety);
    assert!(unrestricted.authorize(&text).is_allowed());
    assert!(unrestricted.authorize(&control).is_allowed());
}

#[test]
fn ingest_fields_are_not_silently_ignored() {
    // Gap recording remains unconditional and no percentage heuristic is
    // wired. Writer-pressure admission and persisted segment size have live
    // consumers, so valid custom limits must reach the runtime.
    assert_accepts("ingest.backpressure_threshold", |c| {
        c.ingest.backpressure_threshold = 4;
    });
    assert_rejects("ingest", "ingest.backpressure_threshold", |c| {
        c.ingest.backpressure_threshold = 0;
    });
    assert_rejects("ingest", "ingest.gap_detection", |c| {
        c.ingest.gap_detection = !c.ingest.gap_detection;
    });
    assert_rejects("ingest", "ingest.gap_detection_threshold_percent", |c| {
        c.ingest.gap_detection_threshold_percent =
            c.ingest.gap_detection_threshold_percent.wrapping_add(1);
    });
    // runtime_segment_limit_preserves_gap_and_reload_semantics exercises the
    // actual persistence consumer; this matrix must accept its operator input.
    assert_accepts("ingest.max_segment_bytes", |c| {
        c.ingest.max_segment_bytes = 4096;
    });
}

#[test]
fn workflows_audit_steps_is_not_silently_ignored() {
    // The runner's behavioral tests check actual audit and recovery rows.
    // Both settings must load, and a running watcher must not acknowledge a
    // reload that its already-constructed workflow runner cannot apply.
    for enabled in [false, true] {
        let config = Config::from_toml(&format!("[workflows]\naudit_steps = {enabled}\n"))
            .expect("optional workflow step audits support both settings");
        assert_eq!(config.workflows.audit_steps, enabled);
        assert!(config.diff_for_hot_reload(&config).allowed);

        let mut changed = config.clone();
        changed.workflows.audit_steps = !enabled;
        let reload = config.diff_for_hot_reload(&changed);
        assert!(!reload.allowed);
        assert!(
            reload
                .forbidden
                .iter()
                .any(|entry| entry.name == "workflows.audit_steps")
        );
    }
}

#[test]
fn workspace_sync_direction_and_pack_extra_validate_their_runtime_contracts() {
    assert_rejects("general", "general.workspace", |c| {
        c.general.workspace = Some("team-a".to_string());
    });
    let configure_pull = |c: &mut Config| {
        c.sync
            .targets
            .push(frankenterm_core::config::SyncTargetConfig {
                name: "backup".to_string(),
                endpoint: "user@host".to_string(),
                root: "/srv/ft".to_string(),
                default_direction: frankenterm_core::config::SyncDirection::Pull,
                ..Default::default()
            });
    };
    #[cfg(feature = "sync")]
    assert_accepts("configured pull direction", configure_pull);
    #[cfg(not(feature = "sync"))]
    assert_rejects(
        "sync",
        "sync.targets[backup].default_direction",
        configure_pull,
    );
    assert_rejects(
        "patterns",
        "patterns.pack_overrides.{builtin:core}.extra",
        |c| {
            let mut pack = frankenterm_core::config::PackOverride::default();
            pack.extra
                .insert("threshold".to_string(), toml::Value::Integer(3));
            c.patterns
                .pack_overrides
                .insert("builtin:core".to_string(), pack);
        },
    );

    // The honored parts of the same sections stay accepted.
    assert_accepts("sync target with default direction", |c| {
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
    assert_rejects("search.daemon", "search.daemon.socket_path", |c| {
        c.search.daemon.socket_path = "custom-conformance.sock".to_string();
    });
    assert_rejects("search.daemon", "search.daemon.auto_spawn", |c| {
        c.search.daemon.auto_spawn = !c.search.daemon.auto_spawn;
    });
    assert_accepts("search.daemon.enabled", |c| {
        c.search.daemon.enabled = true;
    });
    for seconds in [1, 86_400] {
        assert_accepts("search.daemon.worker_scan_interval_secs", |c| {
            c.search.daemon.worker_scan_interval_secs = seconds;
        });
    }
    for seconds in [0, 86_401] {
        assert_rejects(
            "search.daemon",
            "search.daemon.worker_scan_interval_secs",
            |c| {
                c.search.daemon.worker_scan_interval_secs = seconds;
            },
        );
    }
    let max_batch = frankenterm_core::storage::HASH_EMBEDDING_REPAIR_BATCH_MAX;
    for size in [1, max_batch] {
        assert_accepts("search.daemon.worker_batch_size", |c| {
            c.search.daemon.worker_batch_size = size;
        });
    }
    for size in [0, max_batch + 1] {
        assert_rejects("search.daemon", "search.daemon.worker_batch_size", |c| {
            c.search.daemon.worker_batch_size = size;
        });
    }
}

#[test]
fn search_reranker_enabled_is_not_silently_ignored() {
    // Admission checks build capability; the live search stage validates the
    // explicitly supplied local model and rejects missing/invalid bundles.
    #[cfg(feature = "semantic-search")]
    {
        assert_accepts("search.reranker_enabled", |c| {
            c.search.reranker_enabled = true;
        });
        let mut config = Config::default();
        config.search.reranker_enabled = true;
        config.search.models_dir = "  ".to_string();
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("search.models_dir")
        );
    }
    #[cfg(not(feature = "semantic-search"))]
    {
        let mut config = Config::default();
        config.search.reranker_enabled = true;
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("search.reranker_enabled"));
        assert!(error.contains("semantic-search"));
    }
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
    frankenterm_core::runtime_async::test_support::finish_test_runtime(runtime, result);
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
