//! Real-process CLI E2E verification for `ft replay post-incident` (GH #175).
//!
//! Spawns fresh `ft` binaries to verify:
//! 1. Operational post-incident capture publishes a sanitized, minimized
//!    regression artifact to the real corpus, and fresh `ft replay artifact inspect`
//!    and `ft replay diff --baseline <corpus_artifact> --override <fix.ftoverride>`
//!    processes reproduce the failing baseline and demonstrate the expected
//!    corrected outcome.
//! 2. `--dry-run` and operational runs with external integrations disabled
//!    perform zero external writes, report `real_delivery == false`, and scrub
//!    sensitive fixture markers before publication.
//! 3. Interrupting after artifact persistence and after tracker acceptance
//!    resumes cleanly without duplicate artifacts or issues while keeping
//!    denied, failed, and unknown notification outcomes explicitly visible.

use std::fs;
use std::path::Path;
use std::process::Command;

use frankenterm_core::replay_decision_graph::{DecisionEvent, DecisionType};
use serde_json::{Value, json};

const SENSITIVE_MARKER: &str = "CLI_FIXTURE_SECRET_MARKER_8841B";

fn write_incident_recording(path: &Path) -> String {
    let noise = DecisionEvent::new(
        DecisionType::PatternMatch,
        99,
        "noise.unrelated",
        "rule=noise;v=1",
        "background noise",
        json!({"noop": true}),
        None,
        Some(0.4),
        1_000,
    );
    let trigger = DecisionEvent::new(
        DecisionType::PatternMatch,
        5,
        "rate_limit.trigger",
        "rule=rate_limit_trigger;v=1",
        &format!(
            "pane=5 saw 429 with {SENSITIVE_MARKER} and sk-ant-api03-abcdefghijklmnopqrstuvwxyz1234567890abcdef"
        ),
        json!({"triggered": true}),
        Some(format!("parent-{SENSITIVE_MARKER}")),
        Some(0.99),
        2_000,
    );
    let mut failing = DecisionEvent::new(
        DecisionType::PolicyDecision,
        5,
        "policy.rate_limit.retry",
        "policy=immediate_retry;max=999",
        &format!("bad retry decision carrying {SENSITIVE_MARKER}"),
        json!({"decision": "allow_immediate_retry"}),
        Some(format!("parent-{SENSITIVE_MARKER}")),
        Some(0.96),
        2_020,
    );
    failing.triggered_by = Some(1);
    let def_hash = failing.definition_hash.clone();

    let events = vec![noise, trigger, failing];
    fs::write(path, serde_json::to_vec_pretty(&events).unwrap()).unwrap();
    def_hash
}

fn write_fix_override(path: &Path, baseline_def_hash: &str) {
    let toml = format!(
        r#"[meta]
name = "fix-cli-incident"
description = "Switch immediate retry to bounded backoff"
author = "e2e-test"

[[policy_overrides]]
policy_id = "policy.rate_limit.retry"
action = "replace"
new_rules = "policy=bounded_backoff;backoff_ms=5000;max=3"
expected_original_hash = "{baseline_def_hash}"
"#
    );
    fs::write(path, toml).unwrap();
}

fn ft_cmd(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.current_dir(cwd)
        .env("FT_WORKSPACE", cwd)
        .env("NO_COLOR", "1");
    cmd
}

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn cli_post_incident_operational_and_fresh_process_replay_prove_baseline_and_fix() {
    let tmp = tempfile::tempdir().unwrap();
    let recording = tmp.path().join("incident-cli.ftreplay");
    let override_file = tmp.path().join("fix-cli.ftoverride");
    let corpus_dir = tmp.path().join("tests/regression/replay");
    let ledger = tmp.path().join("tracker-ledger.json");
    let sink = tmp.path().join("notify-sink.json");

    let failing_hash = write_incident_recording(&recording);
    write_fix_override(&override_file, &failing_hash);

    // Process 1: run production `ft replay post-incident`.
    let out = ft_cmd(tmp.path())
        .args([
            "replay",
            "post-incident",
            "--incident-id",
            "INC-CLI-1",
            "--recording",
            recording.to_str().unwrap(),
            "--corpus-dir",
            corpus_dir.to_str().unwrap(),
            "--failing-rule",
            "policy.rate_limit.retry",
            "--context-window",
            "0",
            "--redact-marker",
            SENSITIVE_MARKER,
            "--override",
            override_file.to_str().unwrap(),
            "--tracker-ledger",
            ledger.to_str().unwrap(),
            "--notify-sink",
            sink.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("spawn ft replay post-incident");
    assert!(
        out.status.success(),
        "post-incident failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["pipeline"]["success"], true);
    assert_eq!(report["pipeline"]["simulated"], false);
    assert_eq!(report["pipeline"]["real_delivery"], true);
    assert_eq!(report["artifact_usable"], true);
    assert_eq!(report["override_verified"], true);
    assert_eq!(report["original_event_count"], 3);
    assert_eq!(report["minimized_event_count"], 2);
    let rel_path = report["artifact_rel_path"].as_str().unwrap();
    let persisted_file = corpus_dir.join(rel_path);
    let persisted_contents = fs::read_to_string(&persisted_file).unwrap();
    assert!(!persisted_contents.contains(SENSITIVE_MARKER));
    assert!(!persisted_contents.contains("sk-ant-api03-"));

    // Process 2 (fresh `ft` binary): inspect registered artifact from manifest.toml.
    let inspect = ft_cmd(tmp.path())
        .args(["replay", "artifact", "inspect", rel_path, "--json"])
        .output()
        .expect("spawn ft replay artifact inspect");
    assert!(
        inspect.status.success(),
        "artifact inspect failed: stderr={}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspect_json: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(inspect_json["file_exists"], true);
    assert_eq!(inspect_json["integrity_ok"], true);
    assert_eq!(inspect_json["entry"]["sha256"], report["artifact_sha256"]);

    // Process 3 (fresh `ft` binary): replay persisted corpus entry with fix override.
    let diff = ft_cmd(tmp.path())
        .args([
            "replay",
            "diff",
            "--baseline",
            persisted_file.to_str().unwrap(),
            "--override",
            override_file.to_str().unwrap(),
            "--robot",
        ])
        .output()
        .expect("spawn ft replay diff");
    assert!(
        diff.status.code() == Some(0) || diff.status.code() == Some(1),
        "unexpected replay diff exit {:?}: stderr={}",
        diff.status.code(),
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff_stdout = String::from_utf8_lossy(&diff.stdout);
    let diff_json: Value = serde_json::from_str(&diff_stdout)
        .unwrap_or_else(|e| panic!("invalid replay diff JSON ({e}): {diff_stdout}"));
    assert_eq!(diff_json["replay"]["summary"]["overridden_replaced"], 1);
    assert_eq!(
        diff_json["replay"]["summary"]["unmatched_override_count"],
        0
    );
    assert_eq!(
        diff_json["replay"]["summary"]["external_actions_executed"],
        0
    );
}

#[test]
fn cli_post_incident_dry_run_and_disabled_never_write_externally() {
    let tmp = tempfile::tempdir().unwrap();
    let recording = tmp.path().join("incident-dry.ftreplay");
    let corpus_dry = tmp.path().join("corpus-dry");
    let corpus_disabled = tmp.path().join("corpus-disabled");
    write_incident_recording(&recording);

    // Dry-run path: visibly simulated, zero corpus writes, zero real delivery.
    let dry = ft_cmd(tmp.path())
        .args([
            "replay",
            "post-incident",
            "--incident-id",
            "INC-CLI-DRY",
            "--recording",
            recording.to_str().unwrap(),
            "--corpus-dir",
            corpus_dry.to_str().unwrap(),
            "--webhook-url",
            "https://example.invalid/hook",
            "--dry-run",
            "--json",
        ])
        .output()
        .expect("spawn dry-run");
    assert!(dry.status.success());
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["simulated"], true);
    assert_eq!(dry_json["real_delivery"], false);
    assert!(!corpus_dry.exists());

    // Operational path with integrations disabled: scrubs markers, publishes
    // local artifact, never claims real delivery.
    let disabled = ft_cmd(tmp.path())
        .args([
            "replay",
            "post-incident",
            "--incident-id",
            "INC-CLI-DISABLED",
            "--recording",
            recording.to_str().unwrap(),
            "--corpus-dir",
            corpus_disabled.to_str().unwrap(),
            "--redact-marker",
            SENSITIVE_MARKER,
            "--json",
        ])
        .output()
        .expect("spawn disabled operational");
    assert!(disabled.status.success());
    let disabled_json: Value = serde_json::from_slice(&disabled.stdout).unwrap();
    assert_eq!(disabled_json["pipeline"]["simulated"], false);
    assert_eq!(disabled_json["pipeline"]["real_delivery"], false);
    assert_eq!(disabled_json["artifact_usable"], true);
    assert_eq!(
        disabled_json["tracker_receipt"]["outcome"]["status"],
        "disabled"
    );
    assert_eq!(
        disabled_json["notification_receipt"]["outcome"]["status"],
        "disabled"
    );
    let persisted =
        fs::read_to_string(disabled_json["artifact_full_path"].as_str().unwrap()).unwrap();
    assert!(!persisted.contains(SENSITIVE_MARKER));
}

#[cfg(unix)]
#[test]
fn cli_post_incident_interrupt_resume_and_notify_failure_visibility() {
    let tmp = tempfile::tempdir().unwrap();
    let recording = tmp.path().join("incident-resume.ftreplay");
    let corpus_dir = tmp.path().join("corpus-resume");
    let ledger = tmp.path().join("tracker-ledger.json");
    let fail_notify = tmp.path().join("notify-fail.sh");
    let unknown_notify = tmp.path().join("notify-unknown.sh");
    write_incident_recording(&recording);
    write_executable_script(&fail_notify, "#!/bin/sh\necho 'gateway 502' >&2\nexit 1\n");
    write_executable_script(
        &unknown_notify,
        "#!/bin/sh\necho 'ambiguous response'\nexit 0\n",
    );

    // Pass 1: interrupt right after artifact persistence.
    let p1 = ft_cmd(tmp.path())
        .args([
            "replay",
            "post-incident",
            "--incident-id",
            "INC-CLI-RESUME",
            "--recording",
            recording.to_str().unwrap(),
            "--corpus-dir",
            corpus_dir.to_str().unwrap(),
            "--redact-marker",
            SENSITIVE_MARKER,
            "--tracker-ledger",
            ledger.to_str().unwrap(),
            "--interrupt-after",
            "harvest_artifact",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!p1.status.success());
    let j1: Value = serde_json::from_slice(&p1.stdout).unwrap();
    assert_eq!(j1["interrupted"], true);
    assert_eq!(j1["artifact_usable"], true);
    assert!(!ledger.exists());

    // Pass 2: resume, accept tracker, interrupt right after create_bead.
    let p2 = ft_cmd(tmp.path())
        .args([
            "replay",
            "post-incident",
            "--incident-id",
            "INC-CLI-RESUME",
            "--recording",
            recording.to_str().unwrap(),
            "--corpus-dir",
            corpus_dir.to_str().unwrap(),
            "--redact-marker",
            SENSITIVE_MARKER,
            "--tracker-ledger",
            ledger.to_str().unwrap(),
            "--interrupt-after",
            "create_bead",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!p2.status.success());
    let j2: Value = serde_json::from_slice(&p2.stdout).unwrap();
    assert_eq!(j2["resumed_from_checkpoint"], true);
    assert_eq!(j2["interrupted"], true);
    assert_eq!(j2["tracker_receipt"]["outcome"]["status"], "created");
    let issue_id = j2["tracker_receipt"]["outcome"]["issue_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Pass 3: resume with Denied, Failed, and Unknown notification outcomes.
    for (flag, arg, expected_status) in [
        ("--notify-denied", "policy blocked webhook", "denied"),
        ("--notify-cmd", fail_notify.to_str().unwrap(), "failed"),
        ("--notify-cmd", unknown_notify.to_str().unwrap(), "unknown"),
    ] {
        let pn = ft_cmd(tmp.path())
            .args([
                "replay",
                "post-incident",
                "--incident-id",
                "INC-CLI-RESUME",
                "--recording",
                recording.to_str().unwrap(),
                "--corpus-dir",
                corpus_dir.to_str().unwrap(),
                "--redact-marker",
                SENSITIVE_MARKER,
                "--tracker-ledger",
                ledger.to_str().unwrap(),
                flag,
                arg,
                "--json",
            ])
            .output()
            .unwrap();
        assert!(!pn.status.success());
        let jn: Value = serde_json::from_slice(&pn.stdout).unwrap();
        assert_eq!(jn["resumed_from_checkpoint"], true);
        assert_eq!(jn["artifact_usable"], true);
        assert_eq!(jn["tracker_receipt"]["outcome"]["issue_id"], issue_id);
        assert_eq!(
            jn["notification_receipt"]["outcome"]["status"],
            expected_status
        );
    }

    // Confirm exactly 1 manifest entry and 1 tracker ledger entry (zero duplicates).
    let manifest = fs::read_to_string(corpus_dir.join("manifest.toml")).unwrap();
    assert_eq!(manifest.matches("[[artifacts]]").count(), 1);
    let ledger_json: Value = serde_json::from_str(&fs::read_to_string(&ledger).unwrap()).unwrap();
    assert_eq!(ledger_json["entries"].as_object().unwrap().len(), 1);
}
