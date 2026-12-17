//! Live library E2E verification for GH #167:
//! distinguishing inferred terminal-text pane state from verified progress,
//! waits, stalls, and command outcomes with provenance, incarnation, interval,
//! capture gaps, freshness, and bounded caller observations.

use std::collections::BTreeSet;

use frankenterm_core::pane_capability_resolution::LiveShellState;
use frankenterm_core::verified_pane_state::{
    ApprovalObservation, ApprovalObservationState, CallerObservations, CaptureGapReport,
    CommandOutcomeDecision, DEFAULT_IDLE_THRESHOLD_MS, DEFAULT_MAX_FRESHNESS_MS,
    DEFAULT_STALL_THRESHOLD_MS, EvidenceAuthority, EvidenceSource, FreshnessStatus, JobObservation,
    JobReceiptStatus, LeaseObservation, LeaseObservationState, MAX_TIMELINE_SAMPLES,
    MAX_VISIBLE_TEXT_BYTES, ObservationValidationError, Osc133Observation, PaneIncarnation,
    PaneStateClassificationInput, PaneWaitObservationSample, ProgressAndWaitState,
    ProviderObservation, ProviderObservationState, VerifiedWaitInput, WaitDisposition,
    classify_verified_pane_state, evaluate_verified_wait,
};

const NOW_MS: u64 = 1_700_000_500_000;

fn pane7_gen1() -> PaneIncarnation {
    PaneIncarnation::new(7, 1)
        .with_uuid("pane-7-uuid-gen1")
        .with_topology(2, 1)
}

fn base_state_input() -> PaneStateClassificationInput {
    PaneStateClassificationInput {
        expected_incarnation: pane7_gen1(),
        observed_incarnation: Some(pane7_gen1()),
        interval_started_at_ms: NOW_MS - 45_000,
        observed_at_ms: NOW_MS - 500,
        evaluated_at_ms: NOW_MS,
        max_freshness_ms: DEFAULT_MAX_FRESHNESS_MS,
        stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
        idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        capture: CaptureGapReport::default(),
        last_output_at_ms: Some(NOW_MS - 1_000),
        last_input_at_ms: Some(NOW_MS - 5_000),
        osc133: None,
        visible_text: Some("BUILD SUCCEEDED: all 128 tests passed\n".to_string()),
        success_pattern: Some("BUILD SUCCEEDED".to_string()),
        success_pattern_is_regex: false,
        observations: CallerObservations::default(),
    }
}

#[test]
fn acceptance_1_same_visible_success_text_differs_by_job_receipt_and_only_verified_satisfies() {
    // 1. Failed job receipt alongside identical visible success text.
    let mut with_failed_job = base_state_input();
    with_failed_job.observations.jobs.push(JobObservation {
        job_id: "job-build-42".to_string(),
        pane_incarnation: pane7_gen1(),
        status: JobReceiptStatus::Failed {
            exit_code: Some(1),
            reason: Some("integration test panicked".to_string()),
        },
        observed_at_ms: NOW_MS - 200,
        command_hint: Some("cargo test".to_string()),
    });
    let res_failed = classify_verified_pane_state(&with_failed_job).expect("classify failed job");

    // 2. Completed job receipt (exit 0) alongside identical visible success text.
    let mut with_completed_job = base_state_input();
    with_completed_job.observations.jobs.push(JobObservation {
        job_id: "job-build-42".to_string(),
        pane_incarnation: pane7_gen1(),
        status: JobReceiptStatus::Completed { exit_code: 0 },
        observed_at_ms: NOW_MS - 200,
        command_hint: Some("cargo test".to_string()),
    });
    let res_completed =
        classify_verified_pane_state(&with_completed_job).expect("classify completed job");

    // 3. No job receipt alongside identical visible success text.
    let with_no_job = base_state_input();
    let res_no_job = classify_verified_pane_state(&with_no_job).expect("classify no job");

    // Verify all three answers differ structurally & epistemically.
    assert_ne!(res_failed.command_outcome, res_completed.command_outcome);
    assert_ne!(res_completed.command_outcome, res_no_job.command_outcome);
    assert_ne!(res_failed.command_outcome, res_no_job.command_outcome);
    assert_ne!(res_failed.diagnostic_code, res_completed.diagnostic_code);
    assert_ne!(res_completed.diagnostic_code, res_no_job.diagnostic_code);
    assert_ne!(res_failed.diagnostic_code, res_no_job.diagnostic_code);

    // Failed job + success text -> Conflicting, NEVER satisfies predicate, preserves conflict.
    assert!(matches!(
        res_failed.command_outcome,
        CommandOutcomeDecision::ConflictingTextVsJob {
            exit_code: Some(1),
            ..
        }
    ));
    assert_eq!(res_failed.outcome_authority, EvidenceAuthority::Conflicting);
    assert!(!res_failed.satisfies_success_predicate);
    assert!(!res_failed.authorizes_action);
    assert_eq!(res_failed.conflicts.len(), 1);
    assert_eq!(
        res_failed.conflicts[0].code,
        "text_success_contradicts_failed_job"
    );
    assert!(
        res_failed
            .evidence_sources
            .contains(&EvidenceSource::JobReceipt)
    );
    assert!(
        res_failed
            .evidence_sources
            .contains(&EvidenceSource::TerminalTextPattern)
    );

    // Completed job (exit 0) + success text -> VerifiedSuccess, ONLY case satisfying predicate.
    assert_eq!(
        res_completed.command_outcome,
        CommandOutcomeDecision::VerifiedSuccess {
            job_id: Some("job-build-42".to_string()),
            exit_code: 0,
        }
    );
    assert_eq!(res_completed.outcome_authority, EvidenceAuthority::Verified);
    assert!(res_completed.satisfies_success_predicate);
    assert!(res_completed.authorizes_action);
    assert!(res_completed.conflicts.is_empty());
    // Text detection is still retained explicitly labeled as Inferred!
    assert!(
        res_completed
            .inferred_detections
            .iter()
            .all(|d| d.authority == EvidenceAuthority::Inferred
                && d.source == EvidenceSource::TerminalTextPattern)
    );

    // No job receipt + success text -> InferredTextOnly, NEVER satisfies predicate or authorizes.
    assert!(matches!(
        res_no_job.command_outcome,
        CommandOutcomeDecision::InferredTextOnly { .. }
    ));
    assert_eq!(res_no_job.outcome_authority, EvidenceAuthority::Inferred);
    assert!(!res_no_job.satisfies_success_predicate);
    assert!(!res_no_job.authorizes_action);

    // Non-zero Completed exit code, Running, and Cancelled jobs with success text also fail closed.
    for non_success_status in [
        JobReceiptStatus::Completed { exit_code: 2 },
        JobReceiptStatus::Running,
        JobReceiptStatus::Cancelled,
    ] {
        let mut inp = base_state_input();
        inp.observations.jobs.push(JobObservation {
            job_id: "job-nonzero".to_string(),
            pane_incarnation: pane7_gen1(),
            status: non_success_status,
            observed_at_ms: NOW_MS - 100,
            command_hint: None,
        });
        let out = classify_verified_pane_state(&inp).expect("classify non-success job");
        assert_eq!(out.outcome_authority, EvidenceAuthority::Conflicting);
        assert!(!out.satisfies_success_predicate);
        assert!(!out.authorizes_action);
    }

    // OSC 133 exit 0 verifies success; OSC 133 exit 1 conflicts with visible success text.
    let mut osc_ok = base_state_input();
    osc_ok.osc133 = Some(Osc133Observation {
        shell_state: LiveShellState::Prompt,
        last_exit_code: Some(0),
        observed_at_ms: NOW_MS - 100,
    });
    let osc_ok_res = classify_verified_pane_state(&osc_ok).expect("osc133 exit 0");
    assert!(osc_ok_res.satisfies_success_predicate);
    assert!(
        osc_ok_res
            .evidence_sources
            .contains(&EvidenceSource::Osc133SemanticZone)
    );

    let mut osc_fail = base_state_input();
    osc_fail.osc133 = Some(Osc133Observation {
        shell_state: LiveShellState::Prompt,
        last_exit_code: Some(1),
        observed_at_ms: NOW_MS - 100,
    });
    let osc_fail_res = classify_verified_pane_state(&osc_fail).expect("osc133 exit 1");
    assert_eq!(
        osc_fail_res.outcome_authority,
        EvidenceAuthority::Conflicting
    );
    assert!(!osc_fail_res.satisfies_success_predicate);
}

#[test]
fn acceptance_2_distinguish_rate_limit_wait_pause_disconnect_other_tab_and_verified_stall() {
    // Baseline long silence (45s >= 30s stall threshold) after input/job start:
    let silent_base = || {
        let mut inp = base_state_input();
        inp.visible_text = Some("running long task...".to_string());
        inp.success_pattern = None;
        inp.last_output_at_ms = Some(NOW_MS - 50_000);
        inp.last_input_at_ms = Some(NOW_MS - 45_000);
        inp.observations.jobs.push(JobObservation {
            job_id: "job-long".to_string(),
            pane_incarnation: pane7_gen1(),
            status: JobReceiptStatus::Running,
            observed_at_ms: NOW_MS - 300,
            command_hint: Some("long-op".to_string()),
        });
        inp
    };

    // 1. Rate limit (authoritative provider telemetry) -> NOT a verified stall.
    let mut rate_limited_in = silent_base();
    rate_limited_in
        .observations
        .providers
        .push(ProviderObservation {
            provider: "anthropic".to_string(),
            pane_incarnation: pane7_gen1(),
            state: ProviderObservationState::RateLimited {
                retry_after_ms: Some(15_000),
            },
            observed_at_ms: NOW_MS - 200,
        });
    let rate_limited = classify_verified_pane_state(&rate_limited_in).expect("rate limit");
    assert_eq!(
        rate_limited.progress_state,
        ProgressAndWaitState::RateLimited {
            retry_after_ms: Some(15_000)
        }
    );
    assert!(!rate_limited.verified_stall);

    // 2. Waiting for input (approval wait AND OSC 133 prompt) -> NOT a verified stall.
    let mut waiting_in = silent_base();
    waiting_in.observations.approvals.push(ApprovalObservation {
        approval_id: "apr-7".to_string(),
        pane_incarnation: pane7_gen1(),
        state: ApprovalObservationState::PendingApproval,
        observed_at_ms: NOW_MS - 200,
    });
    let waiting = classify_verified_pane_state(&waiting_in).expect("waiting for input");
    assert_eq!(
        waiting.progress_state,
        ProgressAndWaitState::WaitingForInput
    );
    assert!(!waiting.verified_stall);

    // 3. Paused (lease paused) -> NOT a verified stall.
    let mut paused_in = silent_base();
    paused_in.observations.leases.push(LeaseObservation {
        lease_id: "lease-7".to_string(),
        holder: "operator".to_string(),
        pane_incarnation: pane7_gen1(),
        state: LeaseObservationState::Paused,
        observed_at_ms: NOW_MS - 200,
        expires_at_ms: Some(NOW_MS + 60_000),
    });
    let paused = classify_verified_pane_state(&paused_in).expect("paused");
    assert_eq!(paused.progress_state, ProgressAndWaitState::Paused);
    assert!(!paused.verified_stall);

    // 4. Disconnected capture, active capture gap, AND stale observation -> NEVER a verified stall.
    let mut disconnected_in = silent_base();
    disconnected_in.capture.connected = false;
    let disconnected = classify_verified_pane_state(&disconnected_in).expect("disconnected");
    assert_eq!(
        disconnected.progress_state,
        ProgressAndWaitState::DisconnectedCapture
    );
    assert!(!disconnected.verified_stall);

    let mut gapped_in = silent_base();
    gapped_in.capture.in_gap = true;
    gapped_in.capture.gap_count = 2;
    let gapped = classify_verified_pane_state(&gapped_in).expect("capture gap");
    assert_eq!(
        gapped.progress_state,
        ProgressAndWaitState::DisconnectedCapture
    );
    assert!(!gapped.verified_stall);

    let mut stale_in = silent_base();
    stale_in.observed_at_ms = NOW_MS - 60_000;
    let stale = classify_verified_pane_state(&stale_in).expect("stale observation");
    assert_eq!(stale.freshness.status, FreshnessStatus::Stale);
    assert_eq!(
        stale.progress_state,
        ProgressAndWaitState::DisconnectedCapture
    );
    assert!(!stale.verified_stall);

    // 5. Active progress on another tab (hidden pane) -> NOT a verified stall.
    let mut other_tab_in = silent_base();
    other_tab_in.capture.pane_visible = false;
    other_tab_in.capture.other_tab_active_progress = true;
    let other_tab = classify_verified_pane_state(&other_tab_in).expect("other tab progress");
    assert_eq!(
        other_tab.progress_state,
        ProgressAndWaitState::ActiveProgressOnOtherTab
    );
    assert!(!other_tab.verified_stall);

    // 6. True lack of progress (complete, fresh, permitted, connected, no known wait/other-tab).
    let true_stall_in = silent_base();
    let true_stall = classify_verified_pane_state(&true_stall_in).expect("verified stall");
    assert_eq!(
        true_stall.progress_state,
        ProgressAndWaitState::VerifiedLackOfProgress {
            silent_for_ms: 45_000
        }
    );
    assert!(true_stall.verified_stall);
    assert_eq!(true_stall.progress_authority, EvidenceAuthority::Verified);

    // All 6 scenarios produce 6 distinct diagnostic codes!
    let distinct_codes: BTreeSet<&str> = [
        rate_limited.diagnostic_code.as_str(),
        waiting.diagnostic_code.as_str(),
        paused.diagnostic_code.as_str(),
        disconnected.diagnostic_code.as_str(),
        other_tab.diagnostic_code.as_str(),
        true_stall.diagnostic_code.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(distinct_codes.len(), 6);
}

#[test]
fn acceptance_3_revocation_replacement_stale_and_hidden_cannot_complete_or_leak_text() {
    let base_wait = |samples: Vec<PaneWaitObservationSample>| VerifiedWaitInput {
        expected_incarnation: pane7_gen1(),
        pattern: "BUILD SUCCEEDED".to_string(),
        is_regex: false,
        require_verified: true,
        interval_started_at_ms: NOW_MS - 10_000,
        evaluated_at_ms: NOW_MS,
        max_freshness_ms: 5_000,
        stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
        idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        samples,
    };

    // 3a. Revoke permission mid-wait; tempting success text + completed job in revoked sample
    //     MUST NOT complete wait and MUST NOT leak canary text into diagnostics or JSON!
    let revoked_canary = "CANARY_REVOKED_SECRET_ALPHA_111";
    let revoked_wait = base_wait(vec![
        PaneWaitObservationSample {
            observed_incarnation: Some(pane7_gen1()),
            observed_at_ms: NOW_MS - 1_000,
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport::default(),
            last_output_at_ms: Some(NOW_MS - 1_000),
            last_input_at_ms: Some(NOW_MS - 2_000),
            osc133: None,
            visible_text: Some("compiling...".to_string()),
            observations: CallerObservations::default(),
        },
        PaneWaitObservationSample {
            observed_incarnation: Some(pane7_gen1()),
            observed_at_ms: NOW_MS - 200,
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport {
                permission_granted: false,
                ..CaptureGapReport::default()
            },
            last_output_at_ms: Some(NOW_MS - 200),
            last_input_at_ms: Some(NOW_MS - 2_000),
            osc133: None,
            visible_text: Some(format!("BUILD SUCCEEDED {revoked_canary}")),
            observations: CallerObservations {
                jobs: vec![JobObservation {
                    job_id: "job-revoked".to_string(),
                    pane_incarnation: pane7_gen1(),
                    status: JobReceiptStatus::Completed { exit_code: 0 },
                    observed_at_ms: NOW_MS - 200,
                    command_hint: None,
                }],
                ..CallerObservations::default()
            },
        },
    ]);
    let revoked_out = evaluate_verified_wait(&revoked_wait).expect("evaluate revoked wait");
    assert_eq!(
        revoked_out.disposition,
        WaitDisposition::AbortedPermissionRevoked
    );
    assert!(!revoked_out.completed);
    assert!(!revoked_out.satisfies_predicate);
    let revoked_json = serde_json::to_string(&revoked_out).expect("serialize revoked outcome");
    assert!(
        !revoked_json.contains(revoked_canary),
        "revoked observation text leaked into outcome JSON: {revoked_json}"
    );

    // 3b. Replace pane incarnation mid-wait (new generation + UUID); tempting text + completed job
    //     from replacement pane MUST NOT complete wait and MUST NOT leak canary text!
    let replaced_canary = "CANARY_REPLACED_PANE_BETA_222";
    let replacement_inc = PaneIncarnation::new(7, 2)
        .with_uuid("pane-7-uuid-gen2-replaced")
        .with_topology(2, 1);
    let replaced_wait = base_wait(vec![PaneWaitObservationSample {
        observed_incarnation: Some(replacement_inc.clone()),
        observed_at_ms: NOW_MS - 200,
        evaluated_at_ms: Some(NOW_MS),
        capture: CaptureGapReport::default(),
        last_output_at_ms: Some(NOW_MS - 200),
        last_input_at_ms: Some(NOW_MS - 2_000),
        osc133: None,
        visible_text: Some(format!("BUILD SUCCEEDED {replaced_canary}")),
        observations: CallerObservations {
            jobs: vec![JobObservation {
                job_id: "job-replacement".to_string(),
                pane_incarnation: replacement_inc,
                status: JobReceiptStatus::Completed { exit_code: 0 },
                observed_at_ms: NOW_MS - 200,
                command_hint: None,
            }],
            ..CallerObservations::default()
        },
    }]);
    let replaced_out = evaluate_verified_wait(&replaced_wait).expect("evaluate replaced wait");
    assert_eq!(
        replaced_out.disposition,
        WaitDisposition::AbortedPaneReplaced
    );
    assert!(!replaced_out.completed);
    assert!(!replaced_out.satisfies_predicate);
    let replaced_json = serde_json::to_string(&replaced_out).expect("serialize replaced outcome");
    assert!(
        !replaced_json.contains(replaced_canary),
        "replacement pane text leaked into outcome JSON: {replaced_json}"
    );

    // 3c. Stale observation (age 60s > max_freshness 5s) + gapped/disconnected observation:
    //     NEITHER can complete the wait NOR leak canary text into diagnostics!
    let stale_canary = "CANARY_STALE_GAMMA_333";
    let gap_canary = "CANARY_GAP_DELTA_444";
    let stale_and_gap_wait = base_wait(vec![
        PaneWaitObservationSample {
            observed_incarnation: Some(pane7_gen1()),
            observed_at_ms: NOW_MS - 60_000, // stale!
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport::default(),
            last_output_at_ms: Some(NOW_MS - 60_000),
            last_input_at_ms: Some(NOW_MS - 70_000),
            osc133: None,
            visible_text: Some(format!("BUILD SUCCEEDED {stale_canary}")),
            observations: CallerObservations {
                jobs: vec![JobObservation {
                    job_id: "job-stale".to_string(),
                    pane_incarnation: pane7_gen1(),
                    status: JobReceiptStatus::Completed { exit_code: 0 },
                    observed_at_ms: NOW_MS - 60_000,
                    command_hint: None,
                }],
                ..CallerObservations::default()
            },
        },
        PaneWaitObservationSample {
            observed_incarnation: Some(pane7_gen1()),
            observed_at_ms: NOW_MS - 100,
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport {
                in_gap: true,
                gap_count: 1,
                ..CaptureGapReport::default()
            },
            last_output_at_ms: Some(NOW_MS - 100),
            last_input_at_ms: Some(NOW_MS - 500),
            osc133: None,
            visible_text: Some(format!("BUILD SUCCEEDED {gap_canary}")),
            observations: CallerObservations {
                jobs: vec![JobObservation {
                    job_id: "job-gap".to_string(),
                    pane_incarnation: pane7_gen1(),
                    status: JobReceiptStatus::Completed { exit_code: 0 },
                    observed_at_ms: NOW_MS - 100,
                    command_hint: None,
                }],
                ..CallerObservations::default()
            },
        },
    ]);
    let stale_out = evaluate_verified_wait(&stale_and_gap_wait).expect("evaluate stale/gap wait");
    assert_eq!(stale_out.disposition, WaitDisposition::TimedOut);
    assert!(!stale_out.completed);
    assert!(!stale_out.satisfies_predicate);
    assert_eq!(stale_out.disqualified_samples, 2);
    assert_eq!(
        stale_out.diagnostic_code,
        "stale_or_incomplete_observations"
    );
    let stale_json = serde_json::to_string(&stale_out).expect("serialize stale/gap outcome");
    assert!(!stale_json.contains(stale_canary));
    assert!(!stale_json.contains(gap_canary));

    // 3d. Enforce strict bounds on sample count and visible text length.
    let mut oversized_samples = Vec::new();
    for _ in 0..=MAX_TIMELINE_SAMPLES {
        oversized_samples.push(PaneWaitObservationSample {
            observed_incarnation: Some(pane7_gen1()),
            observed_at_ms: NOW_MS - 100,
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport::default(),
            last_output_at_ms: None,
            last_input_at_ms: None,
            osc133: None,
            visible_text: None,
            observations: CallerObservations::default(),
        });
    }
    assert!(matches!(
        evaluate_verified_wait(&base_wait(oversized_samples)),
        Err(ObservationValidationError::TooManyObservations { .. })
    ));

    let mut huge_text = base_state_input();
    huge_text.visible_text = Some("x".repeat(MAX_VISIBLE_TEXT_BYTES + 1));
    assert!(matches!(
        classify_verified_pane_state(&huge_text),
        Err(ObservationValidationError::VisibleTextTooLarge { .. })
    ));
}
