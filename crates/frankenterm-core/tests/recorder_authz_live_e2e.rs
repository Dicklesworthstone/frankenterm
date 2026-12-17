//! End-to-end verification for authoritative recorder authorization,
//! redaction, pane scoping, elevation expiry/revocation, durable audit, and
//! live storage failure separation (GH #171).
//!
//! Exercises the real production recorder stores (`AppendLogRecorderStorage` and
//! `RusqliteRecorderStorage`), `AuthorizedRecorderService`, `export_authorized`,
//! and (under feature `mcp`) the live MCP `wa.recorder_query` tool over the
//! in-memory MCP transport.

use std::path::Path;

use frankenterm_core::policy::ActorKind;
use frankenterm_core::recorder_audit::{AccessTier, ActorIdentity, AuditEventType, AuthzDecision};
use frankenterm_core::recorder_export::{
    DEFAULT_MAX_EXPORT_EVENTS, ExportError, ExportFormat, ExportRequest, export_authorized,
    refuse_disabled_export_surface,
};
use frankenterm_core::recorder_query::{
    AuthorizedRecorderConfig, AuthorizedRecorderService, PrincipalScope, QueryError,
    RecorderQueryRequest, TimeRange,
};
use frankenterm_core::recorder_storage::{
    AppendLogRecorderStorage, AppendLogStorageConfig, AppendRequest, DurabilityLevel,
    RecorderBackendKind, RecorderStorage, RusqliteRecorderStorage, RusqliteStorageConfig,
};
use frankenterm_core::recording::{
    RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEvent, RecorderEventCausality, RecorderEventPayload,
    RecorderEventSource, RecorderRedactionLevel, RecorderSegmentKind, RecorderTextEncoding,
};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};

const SYNTHETIC_SECRET_TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

fn make_recorded_event(
    event_id: &str,
    pane_id: u64,
    seq: u64,
    occurred_at_ms: u64,
    text: &str,
    redaction: RecorderRedactionLevel,
) -> RecorderEvent {
    RecorderEvent {
        schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
        event_id: event_id.to_string(),
        pane_id,
        session_id: Some("sess-171".to_string()),
        workflow_id: None,
        correlation_id: None,
        source: RecorderEventSource::WeztermMux,
        occurred_at_ms,
        recorded_at_ms: occurred_at_ms + 1,
        sequence: seq,
        causality: RecorderEventCausality::default(),
        payload: RecorderEventPayload::EgressOutput {
            text: text.to_string(),
            encoding: RecorderTextEncoding::Utf8,
            redaction,
            segment_kind: RecorderSegmentKind::Delta,
            is_gap: false,
        },
    }
}

fn synthetic_session_events() -> Vec<RecorderEvent> {
    vec![
        make_recorded_event(
            "evt-pane7-0",
            7,
            0,
            1_700_000_001_000,
            "build step 1 succeeded cleanly",
            RecorderRedactionLevel::None,
        ),
        make_recorded_event(
            "evt-pane7-1",
            7,
            1,
            1_700_000_002_000,
            &format!("deploy env token={SYNTHETIC_SECRET_TOKEN} ready"),
            RecorderRedactionLevel::None,
        ),
        make_recorded_event(
            "evt-pane7-2",
            7,
            2,
            1_700_000_003_000,
            "sensitive-t2-diagnostic-payload",
            RecorderRedactionLevel::Partial,
        ),
        make_recorded_event(
            "evt-pane7-3",
            7,
            3,
            1_700_000_004_000,
            "restricted-t3-raw-secret-line",
            RecorderRedactionLevel::Full,
        ),
        make_recorded_event(
            "evt-pane8-4",
            8,
            4,
            1_700_000_005_000,
            "other-pane-8-output-alpha",
            RecorderRedactionLevel::None,
        ),
        make_recorded_event(
            "evt-pane8-5",
            8,
            5,
            1_700_000_006_000,
            "other-pane-8-output-beta",
            RecorderRedactionLevel::None,
        ),
    ]
}

fn record_events_with_production_append_log(recorder_dir: &Path, events: Vec<RecorderEvent>) {
    let storage = AppendLogRecorderStorage::open(AppendLogStorageConfig {
        data_path: recorder_dir.join("events.log"),
        state_path: recorder_dir.join("state.json"),
        queue_capacity: 64,
        ..Default::default()
    })
    .expect("open production AppendLogRecorderStorage");

    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    rt.block_on(async {
        storage
            .append_batch(AppendRequest {
                batch_id: "batch-171-append".to_string(),
                events,
                required_durability: DurabilityLevel::Fsync,
                producer_ts_ms: 1_700_000_007_000,
            })
            .await
            .expect("append synthetic session events to AppendLog");
    });
}

fn record_events_with_production_rusqlite(recorder_dir: &Path, events: Vec<RecorderEvent>) {
    let storage = RusqliteRecorderStorage::open(RusqliteStorageConfig {
        db_path: recorder_dir.join("events.sqlite3"),
        queue_capacity: 64,
        ..Default::default()
    })
    .expect("open production RusqliteRecorderStorage");

    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    rt.block_on(async {
        storage
            .append_batch(AppendRequest {
                batch_id: "batch-171-sqlite".to_string(),
                events,
                required_durability: DurabilityLevel::Fsync,
                producer_ts_ms: 1_700_000_007_000,
            })
            .await
            .expect("append synthetic session events to Rusqlite");
    });
}

#[test]
fn acceptance_1_live_backends_compare_metadata_only_and_text_authorized_principals_and_audit() {
    for backend in [
        RecorderBackendKind::AppendLog,
        RecorderBackendKind::Rusqlite,
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ft_dir = tmp.path().join(".ft");
        let recorder_dir = ft_dir.join("recorder-log");
        let events = synthetic_session_events();
        match backend {
            RecorderBackendKind::AppendLog => {
                record_events_with_production_append_log(&recorder_dir, events);
            }
            RecorderBackendKind::Rusqlite => {
                record_events_with_production_rusqlite(&recorder_dir, events);
            }
            RecorderBackendKind::FrankenSqlite => unreachable!(),
        }

        let service =
            AuthorizedRecorderService::new(AuthorizedRecorderConfig::from_ft_dir(&ft_dir, backend));
        let now_ms = 1_700_000_100_000;

        // 1. Metadata-only principal (A0, pane 7 allowed).
        let meta_principal = PrincipalScope::metadata_only(
            ActorIdentity::new(ActorKind::Robot, "meta-observer"),
            "cli",
        )
        .with_allowed_panes(vec![7]);

        // Text request from metadata-only principal is denied and audited.
        let denied = service
            .query(
                &meta_principal,
                &RecorderQueryRequest::for_panes(vec![7]).with_text(true),
                now_ms,
            )
            .expect_err("metadata-only principal must be denied text");
        assert!(matches!(
            denied,
            QueryError::AccessDenied {
                actor_tier: AccessTier::A0PublicMetadata,
                required_tier: AccessTier::A1RedactedQuery
            }
        ));

        // Metadata-only query succeeds with stable IDs and zero text.
        let meta_resp = service
            .query(
                &meta_principal,
                &RecorderQueryRequest::for_panes(vec![7]).with_text(false),
                now_ms + 1,
            )
            .expect("metadata-only query succeeds");
        assert_eq!(meta_resp.effective_tier, AccessTier::A0PublicMetadata);
        assert_eq!(meta_resp.events.len(), 4);
        let meta_ids: Vec<&str> = meta_resp
            .events
            .iter()
            .map(|e| e.event_id.as_str())
            .collect();
        assert_eq!(
            meta_ids,
            vec!["evt-pane7-0", "evt-pane7-1", "evt-pane7-2", "evt-pane7-3"]
        );
        assert!(meta_resp.events.iter().all(|e| e.text.is_none()));

        // 2. Text-authorized principal (A1 Robot, pane 7 allowed).
        let text_principal = PrincipalScope::new(
            ActorIdentity::new(ActorKind::Robot, "text-analyst"),
            "robot",
        )
        .with_allowed_panes(vec![7]);

        let text_resp = service
            .query(
                &text_principal,
                &RecorderQueryRequest::for_panes(vec![7]).with_text(true),
                now_ms + 2,
            )
            .expect("text-authorized single-pane query succeeds");
        assert_eq!(text_resp.effective_tier, AccessTier::A1RedactedQuery);
        assert!(text_resp.redaction_applied);
        let text_ids: Vec<&str> = text_resp
            .events
            .iter()
            .map(|e| e.event_id.as_str())
            .collect();
        // Exact same stable event IDs as metadata-only principal.
        assert_eq!(text_ids, meta_ids);

        // Non-sensitive T1 event is intact.
        assert_eq!(
            text_resp.events[0].text.as_deref(),
            Some("build step 1 succeeded cleanly")
        );
        assert!(!text_resp.events[0].redacted);

        // Secret-bearing T1 event is scrubbed by Redactor and marked redacted.
        let scrubbed_text = text_resp.events[1]
            .text
            .as_deref()
            .expect("scrubbed text present");
        assert!(!scrubbed_text.contains(SYNTHETIC_SECRET_TOKEN));
        assert!(text_resp.events[1].redacted);

        // T2 and T3 events are masked at A1 and marked redacted.
        assert!(text_resp.events[2].redacted);
        assert_ne!(
            text_resp.events[2].text.as_deref(),
            Some("sensitive-t2-diagnostic-payload")
        );
        assert!(text_resp.events[3].redacted);
        assert_ne!(
            text_resp.events[3].text.as_deref(),
            Some("restricted-t3-raw-secret-line")
        );

        // Out-of-scope pane 8 is denied with ScopeDenied.
        let scope_err = service
            .query(
                &text_principal,
                &RecorderQueryRequest::for_panes(vec![8]).with_text(false),
                now_ms + 3,
            )
            .expect_err("out-of-scope pane must be denied");
        assert!(matches!(
            scope_err,
            QueryError::ScopeDenied {
                ref requested_panes,
                ref allowed_panes
            } if requested_panes == &[8] && allowed_panes == &[7]
        ));

        // 3. Export through the exact same authoritative boundary.
        let export = export_authorized(
            &service,
            &text_principal,
            &ExportRequest {
                format: ExportFormat::JsonLines,
                pane_ids: vec![7],
                include_text: true,
                label: Some("acceptance-1-export".to_string()),
                ..Default::default()
            },
            now_ms + 4,
            DEFAULT_MAX_EXPORT_EVENTS,
        )
        .expect("authorized JSONL export succeeds");
        assert_eq!(export.event_count, 4);
        assert!(export.redaction_applied);
        assert!(!export.data.contains(SYNTHETIC_SECRET_TOKEN));
        assert!(!export.data.contains("restricted-t3-raw-secret-line"));
        assert!(!export.data.contains("other-pane-8-output"));

        // 4. Verify durable hash-chained audit entries bind exact released IDs & decisions.
        let chain = service
            .verify_audit_chain()
            .expect("verify durable audit chain");
        assert!(chain.chain_intact);
        assert!(chain.total_entries >= 6);
        let entries = service
            .read_audit_entries()
            .expect("read verified audit entries");
        assert_eq!(entries[0].decision, AuthzDecision::Deny);
        assert_eq!(entries[1].decision, AuthzDecision::Allow);
        assert_eq!(entries[1].scope.result_count, Some(4));
        assert_eq!(
            entries[1].details.as_ref().unwrap()["released_event_ids"],
            serde_json::json!(["evt-pane7-0", "evt-pane7-1", "evt-pane7-2", "evt-pane7-3"])
        );
        assert_eq!(entries[2].decision, AuthzDecision::Allow);
        assert_eq!(
            entries[2].details.as_ref().unwrap()["redaction_applied"],
            true
        );
        assert_eq!(entries[3].decision, AuthzDecision::Deny);
        assert_eq!(
            entries[3].details.as_ref().unwrap()["outcome"],
            "scope_denied"
        );
        let export_entry = entries
            .iter()
            .rev()
            .find(|e| e.event_type == AuditEventType::RecorderExport)
            .expect("durable RecorderExport audit entry");
        assert_eq!(export_entry.scope.result_count, Some(4));
        assert_eq!(
            export_entry.details.as_ref().unwrap()["released_event_ids"],
            serde_json::json!(["evt-pane7-0", "evt-pane7-1", "evt-pane7-2", "evt-pane7-3"])
        );
    }
}

#[test]
fn acceptance_2_clock_expiry_and_mid_pagination_revocation_persist_across_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ft_dir = tmp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    record_events_with_production_append_log(&recorder_dir, synthetic_session_events());

    let cfg = AuthorizedRecorderConfig::from_ft_dir(&ft_dir, RecorderBackendKind::AppendLog);
    let service = AuthorizedRecorderService::new(cfg.clone());

    let actor = ActorIdentity::new(ActorKind::Robot, "paginated-worker");
    let principal = PrincipalScope::new(actor.clone(), "robot").with_allowed_panes(vec![7, 8]);
    let t0 = 1_700_000_200_000;

    // Without elevation, cross-pane text query requires A2 elevation.
    let err = service
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7, 8])
                .with_limit(2)
                .with_offset(0),
            t0,
        )
        .expect_err("robot A1 needs elevation for cross-pane query");
    assert!(matches!(
        err,
        QueryError::ElevationRequired {
            required_tier: AccessTier::A2FullQuery,
            current_tier: AccessTier::A1RedactedQuery
        }
    ));

    // --- Part A: Elevation expiry across clock advance and service restart ---
    service
        .grant_elevation(
            actor.clone(),
            AccessTier::A2FullQuery,
            "incident correlation page 1".to_string(),
            Some(vec![7, 8]),
            t0,
            60_000,
        )
        .expect("persist A2 grant");

    // Page 1 at t0 + 10s succeeds.
    let page1 = service
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7, 8])
                .with_limit(2)
                .with_offset(0),
            t0 + 10_000,
        )
        .expect("page 1 succeeds before expiry");
    assert_eq!(page1.events.len(), 2);
    assert!(page1.has_more);
    assert_eq!(page1.effective_tier, AccessTier::A2FullQuery);

    // Simulate process restart by constructing a brand-new service instance and
    // advancing clock past TTL (t0 + 60_000ms).
    let restarted_after_expiry = AuthorizedRecorderService::new(cfg.clone());
    let page2_expired = restarted_after_expiry
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7, 8])
                .with_limit(2)
                .with_offset(2),
            t0 + 60_001,
        )
        .expect_err("page 2 after clock expiry must fail after restart");
    assert!(matches!(
        page2_expired,
        QueryError::ElevationRequired { .. }
    ));

    let export_expired = export_authorized(
        &restarted_after_expiry,
        &principal,
        &ExportRequest {
            format: ExportFormat::JsonLines,
            pane_ids: vec![7, 8],
            include_text: true,
            ..Default::default()
        },
        t0 + 60_002,
        DEFAULT_MAX_EXPORT_EVENTS,
    )
    .expect_err("cross-pane export after clock expiry must fail");
    assert!(matches!(
        export_expired,
        ExportError::ElevationRequired { .. }
    ));

    // --- Part B: Mid-pagination revocation across restart ---
    let t1 = t0 + 100_000;
    restarted_after_expiry
        .grant_elevation(
            actor.clone(),
            AccessTier::A2FullQuery,
            "second window before revoke".to_string(),
            Some(vec![7, 8]),
            t1,
            300_000,
        )
        .expect("persist fresh A2 grant");

    // Page 1 succeeds while grant is active.
    let page1_b = restarted_after_expiry
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7, 8])
                .with_limit(2)
                .with_offset(0),
            t1 + 5_000,
        )
        .expect("page 1 succeeds while fresh grant is active");
    assert_eq!(page1_b.events.len(), 2);

    // Revoke mid-pagination via a separate service instance (simulating another CLI process).
    let revoker = AuthorizedRecorderService::new(cfg.clone());
    assert!(
        revoker
            .revoke_elevation(&actor, t1 + 6_000)
            .expect("revoke active grant")
    );

    // Subsequent page 2 and export (even within original TTL and after restart) MUST be denied.
    let restarted_after_revoke = AuthorizedRecorderService::new(cfg);
    let page2_revoked = restarted_after_revoke
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7, 8])
                .with_limit(2)
                .with_offset(2),
            t1 + 7_000,
        )
        .expect_err("page 2 after mid-pagination revocation must fail");
    assert!(matches!(
        page2_revoked,
        QueryError::ElevationRequired { .. }
    ));

    let export_revoked = export_authorized(
        &restarted_after_revoke,
        &principal,
        &ExportRequest {
            format: ExportFormat::Csv,
            pane_ids: vec![7, 8],
            include_text: true,
            ..Default::default()
        },
        t1 + 8_000,
        DEFAULT_MAX_EXPORT_EVENTS,
    )
    .expect_err("export after revocation must fail");
    assert!(matches!(
        export_revoked,
        ExportError::ElevationRequired { .. }
    ));

    // Durable audit hash chain stays completely intact across restarts, expiry, and revocation.
    let report = restarted_after_revoke
        .verify_audit_chain()
        .expect("verify audit chain");
    assert!(report.chain_intact);
    let entries = restarted_after_revoke
        .read_audit_entries()
        .expect("read audit entries");
    let expired_entries: Vec<_> = entries
        .iter()
        .filter(|e| e.event_type == AuditEventType::AccessApprovalExpired)
        .collect();
    assert!(
        expired_entries.len() >= 2,
        "expected both ttl_expired and revoked audit records, got {}",
        expired_entries.len()
    );
}

#[test]
fn acceptance_3_distinct_outcomes_for_disabled_storage_unavailable_policy_reader_failure_and_empty_range()
 {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ft_dir = tmp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    let canary_unredacted = "CANARY_RAW_UNREDACTED_SECRET_PAYLOAD_9911";
    record_events_with_production_append_log(
        &recorder_dir,
        vec![make_recorded_event(
            "evt-canary-0",
            7,
            0,
            1_700_000_001_000,
            &format!("{canary_unredacted} token={SYNTHETIC_SECRET_TOKEN}"),
            RecorderRedactionLevel::Full,
        )],
    );

    let principal = PrincipalScope::new(ActorIdentity::new(ActorKind::Human, "operator-1"), "cli")
        .with_allowed_panes(vec![7]);
    let now_ms = 1_700_000_300_000;

    // 1. Legitimate empty range -> Ok with 0 events (and ExportError::NoMatchingEvents), distinct from errors.
    let healthy = AuthorizedRecorderService::new(AuthorizedRecorderConfig::from_ft_dir(
        &ft_dir,
        RecorderBackendKind::AppendLog,
    ));
    let empty_req = RecorderQueryRequest::for_panes(vec![7])
        .with_time_range(1_800_000_000_000, 1_800_000_010_000);
    let empty_resp = healthy
        .query(&principal, &empty_req, now_ms)
        .expect("legitimate empty range must succeed cleanly");
    assert_eq!(empty_resp.events.len(), 0);
    assert_eq!(empty_resp.total_count, 0);
    let empty_export = export_authorized(
        &healthy,
        &principal,
        &ExportRequest {
            format: ExportFormat::JsonLines,
            pane_ids: vec![7],
            time_range: Some(TimeRange {
                start_ms: 1_800_000_000_000,
                end_ms: 1_800_000_010_000,
            }),
            ..Default::default()
        },
        now_ms + 1,
        DEFAULT_MAX_EXPORT_EVENTS,
    )
    .expect_err("empty range export returns NoMatchingEvents");
    assert_eq!(empty_export, ExportError::NoMatchingEvents);

    // 2. Disabled storage (explicitly disabled flag AND unsupported frankensqlite backend).
    let mut disabled_cfg =
        AuthorizedRecorderConfig::from_ft_dir(&ft_dir, RecorderBackendKind::AppendLog);
    disabled_cfg.storage_enabled = false;
    let disabled_svc = AuthorizedRecorderService::new(disabled_cfg);
    let disabled_err = disabled_svc
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7]),
            now_ms + 2,
        )
        .expect_err("disabled storage must fail distinctly");
    assert_eq!(disabled_err.error_code(), "recorder.storage_disabled");
    assert!(
        !disabled_err
            .content_free_message()
            .contains(canary_unredacted)
    );

    let unsupported_backend_svc = AuthorizedRecorderService::new(
        AuthorizedRecorderConfig::from_ft_dir(&ft_dir, RecorderBackendKind::FrankenSqlite),
    );
    let unsupported_err = unsupported_backend_svc
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7]),
            now_ms + 3,
        )
        .expect_err("unsupported frankensqlite backend must fail as storage_disabled");
    assert_eq!(unsupported_err.error_code(), "recorder.storage_disabled");

    // 3. Unavailable policy dependency (config unavailable AND corrupt grants.json AND policy_dir is a file).
    let mut no_policy_cfg =
        AuthorizedRecorderConfig::from_ft_dir(&ft_dir, RecorderBackendKind::AppendLog);
    no_policy_cfg.policy_available = false;
    let no_policy_err = AuthorizedRecorderService::new(no_policy_cfg)
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7]),
            now_ms + 4,
        )
        .expect_err("unavailable policy must fail closed");
    assert_eq!(no_policy_err.error_code(), "recorder.policy_unavailable");

    let corrupt_policy_dir = tmp.path().join("corrupt-policy");
    std::fs::create_dir_all(&corrupt_policy_dir).unwrap();
    std::fs::write(corrupt_policy_dir.join("grants.json"), b"{not valid json").unwrap();
    let mut corrupt_policy_cfg =
        AuthorizedRecorderConfig::from_ft_dir(&ft_dir, RecorderBackendKind::AppendLog);
    corrupt_policy_cfg.policy_dir = corrupt_policy_dir;
    let corrupt_policy_err = AuthorizedRecorderService::new(corrupt_policy_cfg)
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7]),
            now_ms + 5,
        )
        .expect_err("corrupt grants.json must fail closed as policy_unavailable");
    assert_eq!(
        corrupt_policy_err.error_code(),
        "recorder.policy_unavailable"
    );
    assert!(
        !corrupt_policy_err
            .content_free_message()
            .contains(canary_unredacted)
    );

    // 4. Reader failure (corrupted frame in events.log containing raw unredacted canary).
    let bad_recorder_dir = tmp.path().join("bad-recorder-log");
    std::fs::create_dir_all(&bad_recorder_dir).unwrap();
    let bad_payload = format!("{{{canary_unredacted} {SYNTHETIC_SECRET_TOKEN} invalid json");
    let mut bad_frame = u32::try_from(bad_payload.len())
        .unwrap()
        .to_le_bytes()
        .to_vec();
    bad_frame.extend_from_slice(bad_payload.as_bytes());
    std::fs::write(bad_recorder_dir.join("events.log"), bad_frame).unwrap();

    let mut bad_reader_cfg =
        AuthorizedRecorderConfig::from_ft_dir(&ft_dir, RecorderBackendKind::AppendLog);
    bad_reader_cfg.recorder_dir = bad_recorder_dir;
    let reader_err = AuthorizedRecorderService::new(bad_reader_cfg)
        .query(
            &principal,
            &RecorderQueryRequest::for_panes(vec![7]),
            now_ms + 6,
        )
        .expect_err("corrupt recorder log must fail as reader_failed");
    assert_eq!(reader_err.error_code(), "recorder.reader_failed");
    let diag = reader_err.content_free_message();
    assert!(
        !diag.contains(canary_unredacted) && !diag.contains(SYNTHETIC_SECRET_TOKEN),
        "reader failure diagnostic leaked raw payload: {diag}"
    );

    // 5. Unsupported export surface stays explicitly disabled.
    let fmt_err = ExportFormat::parse_supported("raw").expect_err("raw format must be disabled");
    let refused = refuse_disabled_export_surface(
        &healthy,
        &principal,
        "raw",
        &fmt_err.content_free_message(),
        now_ms + 7,
    );
    assert_eq!(refused.error_code(), "recorder.export_surface_disabled");
}

#[cfg(feature = "mcp")]
#[test]
fn acceptance_1_and_2_mcp_wa_recorder_query_enforces_same_policy_and_revocation() {
    use frankenterm_core::config::Config;
    use frankenterm_core::cx::Cx;
    use frankenterm_core::mcp::build_server_with_db;
    use frankenterm_core::mcp_framework::{
        FrameworkLegacyContent, FrameworkTestClient, framework_create_memory_transport_pair,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let ft_dir = tmp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    record_events_with_production_append_log(&recorder_dir, synthetic_session_events());

    let db_path = ft_dir.join("ft.db");
    let mut config = Config::default();
    config.storage.recorder_backend = RecorderBackendKind::AppendLog;

    let (client_transport, server_transport) = framework_create_memory_transport_pair();
    let cfg_clone = config.clone();
    let db_clone = db_path.clone();
    std::thread::spawn(move || {
        let rt = RuntimeBuilder::current_thread()
            .build()
            .expect("mcp runtime");
        rt.block_on(async {
            let cx = Cx::current().expect("cx");
            let server = build_server_with_db(&cx, &cfg_clone, Some(db_clone))
                .await
                .expect("build mcp server");
            frankenterm_core::runtime_async::spawn_blocking(move || {
                server.run_transport_returning_with_cx(&cx, server_transport)
            })
            .await
            .expect("join transport")
            .expect("run transport");
        });
    });

    let mut client = FrameworkTestClient::new(client_transport, Cx::for_testing());
    client.initialize().expect("init mcp client");

    let extract_json = |contents: Vec<FrameworkLegacyContent>| -> serde_json::Value {
        match contents.into_iter().next().expect("content") {
            FrameworkLegacyContent::Text { text, .. } => {
                serde_json::from_str(&text).expect("valid json")
            }
            other => panic!("unexpected MCP content: {other:?}"),
        }
    };

    let now_ms = 1_700_000_500_000u64;

    // 1. Metadata-only MCP query returns stable IDs with zero text.
    let meta_env = extract_json(
        client
            .call_tool(
                "wa.recorder_query",
                serde_json::json!({
                    "principal": "mcp-meta-1",
                    "metadata_only": true,
                    "allowed_pane_ids": [7],
                    "pane_ids": [7],
                    "now_ms": now_ms
                }),
            )
            .expect("call wa.recorder_query metadata_only"),
    );
    assert_eq!(meta_env["ok"], true);
    let meta_events = meta_env["data"]["response"]["events"].as_array().unwrap();
    assert_eq!(meta_events.len(), 4);
    assert!(meta_events.iter().all(|e| e.get("text").is_none()));

    // 2. Text-authorized MCP query returns identical IDs with scrubbed/redacted sensitive text.
    let text_env = extract_json(
        client
            .call_tool(
                "wa.recorder_query",
                serde_json::json!({
                    "principal": "mcp-text-1",
                    "allowed_pane_ids": [7],
                    "pane_ids": [7],
                    "include_text": true,
                    "now_ms": now_ms + 1
                }),
            )
            .expect("call wa.recorder_query text"),
    );
    assert_eq!(text_env["ok"], true);
    let text_events = text_env["data"]["response"]["events"].as_array().unwrap();
    assert_eq!(text_events.len(), 4);
    for (m, t) in meta_events.iter().zip(text_events.iter()) {
        assert_eq!(m["event_id"], t["event_id"]);
    }
    assert!(
        !text_events[1]["text"]
            .as_str()
            .unwrap()
            .contains(SYNTHETIC_SECRET_TOKEN)
    );
    assert_eq!(text_events[1]["redacted"], true);

    // 3. Cross-pane MCP query needs A2 elevation; grant via AuthorizedRecorderService,
    // read page 1, revoke via durable store, confirm page 2 fails immediately.
    let svc = AuthorizedRecorderService::new(AuthorizedRecorderConfig::from_ft_dir(
        &ft_dir,
        RecorderBackendKind::AppendLog,
    ));
    let mcp_actor = ActorIdentity::new(ActorKind::Mcp, "mcp-paged-1");
    svc.grant_elevation(
        mcp_actor.clone(),
        AccessTier::A2FullQuery,
        "mcp paged read".to_string(),
        Some(vec![7, 8]),
        now_ms + 10,
        60_000,
    )
    .expect("grant MCP A2");

    let page1_env = extract_json(
        client
            .call_tool(
                "wa.recorder_query",
                serde_json::json!({
                    "principal": "mcp-paged-1",
                    "allowed_pane_ids": [7, 8],
                    "pane_ids": [7, 8],
                    "limit": 2,
                    "offset": 0,
                    "now_ms": now_ms + 20
                }),
            )
            .expect("mcp page 1"),
    );
    assert_eq!(page1_env["ok"], true);
    assert_eq!(
        page1_env["data"]["response"]["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Revoke durably mid-pagination.
    assert!(svc.revoke_elevation(&mcp_actor, now_ms + 30).unwrap());

    let page2_env = extract_json(
        client
            .call_tool(
                "wa.recorder_query",
                serde_json::json!({
                    "principal": "mcp-paged-1",
                    "allowed_pane_ids": [7, 8],
                    "pane_ids": [7, 8],
                    "limit": 2,
                    "offset": 2,
                    "now_ms": now_ms + 40
                }),
            )
            .expect("mcp page 2 after revoke"),
    );
    assert_eq!(page2_env["ok"], false);
    assert!(
        page2_env["error"]
            .as_str()
            .unwrap_or("")
            .contains("recorder.elevation_required"),
        "expected elevation_required error after revocation, got: {page2_env}"
    );

    // Durable audit chain verifies cleanly across all MCP calls.
    let report = svc.verify_audit_chain().expect("verify audit chain");
    assert!(report.chain_intact);
    assert!(report.total_entries >= 5);
}
