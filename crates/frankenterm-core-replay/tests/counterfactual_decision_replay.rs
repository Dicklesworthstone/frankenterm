//! End-to-end acceptance tests for isolated counterfactual `.ftoverride`
//! decision replay (ft-l4nnf / Dicklesworthstone/frankenterm#174).
//!
//! Covers all three acceptance criteria without mocks:
//! 1. Capture a multi-pane decision history through the product (`CaptureAdapter`
//!    and `CollectingCaptureSink`), extract it, and replay without changes,
//!    verifying identical decisions, stable ordering, and zero external actions
//!    (plus fail-closed rejection of `LiveBarrier` and active `SimulationGuard`).
//! 2. Apply single pattern, workflow, and policy overrides in separate runs —
//!    verifying the exact first changed decision, downstream causal propagation
//!    (both modification and suppression), and explicitly untouched decisions.
//! 3. Exercise mismatched source identity / rule hashes, unmatched overrides,
//!    truncated history (recorder sequence gaps, torn JSONL, dangling triggers,
//!    count shortfall), and budget exhaustion — verifying explicit failure or
//!    explicit incomplete coverage while proving the baseline remains unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use frankenterm_core::recording::RecorderEventSource;
use frankenterm_core::replay_capture::{CaptureAdapter, CaptureConfig, CollectingCaptureSink};
use frankenterm_core_replay::replay_cli::{DiffRunner, ReplayExitCode, ReplayOutputMode};
use frankenterm_core_replay::replay_counterfactual::{
    COUNTERFACTUAL_DECISION_REPLAY_SCHEMA_VERSION, CounterfactualDecisionReplay,
    CounterfactualReplayError, CounterfactualReplayOptions, DecisionReplayStatus, OverrideAction,
    OverridePackageLoader, canonical_decision_stream_hash, extract_decisions_from_recorder_events,
    parse_baseline_decision_stream,
};
use frankenterm_core_replay::replay_decision_diff::{DivergenceType, EquivalenceLevel, RootCause};
use frankenterm_core_replay::replay_guardrails::LimitViolation;
use frankenterm_core_replay::replay_report::ReportMeta;
use frankenterm_core_replay::replay_side_effect_barrier::{
    EffectOutcome, EffectRequest, LiveBarrier, ReplayBarrier, SideEffectBarrier, SideEffectLog,
};
use frankenterm_core_replay_types::replay_decision_graph::{DecisionEvent, DecisionType};
use frankenterm_core_replay_types::simulation_guard::SimulationGuard;

/// Build and capture a realistic 5-decision history across two panes through
/// the real `CaptureAdapter` + `CollectingCaptureSink` product capture path:
///
/// Pane 11 causal chain:
///   [0] PatternMatch   `codex.usage.reached`         (root)
///   [1] WorkflowStep   `handle_usage_limit.refresh`  (triggered_by = Some(0))
///   [2] PolicyDecision `policy.auto_rotate_account`  (triggered_by = Some(1))
///
/// Pane 22 independent chain (must remain untouched when pane 11 is overridden):
///   [3] PatternMatch   `build.error.linker`          (root)
///   [4] WorkflowStep   `notify_build_failure.alert`  (triggered_by = Some(3))
fn capture_product_decision_history() -> (
    Vec<frankenterm_core::recording::RecorderEvent>,
    Vec<DecisionEvent>,
) {
    let sink = Arc::new(CollectingCaptureSink::new());
    let sink_dyn: Arc<dyn frankenterm_core::replay_capture::CaptureSink> = sink.clone();
    let adapter = CaptureAdapter::new(
        sink_dyn,
        CaptureConfig {
            session_id: Some("sess-counterfactual-174".to_string()),
            ..CaptureConfig::default()
        },
    )
    .expect("create capture adapter");

    let d0 = DecisionEvent::new(
        DecisionType::PatternMatch,
        11,
        "codex.usage.reached",
        "pattern = 'Usage limit reached'; threshold = 1",
        "pane=11\nUsage limit reached. Resets in 2h.",
        serde_json::json!({"matched": true, "severity": "warning"}),
        None,
        Some(0.99),
        10_000,
    );

    let mut d1 = DecisionEvent::new(
        DecisionType::WorkflowStep,
        11,
        "handle_usage_limit.refresh",
        "steps = ['pause_agent', 'rotate_account']",
        "trigger=codex.usage.reached;pane=11",
        serde_json::json!({"step": "rotate_account", "status": "queued"}),
        None,
        Some(1.0),
        10_050,
    );
    d1.triggered_by = Some(0);

    let mut d2 = DecisionEvent::new(
        DecisionType::PolicyDecision,
        11,
        "policy.auto_rotate_account",
        "allow_auto_rotate = true; max_rotations = 3",
        "workflow=handle_usage_limit.refresh;pane=11",
        serde_json::json!({"decision": "allow", "reason": "within_budget"}),
        None,
        Some(1.0),
        10_100,
    );
    d2.triggered_by = Some(1);

    let d3 = DecisionEvent::new(
        DecisionType::PatternMatch,
        22,
        "build.error.linker",
        "pattern = 'undefined reference'; severity = 'error'",
        "pane=22\nerror: undefined reference to `foo`",
        serde_json::json!({"matched": true, "severity": "error"}),
        None,
        Some(0.95),
        10_200,
    );

    let mut d4 = DecisionEvent::new(
        DecisionType::WorkflowStep,
        22,
        "notify_build_failure.alert",
        "steps = ['emit_build_alert']",
        "trigger=build.error.linker;pane=22",
        serde_json::json!({"step": "emit_build_alert", "status": "queued"}),
        None,
        Some(1.0),
        10_250,
    );
    d4.triggered_by = Some(3);

    for (idx, decision) in [d0, d1, d2, d3, d4].into_iter().enumerate() {
        adapter
            .capture_decision(
                RecorderEventSource::WorkflowEngine,
                Some(format!("corr-{idx}")),
                decision,
            )
            .expect("capture_decision should succeed");
    }

    let recorder_events = sink.recorder_events();
    let extracted = extract_decisions_from_recorder_events(&recorder_events);
    assert!(
        extracted.truncation_reasons.is_empty(),
        "clean capture must have zero truncation reasons: {:?}",
        extracted.truncation_reasons
    );
    assert_eq!(extracted.decisions.len(), 5);
    assert_eq!(
        extracted.source_session_ids,
        vec!["sess-counterfactual-174".to_string()]
    );
    (recorder_events, extracted.decisions)
}

fn assert_decisions_equal_ignoring_transient(left: &[DecisionEvent], right: &[DecisionEvent]) {
    assert_eq!(left.len(), right.len());
    for (idx, (a, b)) in left.iter().zip(right.iter()).enumerate() {
        assert_eq!(
            a.decision_type, b.decision_type,
            "index {idx} decision_type"
        );
        assert_eq!(a.pane_id, b.pane_id, "index {idx} pane_id");
        assert_eq!(a.timestamp_ms, b.timestamp_ms, "index {idx} timestamp_ms");
        assert_eq!(a.rule_id, b.rule_id, "index {idx} rule_id");
        assert_eq!(
            a.definition_hash, b.definition_hash,
            "index {idx} definition_hash"
        );
        assert_eq!(a.input_hash, b.input_hash, "index {idx} input_hash");
        assert_eq!(a.output_hash, b.output_hash, "index {idx} output_hash");
        assert_eq!(a.triggered_by, b.triggered_by, "index {idx} triggered_by");
        assert_eq!(a.overrides, b.overrides, "index {idx} overrides");
    }
}

/// Barrier wrapper proving `SimulationGuard::is_active()` is held throughout
/// counterfactual replay while still delegating to `ReplayBarrier`.
struct GuardAssertingBarrier {
    inner: ReplayBarrier,
    saw_guard_active: AtomicBool,
}

impl GuardAssertingBarrier {
    fn new() -> Self {
        Self {
            inner: ReplayBarrier::new(),
            saw_guard_active: AtomicBool::new(false),
        }
    }
}

impl SideEffectBarrier for GuardAssertingBarrier {
    fn process(&self, request: &EffectRequest) -> EffectOutcome {
        assert!(
            SimulationGuard::is_active(),
            "SimulationGuard must be active during every barrier interception"
        );
        self.saw_guard_active.store(true, Ordering::SeqCst);
        self.inner.process(request)
    }

    fn log(&self) -> Option<&SideEffectLog> {
        self.inner.log()
    }

    fn mode_name(&self) -> &'static str {
        self.inner.mode_name()
    }
}

// ============================================================================
// Acceptance Test 1: Capture through product & replay without changes
// ============================================================================

#[test]
fn acceptance_1_captured_history_replays_identically_with_zero_external_actions() {
    let (recorder_events, baseline) = capture_product_decision_history();
    let baseline_hash = canonical_decision_stream_hash(&baseline);

    // Also verify JSONL roundtrip of real RecorderEvents through parse_baseline_decision_stream.
    let recorder_jsonl: String = recorder_events
        .iter()
        .map(|ev| serde_json::to_string(ev).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let reparsed = parse_baseline_decision_stream(&recorder_jsonl, false)
        .expect("recorder JSONL should parse cleanly");
    assert!(reparsed.truncation_reasons.is_empty());
    assert_eq!(
        canonical_decision_stream_hash(&reparsed.decisions),
        baseline_hash
    );

    // Empty .ftoverride package pinned to exact baseline artifact + canonical stream hash.
    let empty_toml = format!(
        r#"
[meta]
name = "noop-baseline-rehearsal"
description = "Replay captured baseline with no overrides"
base_artifact = "captures/session-174.ftreplay"
base_stream_hash = "{baseline_hash}"
"#
    );
    let pkg = OverridePackageLoader::load(&empty_toml).expect("empty package loads");
    assert!(pkg.is_empty());

    let barrier = GuardAssertingBarrier::new();
    let options = CounterfactualReplayOptions {
        source_artifact: Some("captures/session-174.ftreplay".to_string()),
        expected_baseline_stream_hash: Some(baseline_hash.clone()),
        ..CounterfactualReplayOptions::default()
    };

    let result = CounterfactualDecisionReplay::replay(&baseline, &pkg, &barrier, &options)
        .expect("unchanged baseline replay must succeed");

    assert!(
        barrier.saw_guard_active.load(Ordering::SeqCst),
        "barrier must have observed active SimulationGuard"
    );
    assert_eq!(
        result.schema_version,
        COUNTERFACTUAL_DECISION_REPLAY_SCHEMA_VERSION
    );
    assert_eq!(result.baseline_stream_hash, baseline_hash);
    assert_eq!(result.candidate_stream_hash, baseline_hash);
    assert_eq!(result.first_changed_decision, None);
    assert_eq!(result.summary.total_baseline, 5);
    assert_eq!(result.summary.total_candidate, 5);
    assert_eq!(result.summary.evaluated, 5);
    assert_eq!(result.summary.unchanged, 5);
    assert_eq!(result.summary.overridden_replaced, 0);
    assert_eq!(result.summary.overridden_disabled, 0);
    assert_eq!(result.summary.downstream_modified, 0);
    assert_eq!(result.summary.downstream_suppressed, 0);
    assert_eq!(result.summary.skipped, 0);
    assert_eq!(result.summary.indeterminate, 0);
    assert!(result.summary.coverage_complete);
    assert_eq!(result.summary.external_actions_executed, 0);
    assert_eq!(result.summary.side_effects_intercepted, 6); // 1 probe + 5 decisions
    assert_eq!(result.side_effect_barrier_mode, "replay");
    assert_eq!(result.side_effects.len(), 6);
    assert!(result.substitutions.is_empty());
    assert!(result.diff.summary.is_empty());
    assert!(result.diff.is_equivalent(EquivalenceLevel::L2));

    // Stable ordering and identical decision hashes.
    assert_decisions_equal_ignoring_transient(&baseline, &result.candidate_decisions);
    for (idx, rec) in result.per_decision.iter().enumerate() {
        assert_eq!(rec.baseline_index, idx);
        assert_eq!(rec.candidate_index, Some(idx));
        assert_eq!(rec.status, DecisionReplayStatus::Unchanged);
        assert_eq!(
            rec.candidate_definition_hash.as_deref(),
            Some(rec.baseline_definition_hash.as_str())
        );
        assert_eq!(
            rec.candidate_output_hash.as_deref(),
            Some(rec.baseline_output_hash.as_str())
        );
    }

    // Rehearsal must fail closed if given a LiveBarrier.
    let live_barrier = LiveBarrier::new();
    let live_err = CounterfactualDecisionReplay::replay(&baseline, &pkg, &live_barrier, &options)
        .expect_err("LiveBarrier must be rejected fail-closed");
    assert!(
        matches!(live_err, CounterfactualReplayError::SideEffectEscaped { ref mode, .. } if mode == "live"),
        "expected SideEffectEscaped for LiveBarrier, got {live_err:?}"
    );
    assert!(
        live_barrier.log().unwrap().is_empty(),
        "LiveBarrier must receive zero effect executions"
    );
}

// ============================================================================
// Acceptance Test 2: Single pattern, workflow, and policy overrides in separate runs
// ============================================================================

#[test]
fn acceptance_2_separate_pattern_workflow_and_policy_overrides_propagate_and_preserve_untouched() {
    let (_recorder_events, baseline) = capture_product_decision_history();
    let baseline_snapshot = baseline.clone();
    let baseline_hash = canonical_decision_stream_hash(&baseline);

    // ── Run 2A: Single Pattern Override (replace) ───────────────────────────
    let pattern_toml = format!(
        r#"
[meta]
name = "pattern-only-replace"
base_artifact = "captures/session-174.ftreplay"
base_stream_hash = "{baseline_hash}"

[[pattern_overrides]]
rule_id = "codex.usage.reached"
action = "replace"
expected_original_hash = "{}"
new_definition = "pattern = 'Usage limit reached'; threshold = 5; cooldown_s = 300"
"#,
        baseline[0].definition_hash
    );
    let pattern_pkg = OverridePackageLoader::load(&pattern_toml).unwrap();
    let barrier_pat = ReplayBarrier::new();
    let opts = CounterfactualReplayOptions {
        source_artifact: Some("captures/session-174.ftreplay".to_string()),
        ..CounterfactualReplayOptions::default()
    };

    let pat_res =
        CounterfactualDecisionReplay::replay(&baseline, &pattern_pkg, &barrier_pat, &opts)
            .expect("single pattern override replay succeeds");

    assert_eq!(pat_res.first_changed_decision, Some(0));
    assert!(pat_res.summary.coverage_complete);
    assert_eq!(pat_res.summary.overridden_replaced, 1);
    assert_eq!(pat_res.summary.downstream_modified, 2);
    assert_eq!(pat_res.summary.unchanged, 2);
    assert_eq!(pat_res.summary.external_actions_executed, 0);
    assert_eq!(pat_res.substitutions.len(), 1);
    assert_eq!(pat_res.substitutions[0].category, "pattern");
    assert_eq!(pat_res.substitutions[0].item_id, "codex.usage.reached");
    assert_eq!(
        pat_res.substitutions[0].original_hash.as_deref(),
        Some(baseline[0].definition_hash.as_str())
    );

    assert_eq!(
        pat_res.per_decision[0].status,
        DecisionReplayStatus::OverriddenReplaced {
            category: "pattern".to_string(),
            override_pattern: "codex.usage.reached".to_string(),
        }
    );
    assert_ne!(
        pat_res.candidate_decisions[0].definition_hash,
        baseline[0].definition_hash
    );
    assert_ne!(
        pat_res.candidate_decisions[0].output_hash,
        baseline[0].output_hash
    );

    // Downstream workflow [1] and policy [2] both diverged transitively.
    assert_eq!(
        pat_res.per_decision[1].status,
        DecisionReplayStatus::DownstreamModified {
            upstream_index: 0,
            upstream_rule_id: "codex.usage.reached".to_string(),
        }
    );
    assert_eq!(
        pat_res.candidate_decisions[1].definition_hash,
        baseline[1].definition_hash
    );
    assert_ne!(
        pat_res.candidate_decisions[1].input_hash,
        baseline[1].input_hash
    );
    assert_ne!(
        pat_res.candidate_decisions[1].output_hash,
        baseline[1].output_hash
    );
    assert_eq!(
        pat_res.per_decision[2].status,
        DecisionReplayStatus::DownstreamModified {
            upstream_index: 1,
            upstream_rule_id: "handle_usage_limit.refresh".to_string(),
        }
    );
    assert_ne!(
        pat_res.candidate_decisions[2].input_hash,
        baseline[2].input_hash
    );

    // Untouched pane-22 decisions [3] and [4] must be explicitly unchanged.
    for untouched_idx in [3usize, 4usize] {
        assert_eq!(
            pat_res.per_decision[untouched_idx].status,
            DecisionReplayStatus::Unchanged
        );
        assert_eq!(
            pat_res.candidate_decisions[untouched_idx].definition_hash,
            baseline[untouched_idx].definition_hash
        );
        assert_eq!(
            pat_res.candidate_decisions[untouched_idx].input_hash,
            baseline[untouched_idx].input_hash
        );
        assert_eq!(
            pat_res.candidate_decisions[untouched_idx].output_hash,
            baseline[untouched_idx].output_hash
        );
    }

    // DecisionDiff attributes OverrideApplied at [0] and InputDivergence at [1] & [2].
    assert_eq!(pat_res.diff.summary.unchanged, 2);
    assert_eq!(pat_res.diff.summary.modified, 3);
    assert!(pat_res.diff.divergences.iter().any(|d| matches!(
        &d.root_cause,
        RootCause::OverrideApplied { rule_id, override_id }
            if rule_id == "codex.usage.reached" && override_id == "codex.usage.reached"
    )));
    assert!(pat_res.diff.divergences.iter().any(|d| matches!(
        &d.root_cause,
        RootCause::InputDivergence { upstream_rule_id, upstream_position }
            if upstream_rule_id == "codex.usage.reached" && *upstream_position == 0
    )));

    // ── Run 2A-disable: Single Pattern Override (disable -> downstream suppression) ─
    let pattern_disable_toml = format!(
        r#"
[meta]
name = "pattern-only-disable"
base_artifact = "captures/session-174.ftreplay"

[[pattern_overrides]]
rule_id = "codex.usage.reached"
action = "disable"
expected_original_hash = "{}"
"#,
        baseline[0].definition_hash
    );
    let pat_dis_pkg = OverridePackageLoader::load(&pattern_disable_toml).unwrap();
    let pat_dis_res =
        CounterfactualDecisionReplay::replay(&baseline, &pat_dis_pkg, &ReplayBarrier::new(), &opts)
            .expect("pattern disable replay succeeds");
    assert_eq!(pat_dis_res.first_changed_decision, Some(0));
    assert_eq!(pat_dis_res.summary.overridden_disabled, 1);
    assert_eq!(pat_dis_res.summary.downstream_suppressed, 2);
    assert_eq!(pat_dis_res.summary.unchanged, 2);
    assert_eq!(pat_dis_res.candidate_decisions.len(), 2);
    // Remaining untouched decisions [3] and [4] have remapped triggered_by (0 -> 1 in candidate).
    assert_eq!(
        pat_dis_res.candidate_decisions[0].rule_id,
        "build.error.linker"
    );
    assert_eq!(
        pat_dis_res.candidate_decisions[1].rule_id,
        "notify_build_failure.alert"
    );
    assert_eq!(pat_dis_res.candidate_decisions[1].triggered_by, Some(0));
    assert_eq!(pat_dis_res.diff.summary.removed, 3);
    assert_eq!(pat_dis_res.diff.summary.unchanged, 2);

    // ── Run 2B: Single Workflow Override (replace) ──────────────────────────
    let workflow_toml = format!(
        r#"
[meta]
name = "workflow-only-replace"
base_artifact = "captures/session-174.ftreplay"

[[workflow_overrides]]
workflow_id = "handle_usage_limit.refresh"
action = "replace"
expected_original_hash = "{}"
new_steps = "steps = ['pause_agent', 'notify_operator_only']"
"#,
        baseline[1].definition_hash
    );
    let wf_pkg = OverridePackageLoader::load(&workflow_toml).unwrap();
    let wf_res =
        CounterfactualDecisionReplay::replay(&baseline, &wf_pkg, &ReplayBarrier::new(), &opts)
            .expect("single workflow override replay succeeds");

    assert_eq!(wf_res.first_changed_decision, Some(1));
    assert_eq!(
        wf_res.per_decision[0].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(
        wf_res.per_decision[1].status,
        DecisionReplayStatus::OverriddenReplaced {
            category: "workflow".to_string(),
            override_pattern: "handle_usage_limit.refresh".to_string(),
        }
    );
    assert_eq!(
        wf_res.per_decision[2].status,
        DecisionReplayStatus::DownstreamModified {
            upstream_index: 1,
            upstream_rule_id: "handle_usage_limit.refresh".to_string(),
        }
    );
    assert_eq!(
        wf_res.per_decision[3].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(
        wf_res.per_decision[4].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(wf_res.summary.unchanged, 3);
    assert_eq!(wf_res.summary.overridden_replaced, 1);
    assert_eq!(wf_res.summary.downstream_modified, 1);
    assert_eq!(wf_res.substitutions.len(), 1);
    assert_eq!(wf_res.substitutions[0].category, "workflow");

    // ── Run 2C: Single Policy Override (replace) via DiffRunner CLI path ────
    let policy_toml = format!(
        r#"
[meta]
name = "policy-only-replace"
base_artifact = "captures/session-174.ftreplay"

[[policy_overrides]]
policy_id = "policy.auto_rotate_account"
action = "replace"
expected_original_hash = "{}"
new_rules = "allow_auto_rotate = false; require_approval = true"
"#,
        baseline[2].definition_hash
    );
    let pol_pkg = OverridePackageLoader::load(&policy_toml).unwrap();
    let runner = DiffRunner::new();
    let pol_run = runner
        .run_counterfactual(&baseline, &pol_pkg, &opts)
        .expect("DiffRunner counterfactual policy run succeeds");
    let pol_res = &pol_run.replay;

    assert_eq!(pol_res.first_changed_decision, Some(2));
    assert_eq!(
        pol_res.per_decision[0].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(
        pol_res.per_decision[1].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(
        pol_res.per_decision[2].status,
        DecisionReplayStatus::OverriddenReplaced {
            category: "policy".to_string(),
            override_pattern: "policy.auto_rotate_account".to_string(),
        }
    );
    assert_eq!(
        pol_res.per_decision[3].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(
        pol_res.per_decision[4].status,
        DecisionReplayStatus::Unchanged
    );
    assert_eq!(pol_res.summary.unchanged, 4);
    assert_eq!(pol_res.summary.overridden_replaced, 1);
    assert_eq!(pol_res.summary.downstream_modified, 0);
    assert_eq!(pol_res.substitutions.len(), 1);
    assert_eq!(pol_res.substitutions[0].category, "policy");
    assert_eq!(pol_res.diff.divergences.len(), 1);
    assert_eq!(
        pol_res.diff.divergences[0].divergence_type,
        DivergenceType::Modified
    );

    // Verify human and robot JSON formatters emit real structured counterfactual reports.
    let meta = ReportMeta {
        artifact_path: "captures/session-174.ftreplay".to_string(),
        override_path: "policy-only-replace.ftoverride".to_string(),
        ..ReportMeta::default()
    };
    let human = runner.format_counterfactual_result(&pol_run, ReplayOutputMode::Human, &meta);
    assert!(human.contains("policy-only-replace"));
    assert!(human.contains("First changed:     baseline[2]"));
    assert!(human.contains("overridden_replaced(policy:policy.auto_rotate_account)"));

    let robot = runner.format_counterfactual_result(&pol_run, ReplayOutputMode::Robot, &meta);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&robot).expect("robot output must be valid JSON");
    assert_eq!(parsed_json["replay"]["first_changed_decision"], 2);
    assert_eq!(
        parsed_json["replay"]["summary"]["external_actions_executed"],
        0
    );

    // Baseline was never mutated across any of the runs.
    assert_decisions_equal_ignoring_transient(&baseline, &baseline_snapshot);
    assert_eq!(canonical_decision_stream_hash(&baseline), baseline_hash);
}

// ============================================================================
// Acceptance Test 3: Mismatched hashes, unmatched overrides, truncation, budget
// ============================================================================

#[test]
fn acceptance_3_failure_and_incomplete_coverage_cases_leave_baseline_unchanged() {
    let (recorder_events, baseline) = capture_product_decision_history();
    let baseline_snapshot = baseline.clone();
    let baseline_hash = canonical_decision_stream_hash(&baseline);

    // ── 3A. Source identity & baseline stream hash mismatch ─────────────────
    let wrong_source_pkg = OverridePackageLoader::load(
        r#"
[meta]
name = "wrong-source"
base_artifact = "captures/other-recording.ftreplay"
"#,
    )
    .unwrap();
    let err = CounterfactualDecisionReplay::replay(
        &baseline,
        &wrong_source_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            source_artifact: Some("captures/session-174.ftreplay".to_string()),
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect_err("source artifact mismatch must fail closed");
    assert!(matches!(
        err,
        CounterfactualReplayError::SourceIdentityMismatch { .. }
    ));

    let wrong_stream_hash_pkg = OverridePackageLoader::load(
        r#"
[meta]
name = "wrong-stream-hash"
base_stream_hash = "0000000000000000000000000000000000000000000000000000000000000000"
"#,
    )
    .unwrap();
    let err = CounterfactualDecisionReplay::replay(
        &baseline,
        &wrong_stream_hash_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions::default(),
    )
    .expect_err("stream hash mismatch must fail closed");
    assert!(matches!(
        err,
        CounterfactualReplayError::SourceHashMismatch { .. }
    ));

    // ── 3B. Mismatched rule hashes (strict fail-closed AND incomplete-coverage) ─
    let bad_rule_hash_pkg = OverridePackageLoader::load(
        r#"
[meta]
name = "stale-rule-hash"

[[pattern_overrides]]
rule_id = "codex.usage.reached"
action = "replace"
expected_original_hash = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
new_definition = "threshold = 99"
"#,
    )
    .unwrap();

    // Strict default fails closed.
    let hash_err = CounterfactualDecisionReplay::replay(
        &baseline,
        &bad_rule_hash_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions::default(),
    )
    .expect_err("mismatched expected_original_hash must fail closed by default");
    assert!(matches!(
        hash_err,
        CounterfactualReplayError::RuleHashMismatch {
            ref rule_id,
            ref category,
            baseline_index: 0,
            ..
        } if rule_id == "codex.usage.reached" && category == "pattern"
    ));

    // Incomplete-coverage mode surfaces hash mismatch + indeterminate chain without fabricating.
    let incomplete_hash_res = CounterfactualDecisionReplay::replay(
        &baseline,
        &bad_rule_hash_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            fail_on_hash_mismatch: false,
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect("non-strict mode reports incomplete coverage");
    assert!(!incomplete_hash_res.summary.coverage_complete);
    assert_eq!(incomplete_hash_res.summary.hash_mismatch_count, 1);
    assert_eq!(incomplete_hash_res.hash_mismatches.len(), 1);
    assert_eq!(incomplete_hash_res.summary.indeterminate, 3); // [0] + downstream [1], [2]
    assert_eq!(incomplete_hash_res.summary.unchanged, 2); // untouched [3], [4]
    assert!(matches!(
        incomplete_hash_res.per_decision[0].status,
        DecisionReplayStatus::Indeterminate { .. }
    ));
    assert!(matches!(
        incomplete_hash_res.per_decision[1].status,
        DecisionReplayStatus::Indeterminate { .. }
    ));
    assert!(matches!(
        incomplete_hash_res.per_decision[2].status,
        DecisionReplayStatus::Indeterminate { .. }
    ));

    // Also test caller-supplied `expected_rule_hashes` map mismatch.
    let map_err = CounterfactualDecisionReplay::replay(
        &baseline,
        &OverridePackageLoader::load("[meta]\nname = \"map-check\"\n").unwrap(),
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            expected_rule_hashes: BTreeMap::from([(
                "policy.auto_rotate_account".to_string(),
                "1111111111111111111111111111111111111111111111111111111111111111".to_string(),
            )]),
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect_err("mismatched expected_rule_hashes map entry must fail closed");
    assert!(matches!(
        map_err,
        CounterfactualReplayError::RuleHashMismatch {
            ref rule_id,
            baseline_index: 2,
            ..
        } if rule_id == "policy.auto_rotate_account"
    ));

    // ── 3C. Unmatched overrides (strict fail-closed AND incomplete-coverage) ─
    let unmatched_pkg = OverridePackageLoader::load(
        r#"
[meta]
name = "unmatched-override-pkg"

[[policy_overrides]]
policy_id = "policy.does_not_exist"
action = "replace"
new_rules = "enabled = false"
"#,
    )
    .unwrap();

    let strict_unmatched_err = CounterfactualDecisionReplay::replay(
        &baseline,
        &unmatched_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            fail_on_unmatched_override: true,
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect_err("strict unmatched override must fail");
    assert!(matches!(
        strict_unmatched_err,
        CounterfactualReplayError::UnmatchedOverrides { ref overrides }
            if overrides.len() == 1
                && overrides[0].category == "policy"
                && overrides[0].pattern == "policy.does_not_exist"
                && overrides[0].action == OverrideAction::Replace
    ));

    let soft_unmatched_res = CounterfactualDecisionReplay::replay(
        &baseline,
        &unmatched_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions::default(),
    )
    .expect("default unmatched override reports incomplete coverage");
    assert!(!soft_unmatched_res.summary.coverage_complete);
    assert_eq!(soft_unmatched_res.summary.unmatched_override_count, 1);
    assert_eq!(soft_unmatched_res.unmatched_overrides.len(), 1);
    assert_eq!(soft_unmatched_res.summary.unchanged, 5);

    // ── 3D. Truncated history (sequence gap, torn JSONL, dangling trigger) ──
    // (i) Recorder sequence gap: drop the first event of pane 11 (seq 0).
    let gapped_recorder: Vec<_> = recorder_events.iter().skip(1).cloned().collect();
    let extracted_gapped = extract_decisions_from_recorder_events(&gapped_recorder);
    assert!(
        !extracted_gapped.truncation_reasons.is_empty(),
        "dropping seq 0 must surface truncation reason"
    );
    let mut gapped_opts = CounterfactualReplayOptions::from_extracted(&extracted_gapped);
    gapped_opts.fail_on_truncated_history = true;
    let empty_pkg = OverridePackageLoader::load("[meta]\nname = \"trunc-check\"\n").unwrap();
    let trunc_err = CounterfactualDecisionReplay::replay(
        &extracted_gapped.decisions,
        &empty_pkg,
        &ReplayBarrier::new(),
        &gapped_opts,
    )
    .expect_err("strict truncated history must fail");
    assert!(matches!(
        trunc_err,
        CounterfactualReplayError::TruncatedHistory { ref reasons } if !reasons.is_empty()
    ));

    // (ii) Torn trailing JSONL line.
    let torn_jsonl = format!(
        "{}\n{{\"decision_type\":\"PatternMatch\",\"rule_id\":\"cut_off",
        serde_json::to_string(&baseline[0]).unwrap()
    );
    assert!(
        parse_baseline_decision_stream(&torn_jsonl, false).is_err(),
        "strict JSONL parser must reject torn trailing line"
    );
    let torn_extracted = parse_baseline_decision_stream(&torn_jsonl, true)
        .expect("lenient JSONL parser preserves valid prefix with truncation marker");
    assert_eq!(torn_extracted.decisions.len(), 1);
    assert_eq!(torn_extracted.truncation_reasons.len(), 1);

    // (iii) Dangling triggered_by reference + expected_event_count shortfall in incomplete mode.
    let mut truncated_slice = baseline[1..3].to_vec();
    truncated_slice[0].triggered_by = Some(99); // points outside truncated slice
    truncated_slice[1].triggered_by = Some(0); // child of indeterminate [0]
    let trunc_res = CounterfactualDecisionReplay::replay(
        &truncated_slice,
        &empty_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            expected_event_count: Some(5),
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect("incomplete mode preserves explicit truncated coverage");
    assert!(trunc_res.summary.truncated_history);
    assert!(!trunc_res.summary.coverage_complete);
    assert!(trunc_res.truncation_reasons.len() >= 2);
    assert_eq!(trunc_res.summary.indeterminate, 2); // [0] dangling + [1] child of indeterminate
    assert!(matches!(
        trunc_res.per_decision[0].status,
        DecisionReplayStatus::Indeterminate { .. }
    ));

    // ── 3E. Budget exhaustion (max_decisions < baseline.len() and == 0) ─────
    let strict_budget_err = CounterfactualDecisionReplay::replay(
        &baseline,
        &empty_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            max_decisions: Some(2),
            fail_on_budget_exhausted: true,
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect_err("strict budget exhaustion must fail");
    assert!(matches!(
        strict_budget_err,
        CounterfactualReplayError::BudgetExhausted {
            processed: 2,
            total: 5,
            limit: 2,
            ..
        }
    ));

    let runner = DiffRunner::new();
    let soft_budget_run = runner
        .run_counterfactual(
            &baseline,
            &empty_pkg,
            &CounterfactualReplayOptions {
                max_decisions: Some(2),
                fail_on_budget_exhausted: false,
                ..CounterfactualReplayOptions::default()
            },
        )
        .expect("non-strict budget exhaustion reports explicit incomplete coverage");
    let soft_budget = &soft_budget_run.replay;
    assert_eq!(soft_budget_run.exit_code, ReplayExitCode::Regression);
    assert!(soft_budget.summary.budget_exhausted);
    assert!(!soft_budget.summary.coverage_complete);
    assert_eq!(soft_budget.summary.evaluated, 2);
    assert_eq!(soft_budget.summary.unchanged, 2);
    assert_eq!(soft_budget.summary.skipped, 3);
    assert_eq!(soft_budget.candidate_decisions.len(), 2);
    assert!(
        soft_budget.limit_violations.iter().any(|v| matches!(
            v,
            LimitViolation::MaxEvents {
                limit: 2,
                actual: 3
            }
        )),
        "must record MaxEvents limit violation: {:?}",
        soft_budget.limit_violations
    );
    for skipped in &soft_budget.per_decision[2..5] {
        assert_eq!(skipped.status, DecisionReplayStatus::SkippedBudgetExhausted);
        assert_eq!(skipped.candidate_index, None);
    }

    // Zero-decision budget halts before processing any decision.
    let zero_budget = CounterfactualDecisionReplay::replay(
        &baseline,
        &empty_pkg,
        &ReplayBarrier::new(),
        &CounterfactualReplayOptions {
            max_decisions: Some(0),
            ..CounterfactualReplayOptions::default()
        },
    )
    .expect("zero budget reports all decisions skipped");
    assert!(zero_budget.summary.budget_exhausted);
    assert!(!zero_budget.summary.coverage_complete);
    assert_eq!(zero_budget.summary.evaluated, 0);
    assert_eq!(zero_budget.summary.skipped, 5);
    assert_eq!(zero_budget.candidate_decisions.len(), 0);

    // Final invariant: original baseline slice and canonical hash are 100% unmodified.
    assert_decisions_equal_ignoring_transient(&baseline, &baseline_snapshot);
    assert_eq!(canonical_decision_stream_hash(&baseline), baseline_hash);
}
