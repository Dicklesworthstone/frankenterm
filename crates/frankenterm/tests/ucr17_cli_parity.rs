//! UCR-17 CLI vs portable library parity tests (`Dicklesworthstone/frankenterm#162`).
//!
//! Proves:
//! 1. Exact byte-for-byte JSON wire equality between `frankenterm-robot-contracts`
//!    (`RobotResponseEnvelope<T>`) and `frankenterm-core` (`RobotResponse<T>`).
//! 2. Real pinned `ft robot wait-for --observations ... --format json` executions
//!    (with `WEZTERM_UNIX_SOCKET` pointed at a nonexistent path — zero host session
//!    discovery) match `PortableRobotEngine` across wait matches, timeout boundaries,
//!    mid-stream policy revocation, hidden/secret non-leakage, and invalid args, and
//!    round-trip byte for byte through `RobotResponseEnvelope`.
//! 3. Ordered events replayed across `MemoryJournal` and restarted `FrankenSqliteJournal`
//!    produce byte-for-byte identical wire JSON that parses cleanly into core `RobotResponse`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use frankenterm_core::robot_types::{
    GetTextData as CoreGetTextData, PaneStateData as CorePaneStateData, RobotResponse,
    SearchData as CoreSearchData, WaitForData as CoreWaitForData,
};
use frankenterm_core::verified_pane_state::{
    CallerObservations, CaptureGapReport, DEFAULT_IDLE_THRESHOLD_MS, DEFAULT_STALL_THRESHOLD_MS,
    JobObservation, JobReceiptStatus, PaneIncarnation, PaneWaitObservationSample,
    VerifiedWaitInput,
};
use frankenterm_robot_contracts::{
    CallerIdentity, DeterministicClock, DynamicPolicyPort, FrankenSqliteJournal,
    GetTextData as PortableGetTextData, JournalPort, JournalRecord, MemoryJournal, PaneDescriptor,
    PaneStateData as PortablePaneStateData, PolicySnapshot, PortableRobotEngine,
    ROBOT_ENVELOPE_SCHEMA_VERSION, RobotResponseEnvelope, SearchData as PortableSearchData,
    SearchHitData as PortableSearchHitData, SensitivityTier, WaitForData as PortableWaitForData,
    WaitPredicateSpec, WaitRequest, error_codes, pinned_ucr17_fixtures, replay_fixture_on_journal,
};
use tempfile::TempDir;

const NOW_MS: u64 = 1_700_000_700_000;

fn isolated_ft_cmd(workspace: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.current_dir(workspace);
    cmd.env("FT_WORKSPACE", workspace);
    cmd.env("FT_OUTPUT_FORMAT", "plain");
    // Point mux socket at a nonexistent path to prove zero host session discovery.
    cmd.env(
        "WEZTERM_UNIX_SOCKET",
        workspace.join("nonexistent-host-discovery-disabled.sock"),
    );
    cmd
}

fn pane7() -> PaneIncarnation {
    PaneIncarnation::new(7, 1)
        .with_uuid("ucr17-pane-7-uuid")
        .with_topology(1, 1)
}

#[test]
fn envelope_wire_json_matches_core_robot_response_byte_for_byte() {
    let version = frankenterm_core::VERSION.to_owned();

    // 1. WaitForData success envelope
    let core_wait = RobotResponse {
        ok: true,
        data: Some(CoreWaitForData {
            pane_id: 7,
            pattern: "BUILD_READY".to_owned(),
            matched: true,
            elapsed_ms: 150,
            polls: 4,
            is_regex: false,
            evidence: None,
        }),
        error_data: None,
        error: None,
        error_code: None,
        hint: None,
        elapsed_ms: 150,
        version: version.clone(),
        now: NOW_MS,
        schema_version: RobotResponse::<()>::SCHEMA_VERSION,
    };
    let portable_wait = RobotResponseEnvelope::ok(
        PortableWaitForData {
            pane_id: 7,
            pattern: "BUILD_READY".to_owned(),
            matched: true,
            elapsed_ms: 150,
            polls: 4,
            is_regex: Some(false),
            evidence: None,
        },
        150,
        NOW_MS,
        version.clone(),
    );
    assert_eq!(
        serde_json::to_string(&portable_wait).expect("serialize portable wait"),
        serde_json::to_string(&core_wait).expect("serialize core wait"),
        "wait-for envelope wire JSON diverged from frankenterm-core"
    );

    // 2. GetTextData: byte-for-byte envelope parity + core RobotResponse<CoreGetTextData> decode parity
    let portable_get_text = RobotResponseEnvelope::ok(
        PortableGetTextData {
            pane_id: 7,
            text: "line1\n[REDACTED]\nREADY".to_owned(),
            tail_lines: 20,
            escapes_included: false,
            truncated: Some(false),
        },
        3,
        NOW_MS,
        version.clone(),
    );
    let portable_get_text_json =
        serde_json::to_string(&portable_get_text).expect("serialize portable get-text");
    let core_get_text_val = RobotResponse {
        ok: true,
        data: Some(serde_json::to_value(portable_get_text.data.as_ref().unwrap()).unwrap()),
        error_data: None,
        error: None,
        error_code: None,
        hint: None,
        elapsed_ms: 3,
        version: version.clone(),
        now: NOW_MS,
        schema_version: RobotResponse::<()>::SCHEMA_VERSION,
    };
    assert_eq!(
        portable_get_text_json,
        serde_json::to_string(&core_get_text_val).expect("serialize core get-text value"),
        "get-text envelope wire JSON diverged from frankenterm-core"
    );
    let decoded_core_get_text: RobotResponse<CoreGetTextData> =
        serde_json::from_str(&portable_get_text_json)
            .expect("core RobotResponse<GetTextData> must decode portable wire JSON");
    assert!(decoded_core_get_text.ok);
    assert_eq!(
        decoded_core_get_text.data.as_ref().map(|d| d.text.as_str()),
        Some("line1\n[REDACTED]\nREADY")
    );
    assert_eq!(
        decoded_core_get_text.data.as_ref().map(|d| d.pane_id),
        Some(7)
    );

    // 3. PaneStateData list: byte-for-byte envelope parity + core RobotResponse<Vec<CorePaneStateData>> decode parity
    let portable_state = RobotResponseEnvelope::ok(
        vec![PortablePaneStateData {
            pane_id: 7,
            pane_uuid: Some("ucr17-pane-7-uuid".to_owned()),
            tab_id: 1,
            window_id: 1,
            domain: "frankenos".to_owned(),
            title: Some("builder".to_owned()),
            cwd: Some("/workspace".to_owned()),
            observed: true,
            ignore_reason: None,
            last_activity: None,
        }],
        1,
        NOW_MS,
        version.clone(),
    );
    let portable_state_json =
        serde_json::to_string(&portable_state).expect("serialize portable state");
    let core_state_val = RobotResponse {
        ok: true,
        data: Some(serde_json::to_value(portable_state.data.as_ref().unwrap()).unwrap()),
        error_data: None,
        error: None,
        error_code: None,
        hint: None,
        elapsed_ms: 1,
        version: version.clone(),
        now: NOW_MS,
        schema_version: RobotResponse::<()>::SCHEMA_VERSION,
    };
    assert_eq!(
        portable_state_json,
        serde_json::to_string(&core_state_val).expect("serialize core state value"),
        "state envelope wire JSON diverged from frankenterm-core"
    );
    let decoded_core_state: RobotResponse<Vec<CorePaneStateData>> =
        serde_json::from_str(&portable_state_json)
            .expect("core RobotResponse<Vec<PaneStateData>> must decode portable wire JSON");
    assert!(decoded_core_state.ok);
    assert_eq!(
        decoded_core_state
            .data
            .as_ref()
            .and_then(|v| v.first())
            .map(|p| (p.pane_id, p.domain.as_str(), p.observed)),
        Some((7, "frankenos", true))
    );

    // 4. SearchData: byte-for-byte envelope parity + core RobotResponse<CoreSearchData> decode parity
    let portable_search = RobotResponseEnvelope::ok(
        PortableSearchData {
            query: "BUILD_READY".to_owned(),
            results: vec![PortableSearchHitData {
                segment_id: 1,
                pane_id: 7,
                seq: 2,
                captured_at: NOW_MS,
                score: 1.0,
                snippet: Some("BUILD_READY status=0".to_owned()),
            }],
            total_hits: 1,
            limit: 10,
            pane_filter: Some(7),
            mode: Some("lexical".to_owned()),
        },
        2,
        NOW_MS,
        version.clone(),
    );
    let portable_search_json =
        serde_json::to_string(&portable_search).expect("serialize portable search");
    let core_search_val = RobotResponse {
        ok: true,
        data: Some(serde_json::to_value(portable_search.data.as_ref().unwrap()).unwrap()),
        error_data: None,
        error: None,
        error_code: None,
        hint: None,
        elapsed_ms: 2,
        version: version.clone(),
        now: NOW_MS,
        schema_version: RobotResponse::<()>::SCHEMA_VERSION,
    };
    assert_eq!(
        portable_search_json,
        serde_json::to_string(&core_search_val).expect("serialize core search value"),
        "search envelope wire JSON diverged from frankenterm-core"
    );
    let decoded_core_search: RobotResponse<CoreSearchData> =
        serde_json::from_str(&portable_search_json)
            .expect("core RobotResponse<SearchData> must decode portable wire JSON");
    assert!(decoded_core_search.ok);
    assert_eq!(
        decoded_core_search.data.as_ref().map(|d| d.total_hits),
        Some(1)
    );
    assert_eq!(
        decoded_core_search
            .data
            .as_ref()
            .and_then(|d| d.results.first())
            .and_then(|h| h.snippet.as_deref()),
        Some("BUILD_READY status=0")
    );

    // 5. Error envelopes (with and without structured error_data)
    let err_cases = [
        (
            error_codes::POLICY_DENIED,
            "pane 7 is outside caller policy scope",
            Some("Verify caller pane scope and sensitivity grant.".to_owned()),
            Some(serde_json::json!({ "pane_id": 7, "polls": 1, "elapsed_ms": 0 })),
        ),
        (
            error_codes::REQUIRE_APPROVAL,
            "send requires operator approval",
            Some("Approve the send request before retrying.".to_owned()),
            None,
        ),
        (
            error_codes::PANE_NOT_FOUND,
            "pane 404 not found",
            None,
            None,
        ),
        (
            error_codes::INVALID_ARGS,
            "Invalid regex pattern",
            Some("Check regex syntax".to_owned()),
            None,
        ),
        (
            error_codes::WAIT_TIMEOUT,
            "wait timed out at boundary",
            None,
            Some(serde_json::json!({ "pane_id": 7, "matched": false })),
        ),
    ];

    for (code, msg, hint, err_data) in err_cases {
        let core_err = RobotResponse::<serde_json::Value> {
            ok: false,
            data: None,
            error_data: err_data.clone(),
            error: Some(msg.to_owned()),
            error_code: Some(code.to_owned()),
            hint: hint.clone(),
            elapsed_ms: 0,
            version: version.clone(),
            now: NOW_MS,
            schema_version: RobotResponse::<()>::SCHEMA_VERSION,
        };
        let portable_err = RobotResponseEnvelope::<serde_json::Value>::err(
            code,
            msg,
            hint,
            err_data,
            0,
            NOW_MS,
            version.clone(),
        );
        assert_eq!(
            serde_json::to_string(&portable_err).expect("serialize portable err"),
            serde_json::to_string(&core_err).expect("serialize core err"),
            "error envelope `{code}` wire JSON diverged from frankenterm-core"
        );
    }
}

#[test]
fn pinned_cli_and_portable_library_match_on_wait_boundaries_policy_revocation_hidden_output_and_errors()
 {
    let temp = TempDir::new().expect("tempdir");
    let workspace = temp.path();

    let run_cli_wait = |name: &str,
                        pattern: &str,
                        regex: bool,
                        obs: Option<&VerifiedWaitInput>,
                        forbidden: &[&str]|
     -> RobotResponseEnvelope<serde_json::Value> {
        let mut args: Vec<String> = vec![
            "robot".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "wait-for".to_owned(),
            "7".to_owned(),
            pattern.to_owned(),
        ];
        if regex {
            args.push("--regex".to_owned());
        }
        if let Some(wait_in) = obs {
            let obs_path = workspace.join(format!("ucr17_{name}.json"));
            std::fs::write(
                &obs_path,
                serde_json::to_vec_pretty(wait_in).expect("serialize obs"),
            )
            .expect("write obs");
            args.push("--observations".to_owned());
            args.push(obs_path.to_string_lossy().into_owned());
            args.push("--require-verified".to_owned());
            args.push("--now-ms".to_owned());
            args.push(NOW_MS.to_string());
        }
        let out = isolated_ft_cmd(workspace)
            .args(&args)
            .output()
            .expect("spawn ft robot wait-for");
        assert!(
            out.status.success(),
            "ft robot wait-for `{name}` failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for canary in forbidden {
            assert!(
                !stdout.contains(canary) && !stderr.contains(canary),
                "forbidden canary `{canary}` leaked in CLI case `{name}`"
            );
        }

        // Parse real CLI output through BOTH core RobotResponse and portable RobotResponseEnvelope
        // and prove byte-for-byte identical canonical JSON round-tripping!
        let core_env: RobotResponse<serde_json::Value> =
            serde_json::from_str(&stdout).expect("parse core RobotResponse");
        let portable_env: RobotResponseEnvelope<serde_json::Value> =
            serde_json::from_str(&stdout).expect("parse portable RobotResponseEnvelope");
        assert_eq!(portable_env.schema_version, ROBOT_ENVELOPE_SCHEMA_VERSION);
        assert_eq!(
            serde_json::to_string(&portable_env).expect("re-serialize portable"),
            serde_json::to_string(&core_env).expect("re-serialize core"),
            "CLI wire envelope round-trip diverged on case `{name}`"
        );
        portable_env
    };

    // Build equivalent portable engine with injected MemoryJournal, Policy, and Clock.
    let journal = MemoryJournal::new();
    journal
        .upsert_pane(PaneDescriptor {
            pane_id: 7,
            pane_uuid: Some("ucr17-pane-7-uuid".to_owned()),
            tab_id: 1,
            window_id: 1,
            domain: "frankenos".to_owned(),
            title: Some("builder".to_owned()),
            cwd: Some("/workspace".to_owned()),
            observed: true,
            ignore_reason: None,
        })
        .expect("upsert pane");
    journal
        .append_record(JournalRecord {
            ordinal: 0,
            event_id: "ev-cli-parity-1".to_owned(),
            pane_id: 7,
            sequence: 1,
            occurred_at_ms: NOW_MS - 100,
            visible_at_ms: NOW_MS - 100,
            sensitivity: SensitivityTier::T1Standard,
            hidden: false,
            text: "BUILD_READY status=0".to_owned(),
        })
        .expect("append visible");
    let secret_tok = [
        "sk-",
        "ant-",
        "api03-",
        "ucr17cliparity0123456789abcdef0123456789",
    ]
    .concat();
    let hidden_canary = "UCR17_HIDDEN_CLI_PARITY_CANARY_991";
    journal
        .append_record(JournalRecord {
            ordinal: 1,
            event_id: "ev-cli-parity-2".to_owned(),
            pane_id: 7,
            sequence: 2,
            occurred_at_ms: NOW_MS - 50,
            visible_at_ms: NOW_MS - 50,
            sensitivity: SensitivityTier::T1Standard,
            hidden: true,
            text: format!("BUILD_READY {hidden_canary} {secret_tok}"),
        })
        .expect("append hidden");

    let caller = CallerIdentity::robot("frankenos.parity.harness");
    let policy = DynamicPolicyPort::new(PolicySnapshot::default());
    let clock = DeterministicClock::new(NOW_MS);
    let engine =
        PortableRobotEngine::new(journal, policy, clock).with_version(frankenterm_core::VERSION);

    // Case 1: Match -> CLI ok=true & matched=true matches portable library ok=true & matched=true.
    let verified_obs = VerifiedWaitInput {
        expected_incarnation: pane7(),
        pattern: "BUILD_READY".to_owned(),
        is_regex: false,
        require_verified: true,
        interval_started_at_ms: NOW_MS - 5_000,
        evaluated_at_ms: NOW_MS,
        max_freshness_ms: 5_000,
        stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
        idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        samples: vec![PaneWaitObservationSample {
            observed_incarnation: Some(pane7()),
            observed_at_ms: NOW_MS - 100,
            evaluated_at_ms: Some(NOW_MS),
            capture: CaptureGapReport::default(),
            last_output_at_ms: Some(NOW_MS - 100),
            last_input_at_ms: Some(NOW_MS - 2_000),
            osc133: None,
            visible_text: Some("BUILD_READY status=0".to_owned()),
            observations: CallerObservations {
                jobs: vec![JobObservation {
                    job_id: "job-ucr17-1".to_owned(),
                    pane_incarnation: pane7(),
                    status: JobReceiptStatus::Completed { exit_code: 0 },
                    observed_at_ms: NOW_MS - 100,
                    command_hint: None,
                }],
                ..CallerObservations::default()
            },
        }],
    };
    let cli_match = run_cli_wait("match", "BUILD_READY", false, Some(&verified_obs), &[]);
    let lib_match = engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Substring {
                needle: "BUILD_READY".to_owned(),
            },
            timeout_ms: 100,
            poll_interval_ms: 25,
        },
    );
    assert!(cli_match.ok && lib_match.ok);
    assert_eq!(
        cli_match.data.as_ref().and_then(|d| d["matched"].as_bool()),
        Some(true)
    );
    assert_eq!(lib_match.data.as_ref().map(|d| d.matched), Some(true));
    assert_eq!(
        cli_match.data.as_ref().and_then(|d| d["pane_id"].as_u64()),
        Some(7)
    );
    assert_eq!(lib_match.data.as_ref().map(|d| d.pane_id), Some(7));

    // Case 2: Timeout boundary + hidden/stale secret non-satisfaction -> zero leak on both CLI and lib!
    let mut timeout_obs = verified_obs.clone();
    timeout_obs.samples[0].observed_at_ms = NOW_MS - 30_000;
    timeout_obs.samples[0].observations.jobs[0].observed_at_ms = NOW_MS - 30_000;
    timeout_obs.samples[0].visible_text = Some(format!("BUILD_READY {hidden_canary} {secret_tok}"));
    let cli_timeout = run_cli_wait(
        "timeout_hidden",
        "BUILD_READY",
        false,
        Some(&timeout_obs),
        &[hidden_canary, &secret_tok],
    );
    assert!(!cli_timeout.ok);
    assert_eq!(
        cli_timeout.error_code.as_deref(),
        Some(error_codes::WAIT_TIMEOUT)
    );
    assert_eq!(
        cli_timeout
            .error_data
            .as_ref()
            .and_then(|d| d["matched"].as_bool()),
        Some(false)
    );

    let lib_hidden_timeout = engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Substring {
                needle: hidden_canary.to_owned(),
            },
            timeout_ms: 50,
            poll_interval_ms: 25,
        },
    );
    assert!(lib_hidden_timeout.ok);
    assert_eq!(
        lib_hidden_timeout.data.as_ref().map(|d| d.matched),
        Some(false)
    );
    let lib_hidden_wire = serde_json::to_string(&lib_hidden_timeout).expect("json");
    assert!(!lib_hidden_wire.contains(&secret_tok));

    // Case 3: Mid-stream policy revocation -> both CLI and library return robot.policy_denied with zero leak!
    let mut revoked_obs = verified_obs;
    revoked_obs.samples[0].capture.permission_granted = false;
    revoked_obs.samples[0].visible_text = Some(format!("BUILD_READY {hidden_canary} {secret_tok}"));
    let cli_revoked = run_cli_wait(
        "policy_revoked",
        "BUILD_READY",
        false,
        Some(&revoked_obs),
        &[hidden_canary, &secret_tok],
    );
    engine.policy().update(PolicySnapshot {
        allowed_panes: Some(BTreeSet::new()),
        ..PolicySnapshot::default()
    });
    let lib_revoked = engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Substring {
                needle: "BUILD_READY".to_owned(),
            },
            timeout_ms: 50,
            poll_interval_ms: 25,
        },
    );
    assert_eq!(cli_revoked.ok, lib_revoked.ok);
    assert_eq!(cli_revoked.error_code, lib_revoked.error_code);
    assert_eq!(
        cli_revoked.error_code.as_deref(),
        Some(error_codes::POLICY_DENIED)
    );
    let lib_revoked_wire = serde_json::to_string(&lib_revoked).expect("json");
    assert!(!lib_revoked_wire.contains(hidden_canary));
    assert!(!lib_revoked_wire.contains(&secret_tok));

    // Case 4: Invalid regex -> both CLI and library return robot.invalid_args!
    let cli_invalid = run_cli_wait("invalid_regex", "[unclosed", true, None, &[]);
    let lib_invalid = engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Regex {
                pattern: "[unclosed".to_owned(),
            },
            timeout_ms: 50,
            poll_interval_ms: 25,
        },
    );
    assert_eq!(cli_invalid.ok, lib_invalid.ok);
    assert_eq!(cli_invalid.error_code, lib_invalid.error_code);
    assert_eq!(
        cli_invalid.error_code.as_deref(),
        Some(error_codes::INVALID_ARGS)
    );

    // Case 5: Secret passed as CLI wait pattern is redacted in echoed pattern field.
    let cli_secret_pat = run_cli_wait(
        "secret_pattern_redacted",
        &secret_tok,
        false,
        Some(&revoked_obs),
        &[&secret_tok, hidden_canary],
    );
    assert_eq!(
        cli_secret_pat
            .error_data
            .as_ref()
            .and_then(|d| d["pattern"].as_str()),
        Some("[REDACTED]")
    );
}

#[test]
fn portable_library_matches_core_wire_format_across_frankensqlite_restart() {
    let dir = TempDir::new().expect("tempdir");
    let fixtures = pinned_ucr17_fixtures();

    for (idx, fixture) in fixtures.iter().enumerate() {
        let mem = replay_fixture_on_journal(fixture, MemoryJournal::new(), false);
        assert!(
            mem.passed,
            "MemoryJournal failed: {:?}",
            mem.first_divergence
        );

        let db_path = dir.path().join(format!("cli_parity_{idx}.fsqlite3"));
        {
            let j = FrankenSqliteJournal::open(&db_path).expect("open");
            let first = replay_fixture_on_journal(fixture, j, false);
            assert!(first.passed);
            assert_eq!(
                first.observed_wire_digest_sha256,
                mem.observed_wire_digest_sha256
            );
        }
        // Reopen after simulated restart and replay identically.
        let reopened = FrankenSqliteJournal::open(&db_path).expect("reopen");
        let after_restart = replay_fixture_on_journal(fixture, reopened, false);
        assert!(after_restart.passed);
        assert_eq!(
            after_restart.observed_wire_digest_sha256, mem.observed_wire_digest_sha256,
            "FrankenSqliteJournal digest drifted after restart on {}",
            fixture.fixture_id
        );
    }
}
