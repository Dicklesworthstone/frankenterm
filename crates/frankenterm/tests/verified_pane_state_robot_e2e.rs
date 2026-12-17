//! Real-process `ft robot` CLI E2E verification for GH #167:
//! compares real `ft robot state --observations` and
//! `ft robot wait-for --observations --require-verified` outputs field-for-field
//! against `frankenterm_core::verified_pane_state` library results across all
//! three acceptance criteria.

use std::path::Path;
use std::process::Command;

use frankenterm_core::robot_types::{PaneStateData, WaitForData};
use frankenterm_core::verified_pane_state::{
    ApprovalObservation, ApprovalObservationState, CallerObservations, CaptureGapReport,
    DEFAULT_IDLE_THRESHOLD_MS, DEFAULT_MAX_FRESHNESS_MS, DEFAULT_STALL_THRESHOLD_MS,
    JobObservation, JobReceiptStatus, LeaseObservation, LeaseObservationState, PaneIncarnation,
    PaneStateClassificationInput, PaneWaitObservationSample, ProviderObservation,
    ProviderObservationState, VerifiedWaitInput, WaitDisposition, classify_verified_pane_state,
    evaluate_verified_wait,
};
use serde_json::Value;
use tempfile::TempDir;

const NOW_MS: u64 = 1_700_000_500_000;

fn ft_cmd(workspace: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.current_dir(workspace);
    cmd.env("FT_WORKSPACE", workspace);
    cmd.env("FT_OUTPUT_FORMAT", "plain");
    cmd
}

fn pane7_gen1() -> PaneIncarnation {
    PaneIncarnation::new(7, 1)
        .with_uuid("pane-7-uuid-gen1")
        .with_topology(2, 1)
}

fn state_input(jobs: Vec<JobObservation>) -> PaneStateClassificationInput {
    PaneStateClassificationInput {
        expected_incarnation: pane7_gen1(),
        observed_incarnation: Some(pane7_gen1()),
        interval_started_at_ms: NOW_MS - 45_000,
        observed_at_ms: NOW_MS - 400,
        evaluated_at_ms: NOW_MS,
        max_freshness_ms: DEFAULT_MAX_FRESHNESS_MS,
        stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
        idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        capture: CaptureGapReport::default(),
        last_output_at_ms: Some(NOW_MS - 500),
        last_input_at_ms: Some(NOW_MS - 4_000),
        osc133: None,
        visible_text: Some("BUILD SUCCEEDED: 99 tests passed\n".to_string()),
        success_pattern: Some("BUILD SUCCEEDED".to_string()),
        success_pattern_is_regex: false,
        observations: CallerObservations {
            jobs,
            ..CallerObservations::default()
        },
    }
}

#[test]
fn robot_state_cli_matches_library_for_outcomes_and_all_six_progress_states() {
    let temp = TempDir::new().expect("tempdir");
    let workspace = temp.path();

    // Build all 3 outcome cases + all 6 progress/wait/stall cases in one bounded batch!
    let completed = state_input(vec![JobObservation {
        job_id: "job-ok".to_string(),
        pane_incarnation: pane7_gen1(),
        status: JobReceiptStatus::Completed { exit_code: 0 },
        observed_at_ms: NOW_MS - 200,
        command_hint: Some("cargo test".to_string()),
    }]);
    let failed = state_input(vec![JobObservation {
        job_id: "job-fail".to_string(),
        pane_incarnation: pane7_gen1(),
        status: JobReceiptStatus::Failed {
            exit_code: Some(1),
            reason: Some("assertion failed".to_string()),
        },
        observed_at_ms: NOW_MS - 200,
        command_hint: Some("cargo test".to_string()),
    }]);
    let no_job = state_input(Vec::new());

    let silent_base = || {
        let mut inp = state_input(vec![JobObservation {
            job_id: "job-run".to_string(),
            pane_incarnation: pane7_gen1(),
            status: JobReceiptStatus::Running,
            observed_at_ms: NOW_MS - 200,
            command_hint: None,
        }]);
        inp.visible_text = Some("working...".to_string());
        inp.success_pattern = None;
        inp.last_output_at_ms = Some(NOW_MS - 50_000);
        inp.last_input_at_ms = Some(NOW_MS - 45_000);
        inp
    };

    let mut rate_limit = silent_base();
    rate_limit.observations.providers.push(ProviderObservation {
        provider: "openai".to_string(),
        pane_incarnation: pane7_gen1(),
        state: ProviderObservationState::RateLimited {
            retry_after_ms: Some(12_000),
        },
        observed_at_ms: NOW_MS - 200,
    });

    let mut waiting = silent_base();
    waiting.observations.approvals.push(ApprovalObservation {
        approval_id: "apr-1".to_string(),
        pane_incarnation: pane7_gen1(),
        state: ApprovalObservationState::WaitingForInput,
        observed_at_ms: NOW_MS - 200,
    });

    let mut paused = silent_base();
    paused.observations.leases.push(LeaseObservation {
        lease_id: "lease-1".to_string(),
        holder: "human".to_string(),
        pane_incarnation: pane7_gen1(),
        state: LeaseObservationState::Paused,
        observed_at_ms: NOW_MS - 200,
        expires_at_ms: Some(NOW_MS + 60_000),
    });

    let mut disconnected = silent_base();
    disconnected.capture.connected = false;

    let mut other_tab = silent_base();
    other_tab.capture.pane_visible = false;
    other_tab.capture.other_tab_active_progress = true;

    let true_stall = silent_base();

    let batch = vec![
        completed,
        failed,
        no_job,
        rate_limit,
        waiting,
        paused,
        disconnected,
        other_tab,
        true_stall,
    ];
    let expected_lib: Vec<_> = batch
        .iter()
        .map(|inp| classify_verified_pane_state(inp).expect("library classify"))
        .collect();

    let obs_path = workspace.join("state_observations.json");
    std::fs::write(
        &obs_path,
        serde_json::to_vec_pretty(&batch).expect("serialize batch"),
    )
    .expect("write state observations");

    let out = ft_cmd(workspace)
        .args([
            "robot",
            "state",
            "--observations",
            obs_path.to_str().expect("obs path"),
        ])
        .output()
        .expect("spawn ft robot state");
    assert!(
        out.status.success(),
        "ft robot state failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let envelope: Value = serde_json::from_slice(&out.stdout).expect("parse robot state json");
    assert_eq!(envelope["ok"], true);
    let robot_panes: Vec<PaneStateData> =
        serde_json::from_value(envelope["data"].clone()).expect("decode Vec<PaneStateData>");
    assert_eq!(robot_panes.len(), expected_lib.len());

    // Exact field-for-field parity between real `ft robot state` output and Rust library!
    for (idx, (robot_pane, lib_cls)) in robot_panes.iter().zip(expected_lib.iter()).enumerate() {
        assert_eq!(
            robot_pane.evidence.as_ref(),
            Some(lib_cls),
            "robot state evidence drifted from library at index {idx}"
        );
    }

    // Spot-check critical invariants on the wire output itself.
    assert!(
        robot_panes[0]
            .evidence
            .as_ref()
            .unwrap()
            .satisfies_success_predicate
    );
    assert!(
        !robot_panes[1]
            .evidence
            .as_ref()
            .unwrap()
            .satisfies_success_predicate
    );
    assert!(
        !robot_panes[2]
            .evidence
            .as_ref()
            .unwrap()
            .satisfies_success_predicate
    );
    for (idx, pane) in robot_panes.iter().enumerate().take(8).skip(3) {
        assert!(
            !pane.evidence.as_ref().unwrap().verified_stall,
            "known wait / incomplete / other-tab case {idx} must never be marked verified_stall"
        );
    }
    assert!(robot_panes[8].evidence.as_ref().unwrap().verified_stall);
}

#[test]
fn robot_wait_for_cli_matches_library_on_verified_conflict_revocation_replacement_and_stale() {
    let temp = TempDir::new().expect("tempdir");
    let workspace = temp.path();

    let run_wait_case = |name: &str,
                         wait_in: &VerifiedWaitInput,
                         expected_ok: bool,
                         expected_err_code: Option<&str>,
                         forbidden_canaries: &[&str]| {
        let lib_outcome = evaluate_verified_wait(wait_in).expect("library evaluate_verified_wait");
        let obs_path = workspace.join(format!("wait_{name}.json"));
        std::fs::write(
            &obs_path,
            serde_json::to_vec_pretty(wait_in).expect("serialize wait input"),
        )
        .expect("write wait input");

        let out = ft_cmd(workspace)
            .args([
                "robot",
                "wait-for",
                "7",
                "BUILD SUCCEEDED",
                "--observations",
                obs_path.to_str().expect("obs path"),
                "--require-verified",
            ])
            .output()
            .expect("spawn ft robot wait-for");
        assert!(
            out.status.success(),
            "ft robot wait-for process exited non-zero for {name}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw_stdout = String::from_utf8_lossy(&out.stdout);
        let raw_stderr = String::from_utf8_lossy(&out.stderr);
        for canary in forbidden_canaries {
            assert!(
                !raw_stdout.contains(canary) && !raw_stderr.contains(canary),
                "forbidden canary `{canary}` leaked in robot wait-for `{name}` output!"
            );
        }

        let envelope: Value =
            serde_json::from_slice(&out.stdout).expect("parse robot wait-for json");
        assert_eq!(
            envelope["ok"], expected_ok,
            "unexpected ok flag for {name}: {envelope}"
        );
        assert_eq!(
            envelope["error_code"].as_str(),
            expected_err_code,
            "unexpected error_code for {name}: {envelope}"
        );

        let robot_data: WaitForData =
            serde_json::from_value(envelope["data"].clone()).expect("decode WaitForData");
        assert_eq!(robot_data.matched, lib_outcome.completed);
        assert_eq!(
            robot_data.evidence.as_ref(),
            Some(&lib_outcome),
            "robot wait-for evidence drifted from library for case `{name}`"
        );
        lib_outcome
    };

    // 1. Verified completion -> ok=true, matched=true.
    let verified_in = VerifiedWaitInput {
        expected_incarnation: pane7_gen1(),
        pattern: "BUILD SUCCEEDED".to_string(),
        is_regex: false,
        require_verified: true,
        interval_started_at_ms: NOW_MS - 5_000,
        evaluated_at_ms: NOW_MS,
        max_freshness_ms: 5_000,
        stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
        idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        samples: vec![PaneWaitObservationSample {
            observed_incarnation: Some(pane7_gen1()),
            observed_at_ms: NOW_MS - 100,
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport::default(),
            last_output_at_ms: Some(NOW_MS - 100),
            last_input_at_ms: Some(NOW_MS - 2_000),
            osc133: None,
            visible_text: Some("BUILD SUCCEEDED".to_string()),
            observations: CallerObservations {
                jobs: vec![JobObservation {
                    job_id: "job-77".to_string(),
                    pane_incarnation: pane7_gen1(),
                    status: JobReceiptStatus::Completed { exit_code: 0 },
                    observed_at_ms: NOW_MS - 100,
                    command_hint: None,
                }],
                ..CallerObservations::default()
            },
        }],
    };
    let ok_outcome = run_wait_case("verified", &verified_in, true, None, &[]);
    assert_eq!(ok_outcome.disposition, WaitDisposition::CompletedVerified);

    // 2. Text-only inferred match without job receipt under --require-verified -> refused!
    let mut inferred_only = verified_in.clone();
    inferred_only.samples[0].observations.jobs.clear();
    let inf_outcome = run_wait_case(
        "inferred_only",
        &inferred_only,
        false,
        Some("robot.wait_unverified"),
        &[],
    );
    assert_eq!(
        inf_outcome.disposition,
        WaitDisposition::InferredOnlyNotVerified
    );

    // 3. Conflicting failed job receipt -> refused with robot.wait_conflict!
    let mut conflict_in = verified_in.clone();
    conflict_in.samples[0].observations.jobs[0].status = JobReceiptStatus::Failed {
        exit_code: Some(1),
        reason: Some("test failed".to_string()),
    };
    let conflict_outcome = run_wait_case(
        "conflict",
        &conflict_in,
        false,
        Some("robot.wait_conflict"),
        &[],
    );
    assert_eq!(
        conflict_outcome.disposition,
        WaitDisposition::ConflictingOutcome
    );

    // 4. Mid-wait permission revocation -> robot.policy_denied, ZERO canary text leak!
    let mut revoked_in = verified_in.clone();
    revoked_in.samples[0].capture.permission_granted = false;
    revoked_in.samples[0].visible_text = Some("BUILD SUCCEEDED CANARY_CLI_REVOKED_999".to_string());
    let revoked_outcome = run_wait_case(
        "revoked",
        &revoked_in,
        false,
        Some("robot.policy_denied"),
        &["CANARY_CLI_REVOKED_999"],
    );
    assert_eq!(
        revoked_outcome.disposition,
        WaitDisposition::AbortedPermissionRevoked
    );

    // 5. Mid-wait pane replacement -> robot.pane_replaced, ZERO canary text leak!
    let mut replaced_in = verified_in.clone();
    let new_inc = PaneIncarnation::new(7, 2)
        .with_uuid("pane-7-uuid-replaced")
        .with_topology(2, 1);
    replaced_in.samples[0].observed_incarnation = Some(new_inc.clone());
    replaced_in.samples[0].observations.jobs[0].pane_incarnation = new_inc;
    replaced_in.samples[0].visible_text =
        Some("BUILD SUCCEEDED CANARY_CLI_REPLACED_888".to_string());
    let replaced_outcome = run_wait_case(
        "replaced",
        &replaced_in,
        false,
        Some("robot.pane_replaced"),
        &["CANARY_CLI_REPLACED_888"],
    );
    assert_eq!(
        replaced_outcome.disposition,
        WaitDisposition::AbortedPaneReplaced
    );

    // 6. Stale + hidden/gapped samples -> robot.timeout, ZERO canary text leak!
    let mut stale_in = verified_in;
    stale_in.samples[0].observed_at_ms = NOW_MS - 30_000;
    stale_in.samples[0].observations.jobs[0].observed_at_ms = NOW_MS - 30_000;
    stale_in.samples[0].visible_text = Some("BUILD SUCCEEDED CANARY_CLI_STALE_777".to_string());
    let stale_outcome = run_wait_case(
        "stale",
        &stale_in,
        false,
        Some("robot.timeout"),
        &["CANARY_CLI_STALE_777"],
    );
    assert_eq!(stale_outcome.disposition, WaitDisposition::TimedOut);
    assert_eq!(stale_outcome.disqualified_samples, 1);
}
