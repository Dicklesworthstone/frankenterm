//! End-to-end verification for the post-incident regression artifact pipeline (GH #175).
//!
//! Covers all three acceptance checks:
//! 1. Isolated incident with a known failing decision -> production operational
//!    path publishes a sanitized, minimized, replayable corpus entry ->
//!    replaying the corpus entry demonstrates the failing baseline and the
//!    expected corrected counterfactual outcome.
//! 2. Dry-run path (`execute_pipeline`) and operational run with external
//!    integrations disabled -> zero external writes, neither reports real
//!    delivery, and sensitive fixture markers are scrubbed before publication.
//! 3. Interruption after artifact persistence and again after controlled
//!    tracker acceptance -> resume completes without duplicate artifacts or
//!    duplicate tracker issues, while keeping denied, failed, and unknown
//!    notification outcomes visible and preserving the usable artifact.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use frankenterm_core_replay::replay_artifact_registry::{ArtifactManifest, ArtifactRegistry};
use frankenterm_core_replay::replay_post_incident::{
    DisabledNotifierAdapter, ExternalIntegrationPolicy, FileLedgerTrackerAdapter,
    FileSinkNotifierAdapter, IncidentNotifierAdapter, IncidentTrackerAdapter,
    IntegrationAuthorization, MinimizationPolicy, NotificationOutcome, NotificationReceipt,
    NotificationRequest, OperationalPipelineConfig, PipelineStep, PostIncidentInput,
    SanitizationPolicy, TrackerCreateRequest, TrackerOutcome, TrackerReceipt,
    execute_operational_pipeline, execute_pipeline, load_run_state,
    replay_corpus_entry_with_override,
};
use frankenterm_core_replay_types::replay_decision_graph::{DecisionEvent, DecisionType};
use serde_json::json;

const SENSITIVE_TOKEN_MARKER: &str = "FIXTURE_SENSITIVE_MARKER_9F2A7C";
const BUILTIN_SECRET_MARKER: &str = "sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyz1234567890";

fn build_incident_recording(path: &Path) -> Vec<DecisionEvent> {
    let unrelated_pane_event = DecisionEvent::new(
        DecisionType::PatternMatch,
        99,
        "unrelated.noise.rule",
        "rule=unrelated_noise;v=1",
        "unrelated background output",
        json!({"action": "noop"}),
        Some("evt-noise-0".to_string()),
        Some(0.5),
        1_000,
    );

    let mut trigger = DecisionEvent::new(
        DecisionType::PatternMatch,
        7,
        "rate_limit.detect",
        "rule=rate_limit_detect;v=1",
        &format!(
            "pane=7 token={SENSITIVE_TOKEN_MARKER} key={BUILTIN_SECRET_MARKER} hit 429 rate limit"
        ),
        json!({"matched": true}),
        Some(format!("parent-{SENSITIVE_TOKEN_MARKER}")),
        Some(0.99),
        2_000,
    );
    trigger.wall_clock_ms = 1_700_000_001;
    trigger.replay_run_id = format!("transient-{SENSITIVE_TOKEN_MARKER}");

    let mut failing = DecisionEvent::new(
        DecisionType::PolicyDecision,
        7,
        "policy.rate_limit.retry",
        "policy=retry_immediately;max_retries=100",
        &format!("retrying immediately with leaked {SENSITIVE_TOKEN_MARKER}"),
        json!({"decision": "allow_unbounded_retry", "backoff_ms": 0}),
        Some(format!("parent-{SENSITIVE_TOKEN_MARKER}")),
        Some(0.95),
        2_050,
    );
    failing.triggered_by = Some(1);
    failing.wall_clock_ms = 1_700_000_002;
    failing.replay_run_id = "transient-run-42".to_string();

    let trailing_unrelated = DecisionEvent::new(
        DecisionType::PatternMatch,
        42,
        "other.pane.heartbeat",
        "rule=heartbeat;v=1",
        "heartbeat ok",
        Some("evt-hb-1".to_string()).map_or_else(|| json!({}), |_| json!({"alive": true})),
        Some("evt-hb-1".to_string()),
        Some(1.0),
        9_000,
    );

    let events = vec![unrelated_pane_event, trigger, failing, trailing_unrelated];
    fs::write(path, serde_json::to_vec_pretty(&events).unwrap()).unwrap();
    events
}

fn write_fix_override(path: &Path, baseline_def_hash: &str) {
    let override_toml = format!(
        r#"[meta]
name = "fix-rate-limit-backoff"
description = "Replace unbounded immediate retry with bounded exponential backoff"
author = "incident-responder"

[[policy_overrides]]
policy_id = "policy.rate_limit.retry"
action = "replace"
new_rules = "policy=bounded_backoff;min_backoff_ms=5000;max_retries=3"
expected_original_hash = "{baseline_def_hash}"
"#
    );
    fs::write(path, override_toml).unwrap();
}

struct CountingTracker {
    calls: AtomicUsize,
    inner: FileLedgerTrackerAdapter,
}

impl CountingTracker {
    fn new(ledger_path: &Path) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            inner: FileLedgerTrackerAdapter::new(ledger_path),
        }
    }
}

impl IncidentTrackerAdapter for CountingTracker {
    fn adapter_name(&self) -> &'static str {
        "counting_file_ledger"
    }

    fn create_or_reconcile(&self, request: &TrackerCreateRequest, now_ms: u64) -> TrackerReceipt {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.create_or_reconcile(request, now_ms)
    }
}

struct FixedOutcomeNotifier {
    calls: AtomicUsize,
    outcome: NotificationOutcome,
}

impl FixedOutcomeNotifier {
    fn new(outcome: NotificationOutcome) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcome,
        }
    }
}

impl IncidentNotifierAdapter for FixedOutcomeNotifier {
    fn adapter_name(&self) -> &'static str {
        "controlled_notifier"
    }

    fn notify(&self, _request: &NotificationRequest, now_ms: u64) -> NotificationReceipt {
        self.calls.fetch_add(1, Ordering::SeqCst);
        NotificationReceipt {
            adapter: self.adapter_name().to_string(),
            outcome: self.outcome.clone(),
            recorded_at_ms: now_ms,
        }
    }
}

#[test]
fn acceptance_1_operational_pipeline_publishes_verifiable_replayable_corpus_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let recording_path = tmp.path().join("inc-175.ftreplay");
    let override_path = tmp.path().join("fix-175.ftoverride");
    let corpus_dir = tmp.path().join("corpus");
    let tracker_ledger = tmp.path().join("tracker-ledger.json");
    let notify_sink = tmp.path().join("notify-sink.json");

    let original_events = build_incident_recording(&recording_path);
    let failing_def_hash = &original_events[2].definition_hash;
    write_fix_override(&override_path, failing_def_hash);

    let input = PostIncidentInput {
        incident_id: "INC-175-ALPHA".into(),
        recording_path: recording_path.display().to_string(),
        severity: Some("high".into()),
        description: Some("Unbounded immediate retry on 429".into()),
        resolved_at: Some("2026-12-16T00:00:00Z".into()),
        webhook_url: None,
    };

    let mut cfg = OperationalPipelineConfig::new(&corpus_dir, 1_700_000_100);
    cfg.sanitization = SanitizationPolicy {
        redact_builtin_secrets: true,
        sensitive_markers: vec![SENSITIVE_TOKEN_MARKER.to_string()],
        scrub_transient_fields: true,
    };
    cfg.minimization = MinimizationPolicy {
        failing_rule_ids: vec!["policy.rate_limit.retry".to_string()],
        context_window: 0,
        max_events: None,
    };
    cfg.expected_override_path = Some(override_path.clone());
    cfg.integration_policy = ExternalIntegrationPolicy {
        tracker: IntegrationAuthorization::Authorized,
        notifier: IntegrationAuthorization::Authorized,
    };

    let tracker = FileLedgerTrackerAdapter::new(&tracker_ledger);
    let notifier = FileSinkNotifierAdapter::new(&notify_sink);
    let result = execute_operational_pipeline(&input, &cfg, &tracker, &notifier);

    assert!(result.pipeline.success, "pipeline failed: {result:?}");
    assert!(!result.pipeline.simulated);
    assert!(result.pipeline.real_delivery);
    assert!(result.artifact_usable);
    assert_eq!(result.override_verified, Some(true));
    assert_eq!(result.original_event_count, 4);
    assert_eq!(
        result.minimized_event_count, 2,
        "minimization must keep failing decision + causal trigger and drop unrelated panes"
    );
    assert!(result.redactions_applied > 0);

    let rel_path = result.artifact_rel_path.as_deref().unwrap();
    let full_path = corpus_dir.join(rel_path);
    let persisted_raw = fs::read_to_string(&full_path).unwrap();
    assert!(
        !persisted_raw.contains(SENSITIVE_TOKEN_MARKER),
        "sensitive fixture marker leaked into persisted artifact"
    );
    assert!(
        !persisted_raw.contains(BUILTIN_SECRET_MARKER),
        "built-in secret token leaked into persisted artifact"
    );

    // Replay the persisted corpus artifact independently and prove failing
    // baseline vs expected corrected outcome.
    let replayed =
        replay_corpus_entry_with_override(&corpus_dir, rel_path, &override_path).unwrap();
    assert!(replayed.detail.file_exists);
    assert!(replayed.detail.integrity_ok);
    assert_eq!(
        replayed.detail.entry.sha256,
        result.artifact_sha256.unwrap()
    );
    assert_eq!(replayed.baseline_events.len(), 2);
    assert!(
        replayed
            .baseline_events
            .iter()
            .any(|ev| ev.rule_id == "policy.rate_limit.retry"
                && ev.definition_hash == *failing_def_hash),
        "baseline corpus entry must preserve the failing decision"
    );
    assert_eq!(
        replayed.counterfactual.replay.summary.overridden_replaced,
        1
    );
    assert_eq!(
        replayed
            .counterfactual
            .replay
            .summary
            .unmatched_override_count,
        0
    );
    assert_eq!(
        replayed
            .counterfactual
            .replay
            .summary
            .external_actions_executed,
        0
    );
}

#[test]
fn acceptance_2_dry_run_and_disabled_integrations_never_write_externally_or_claim_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    let recording_path = tmp.path().join("inc-dry.ftreplay");
    let corpus_dir = tmp.path().join("corpus-disabled");
    let tracker_ledger = tmp.path().join("must-not-exist-ledger.json");
    let notify_sink = tmp.path().join("must-not-exist-sink.json");
    build_incident_recording(&recording_path);

    let input = PostIncidentInput {
        incident_id: "INC-175-DRY".into(),
        recording_path: recording_path.display().to_string(),
        severity: Some("medium".into()),
        description: Some("Dry-run and disabled integration proof".into()),
        resolved_at: None,
        webhook_url: Some("https://example.invalid/webhook".into()),
    };

    // 1. Dry-run path: visibly simulated, zero corpus writes, zero real delivery.
    let dry = execute_pipeline(&input);
    assert!(dry.success);
    assert!(dry.simulated);
    assert!(!dry.real_delivery);
    assert!(
        !corpus_dir.exists(),
        "dry-run must not create corpus directory"
    );
    assert!(!tracker_ledger.exists());
    assert!(!notify_sink.exists());

    // 2. Operational path with both external integrations disabled: publishes
    // sanitized artifact locally, never invokes external adapters, and never
    // reports real delivery.
    let mut cfg = OperationalPipelineConfig::new(&corpus_dir, 1_700_000_200);
    cfg.sanitization.sensitive_markers = vec![SENSITIVE_TOKEN_MARKER.to_string()];
    cfg.integration_policy = ExternalIntegrationPolicy {
        tracker: IntegrationAuthorization::Disabled,
        notifier: IntegrationAuthorization::Disabled,
    };

    let tracker = CountingTracker::new(&tracker_ledger);
    let notifier = FixedOutcomeNotifier::new(NotificationOutcome::Delivered {
        destination: "unexpected".into(),
        receipt_id: "unexpected".into(),
    });
    let res = execute_operational_pipeline(&input, &cfg, &tracker, &notifier);

    assert!(res.pipeline.success);
    assert!(!res.pipeline.simulated);
    assert!(
        !res.pipeline.real_delivery,
        "disabled integrations must never report real delivery"
    );
    assert!(res.artifact_usable);
    assert_eq!(tracker.calls.load(Ordering::SeqCst), 0);
    assert_eq!(notifier.calls.load(Ordering::SeqCst), 0);
    assert!(!tracker_ledger.exists());
    assert!(!notify_sink.exists());
    assert!(matches!(
        res.tracker_receipt.as_ref().map(|r| &r.outcome),
        Some(TrackerOutcome::Disabled { .. })
    ));
    assert!(matches!(
        res.notification_receipt.as_ref().map(|r| &r.outcome),
        Some(NotificationOutcome::Disabled { .. })
    ));

    let persisted = fs::read_to_string(res.artifact_full_path.as_deref().unwrap()).unwrap();
    assert!(!persisted.contains(SENSITIVE_TOKEN_MARKER));
    assert!(!persisted.contains(BUILTIN_SECRET_MARKER));
}

#[test]
fn acceptance_3_interrupt_resume_deduplicates_artifacts_and_issues_and_surfaces_notify_failures() {
    let tmp = tempfile::tempdir().unwrap();
    let recording_path = tmp.path().join("inc-resume.ftreplay");
    let corpus_dir = tmp.path().join("corpus-resume");
    let tracker_ledger = tmp.path().join("tracker-ledger.json");
    build_incident_recording(&recording_path);

    let input = PostIncidentInput {
        incident_id: "INC-175-RESUME".into(),
        recording_path: recording_path.display().to_string(),
        severity: Some("high".into()),
        description: Some("Interrupt/resume idempotency check".into()),
        resolved_at: None,
        webhook_url: Some("https://example.invalid/notify".into()),
    };

    let tracker = CountingTracker::new(&tracker_ledger);
    let disabled_notifier = DisabledNotifierAdapter;

    // Pass 1: interrupt immediately after artifact persistence (HarvestArtifact).
    let mut cfg1 = OperationalPipelineConfig::new(&corpus_dir, 1_700_000_300);
    cfg1.sanitization.sensitive_markers = vec![SENSITIVE_TOKEN_MARKER.to_string()];
    cfg1.minimization.failing_rule_ids = vec!["policy.rate_limit.retry".to_string()];
    cfg1.integration_policy = ExternalIntegrationPolicy {
        tracker: IntegrationAuthorization::Authorized,
        notifier: IntegrationAuthorization::Authorized,
    };
    cfg1.interrupt_after = Some(PipelineStep::HarvestArtifact);

    let run1 = execute_operational_pipeline(&input, &cfg1, &tracker, &disabled_notifier);
    assert!(run1.interrupted);
    assert!(!run1.pipeline.success);
    assert!(run1.artifact_usable);
    assert_eq!(tracker.calls.load(Ordering::SeqCst), 0);
    let first_rel_path = run1.artifact_rel_path.clone().unwrap();
    let first_sha = run1.artifact_sha256.clone().unwrap();

    // Pass 2: resume, complete registration + tracker acceptance, interrupt right
    // after CreateBead before notification.
    let mut cfg2 = cfg1.clone();
    cfg2.now_ms = 1_700_000_310;
    cfg2.interrupt_after = Some(PipelineStep::CreateBead);

    let run2 = execute_operational_pipeline(&input, &cfg2, &tracker, &disabled_notifier);
    assert!(run2.resumed_from_checkpoint);
    assert!(run2.interrupted);
    assert!(run2.artifact_usable);
    assert_eq!(
        run2.artifact_rel_path.as_deref(),
        Some(first_rel_path.as_str())
    );
    assert_eq!(run2.artifact_sha256.as_deref(), Some(first_sha.as_str()));
    assert_eq!(tracker.calls.load(Ordering::SeqCst), 1);
    let accepted_issue_id = run2
        .tracker_receipt
        .as_ref()
        .and_then(TrackerReceipt::issue_id)
        .expect("tracker accepted issue")
        .to_string();

    // Pass 3a/3b/3c: resume with Denied, Failed, and Unknown notification
    // outcomes -> ZERO duplicate artifacts, ZERO duplicate tracker calls/issues,
    // usable artifact preserved, and every non-delivered notification status
    // stays explicitly visible.
    let cases = [
        (
            IntegrationAuthorization::Denied {
                reason: "policy denied external webhook".into(),
            },
            NotificationOutcome::Denied {
                reason: "policy denied external webhook".into(),
            },
            0usize,
        ),
        (
            IntegrationAuthorization::Authorized,
            NotificationOutcome::Failed {
                reason: "HTTP 503 upstream".into(),
            },
            1usize,
        ),
        (
            IntegrationAuthorization::Authorized,
            NotificationOutcome::Unknown {
                reason: "connection reset after send".into(),
            },
            1usize,
        ),
    ];

    for (idx, (notify_auth, expected_outcome, expected_notifier_calls)) in
        cases.into_iter().enumerate()
    {
        let mut cfg_n = cfg1.clone();
        cfg_n.now_ms = 1_700_000_400 + (idx as u64) * 10;
        cfg_n.interrupt_after = None;
        cfg_n.integration_policy.notifier = notify_auth;

        let notifier = FixedOutcomeNotifier::new(expected_outcome.clone());
        let run_n = execute_operational_pipeline(&input, &cfg_n, &tracker, &notifier);

        assert!(run_n.resumed_from_checkpoint);
        assert!(!run_n.interrupted);
        assert!(
            !run_n.pipeline.success,
            "non-delivered notification must not masquerade as full pipeline success"
        );
        assert!(
            run_n.artifact_usable,
            "downstream notification failure must preserve the usable corpus artifact"
        );
        assert_eq!(
            tracker.calls.load(Ordering::SeqCst),
            1,
            "resume after tracker acceptance must never invoke tracker a second time"
        );
        assert_eq!(
            notifier.calls.load(Ordering::SeqCst),
            expected_notifier_calls
        );
        assert_eq!(
            run_n
                .tracker_receipt
                .as_ref()
                .and_then(TrackerReceipt::issue_id),
            Some(accepted_issue_id.as_str())
        );
        assert_eq!(
            run_n.notification_receipt.as_ref().map(|r| &r.outcome),
            Some(&expected_outcome)
        );
    }

    // Verify manifest has exactly ONE entry and incident directory has ONE file.
    let manifest_toml = fs::read_to_string(corpus_dir.join("manifest.toml")).unwrap();
    let manifest = ArtifactManifest::from_toml(&manifest_toml).unwrap();
    assert_eq!(manifest.artifacts.len(), 1);
    let registry = ArtifactRegistry::new(manifest, corpus_dir.clone());
    assert!(registry.validate().is_empty());

    let incident_files: Vec<_> = fs::read_dir(corpus_dir.join("incidents"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(incident_files.len(), 1);

    // Verify tracker ledger has exactly ONE issue entry.
    let ledger_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&tracker_ledger).unwrap()).unwrap();
    assert_eq!(ledger_json["entries"].as_object().unwrap().len(), 1);

    // Verify retry checkpoint still exists on disk and reflects the preserved state.
    let saved_state = load_run_state(&corpus_dir, "INC-175-RESUME")
        .unwrap()
        .expect("checkpoint persisted");
    assert!(saved_state.harvested);
    assert!(saved_state.validated);
    assert!(saved_state.registered);
    assert_eq!(
        saved_state
            .tracker_receipt
            .as_ref()
            .and_then(TrackerReceipt::issue_id),
        Some(accepted_issue_id.as_str())
    );
    assert!(matches!(
        saved_state
            .notification_receipt
            .as_ref()
            .map(|r| &r.outcome),
        Some(NotificationOutcome::Unknown { .. })
    ));

    // Final resume with a real authorized sink confirms delivery once without
    // duplicating artifacts or tracker issues.
    let sink_path = tmp.path().join("final-sink.json");
    let final_notifier = FileSinkNotifierAdapter::new(&sink_path);
    let mut cfg_final = cfg1;
    cfg_final.now_ms = 1_700_000_500;
    cfg_final.interrupt_after = None;
    let final_run = execute_operational_pipeline(&input, &cfg_final, &tracker, &final_notifier);
    assert!(final_run.pipeline.success);
    assert!(final_run.pipeline.real_delivery);
    assert_eq!(tracker.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        final_run.notification_receipt.as_ref().map(|r| &r.outcome),
        Some(NotificationOutcome::Delivered { .. })
    ));

    // Re-running once more is a complete idempotent no-op.
    let rerun = execute_operational_pipeline(&input, &cfg_final, &tracker, &final_notifier);
    assert!(rerun.pipeline.success);
    assert_eq!(tracker.calls.load(Ordering::SeqCst), 1);
}
