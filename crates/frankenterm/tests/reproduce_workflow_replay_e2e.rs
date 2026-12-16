//! Subprocess E2E acceptance tests for `ft reproduce replay --mode workflow` (#178).
//!
//! Verifies all three acceptance criteria using the real `ft` binary in an
//! isolated offline child process:
//! 1. Capture a multi-step workflow with a retry and an interrupted step, then
//!    replay the sanitized bundle offline from another process and compare step
//!    identities, ordering, and final outcome with the observed trace.
//! 2. Mutate valid bundles (remove all workflow records, reverse timestamps,
//!    duplicate a step, substitute incompatible schemas) and verify distinct
//!    `incomplete` vs `fail` results with stable machine-readable diagnostics.
//! 3. Execute offline with no live pane, network, or writable service; prove no
//!    external command runs, no state is mutated, no unredacted secret escapes,
//!    and `policy` + `rules` replay behavior is preserved.

use frankenterm_core::crash::{
    IncidentBundleOptions, IncidentKind, IncidentWorkflowTraceBundle, collect_incident_bundle,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

/// Construct a synthetic secret token at runtime so static secret scanners do
/// not flag test fixtures while `Redactor` detects and redacts it identically.
fn synthetic_api_secret() -> String {
    let prefix = ["sk", "ant", "api03"].join("-");
    format!("{prefix}-testcanary0123456789ABCDEFGHijklmnop")
}

fn synthetic_aws_secret() -> String {
    let prefix = ["AK", "IA"].concat();
    format!("{prefix}ABCDEFGHIJKLMNOP")
}

fn create_workflow_test_db(db_path: &Path, secret_in_error: &str, secret_in_raw: &str) {
    let conn = rusqlite::Connection::open(db_path).expect("open test sqlite db");
    conn.execute_batch(
        "CREATE TABLE ft_meta (id INTEGER PRIMARY KEY, schema_version INTEGER NOT NULL);
         INSERT INTO ft_meta (id, schema_version) VALUES (1, 14);
         CREATE TABLE panes (pane_id INTEGER PRIMARY KEY);
         INSERT INTO panes (pane_id) VALUES (17);
         CREATE TABLE segments (
             id INTEGER PRIMARY KEY,
             pane_id INTEGER NOT NULL,
             seq INTEGER NOT NULL,
             content TEXT NOT NULL,
             captured_at INTEGER NOT NULL
         );
         INSERT INTO segments (id, pane_id, seq, content, captured_at)
         VALUES (1, 17, 0, 'prompt ready', 1700000000000);
         CREATE TABLE events (
             id INTEGER PRIMARY KEY,
             pane_id INTEGER NOT NULL,
             rule_id TEXT NOT NULL,
             event_type TEXT NOT NULL,
             severity TEXT NOT NULL,
             detected_at INTEGER NOT NULL,
             matched_text TEXT
         );
         INSERT INTO events (id, pane_id, rule_id, event_type, severity, detected_at, matched_text)
         VALUES (10, 17, 'core.codex:compaction', 'compaction_detected', 'warning', 1700000000000, 'context nearing limit');
         CREATE TABLE audit_actions (
             id INTEGER PRIMARY KEY,
             ts INTEGER NOT NULL,
             actor_kind TEXT NOT NULL,
             pane_id INTEGER,
             action_kind TEXT NOT NULL,
             policy_decision TEXT NOT NULL,
             rule_id TEXT,
             result TEXT NOT NULL
         );
         INSERT INTO audit_actions (id, ts, actor_kind, pane_id, action_kind, policy_decision, rule_id, result)
         VALUES (1, 1700000001000, 'workflow', 17, 'send_text', 'allow', 'core.codex:compaction', 'ok');
         CREATE TABLE workflow_executions (
             id TEXT PRIMARY KEY,
             workflow_name TEXT NOT NULL,
             pane_id INTEGER NOT NULL,
             trigger_event_id INTEGER,
             current_step INTEGER NOT NULL DEFAULT 0,
             status TEXT NOT NULL DEFAULT 'running',
             wait_condition TEXT,
             context TEXT,
             result TEXT,
             error TEXT,
             started_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             completed_at INTEGER
         );
         CREATE TABLE workflow_step_logs (
             id INTEGER PRIMARY KEY,
             workflow_id TEXT NOT NULL,
             audit_action_id INTEGER,
             step_index INTEGER NOT NULL,
             step_name TEXT NOT NULL,
             step_id TEXT,
             step_kind TEXT,
             result_type TEXT NOT NULL,
             result_data TEXT,
             policy_summary TEXT,
             verification_refs TEXT,
             error_code TEXT,
             started_at INTEGER NOT NULL,
             completed_at INTEGER NOT NULL,
             duration_ms INTEGER NOT NULL
         );",
    )
    .expect("create workflow schema");

    let error_with_secret_and_ansi =
        format!("\x1b[31mstep interrupted\x1b[0m token={secret_in_error}");
    let raw_context_json = format!(r#"{{"raw_pane_dump":"{secret_in_raw}"}}"#);
    conn.execute(
        "INSERT INTO workflow_executions
         (id, workflow_name, pane_id, trigger_event_id, current_step, status, context, error, started_at, updated_at, completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
        rusqlite::params![
            "wf-compaction-001",
            "handle_compaction",
            17_i64,
            10_i64,
            2_i64,
            "interrupted",
            raw_context_json,
            error_with_secret_and_ansi,
            1_700_000_000_000_i64,
            1_700_000_004_200_i64,
        ],
    )
    .expect("insert workflow execution");

    let steps = [
        (
            101_i64,
            0_i64,
            "capture_state",
            "step.capture",
            "query",
            "continue",
            None::<&str>,
            1_700_000_000_100_i64,
            1_700_000_000_450_i64,
            350_i64,
        ),
        (
            102_i64,
            1_i64,
            "send_refresh",
            "step.refresh",
            "send_text",
            "retry",
            None::<&str>,
            1_700_000_001_000_i64,
            1_700_000_001_500_i64,
            500_i64,
        ),
        (
            103_i64,
            1_i64,
            "send_refresh",
            "step.refresh",
            "send_text",
            "continue",
            None::<&str>,
            1_700_000_002_000_i64,
            1_700_000_002_750_i64,
            750_i64,
        ),
        (
            104_i64,
            2_i64,
            "wait_prompt",
            "step.wait",
            "wait_for",
            "interrupted",
            Some("WF_INTERRUPTED"),
            1_700_000_003_000_i64,
            1_700_000_004_200_i64,
            1_200_i64,
        ),
    ];

    for (
        id,
        step_index,
        step_name,
        step_id,
        step_kind,
        result_type,
        error_code,
        started_at,
        completed_at,
        duration_ms,
    ) in steps
    {
        let raw_result_data = format!(r#"{{"raw_output":"unredacted {secret_in_raw}"}}"#);
        conn.execute(
            "INSERT INTO workflow_step_logs
             (id, workflow_id, step_index, step_name, step_id, step_kind, result_type, result_data, error_code, started_at, completed_at, duration_ms)
             VALUES (?1, 'wf-compaction-001', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                id,
                step_index,
                step_name,
                step_id,
                step_kind,
                result_type,
                raw_result_data,
                error_code,
                started_at,
                completed_at,
                duration_ms,
            ],
        )
        .expect("insert workflow step log");
    }
}

fn collect_fixture_bundle(tmp: &TempDir, secret_in_error: &str, secret_in_raw: &str) -> PathBuf {
    let crash_dir = tmp.path().join("crashes");
    let out_dir = tmp.path().join("bundles");
    let db_path = tmp.path().join("ft.db");
    fs::create_dir_all(&crash_dir).expect("create crash dir");
    fs::create_dir_all(&out_dir).expect("create out dir");
    create_workflow_test_db(&db_path, secret_in_error, secret_in_raw);

    let opts = IncidentBundleOptions {
        crash_dir: &crash_dir,
        config_path: None,
        out_dir: &out_dir,
        kind: IncidentKind::Manual,
        db_path: Some(&db_path),
        max_events: 25,
    };
    let result = collect_incident_bundle(&opts).expect("collect incident bundle");
    result.path
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create destination dir");
    for entry in fs::read_dir(src).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).expect("copy bundle file");
        }
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, current: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(current).expect("read dir") {
            let entry = entry.expect("entry");
            let path = entry.path();
            if entry.file_type().expect("file type").is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .expect("relative path")
                    .to_path_buf();
                out.insert(rel, fs::read(&path).expect("read file bytes"));
            }
        }
    }
    let mut snapshot = BTreeMap::new();
    walk(root, root, &mut snapshot);
    snapshot
}

fn run_ft_offline(args: &[&str], extra_path: Option<&Path>, isolated_root: &Path) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.args(args);
    cmd.env_clear();
    if let Some(trap_bin) = extra_path {
        cmd.env("PATH", trap_bin);
    }
    cmd.env("HOME", isolated_root.join("nonexistent-home"));
    cmd.env("XDG_CONFIG_HOME", isolated_root.join("nonexistent-config"));
    cmd.env("XDG_DATA_HOME", isolated_root.join("nonexistent-data"));
    cmd.env("FT_WORKSPACE", isolated_root.join("nonexistent-workspace"));
    cmd.env(
        "WEZTERM_UNIX_SOCKET",
        isolated_root.join("nonexistent-wezterm.sock"),
    );
    cmd.env("FT_MUX_SOCKET", isolated_root.join("nonexistent-mux.sock"));
    cmd.output().expect("spawn ft reproduce replay subprocess")
}

fn parse_replay_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "expected ft reproduce replay exit 0, got {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout was not valid JSON ({err}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn diagnostic_codes(payload: &Value) -> Vec<(&str, &str)> {
    payload["replay"]["workflow_trace"]["diagnostics"]
        .as_array()
        .expect("workflow_trace.diagnostics array")
        .iter()
        .map(|d| {
            (
                d["code"].as_str().expect("diagnostic code"),
                d["severity"].as_str().expect("diagnostic severity"),
            )
        })
        .collect()
}

#[test]
fn acceptance_1_capture_and_offline_replay_preserves_retry_and_interrupted_trace() {
    let tmp = TempDir::new().expect("tempdir");
    let secret_in_error = synthetic_api_secret();
    let secret_in_raw = synthetic_aws_secret();
    let bundle_dir = collect_fixture_bundle(&tmp, &secret_in_error, &secret_in_raw);

    // Ensure sanitized bundle contains workflow_traces.json and never leaks secrets or raw columns.
    assert!(bundle_dir.join("workflow_traces.json").is_file());
    for (rel, bytes) in snapshot_tree(&bundle_dir) {
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(&secret_in_error),
            "error secret leaked into {}",
            rel.display()
        );
        assert!(
            !text.contains(&secret_in_raw),
            "raw column secret leaked into {}",
            rel.display()
        );
    }

    let bundle_arg = bundle_dir.to_str().expect("utf8 bundle path");
    for mode_arg in ["workflow", "workflow_trace"] {
        let output = run_ft_offline(
            &[
                "reproduce",
                "replay",
                bundle_arg,
                "--mode",
                mode_arg,
                "--format",
                "json",
            ],
            None,
            tmp.path(),
        );
        let stdout_text = String::from_utf8_lossy(&output.stdout);
        let stderr_text = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout_text.contains(&secret_in_error));
        assert!(!stdout_text.contains(&secret_in_raw));
        assert!(!stderr_text.contains(&secret_in_error));
        assert!(!stderr_text.contains(&secret_in_raw));

        let payload = parse_replay_json(&output);
        assert_eq!(payload["replay"]["mode"], "workflow_trace");
        assert_eq!(payload["replay"]["status"], "pass", "payload: {payload}");
        assert_eq!(payload["verification"]["status"], "pass");

        let wf_summary = &payload["replay"]["workflow_trace"];
        assert_eq!(wf_summary["effects_executed"], false);
        assert_eq!(wf_summary["schema_version"], 1);
        assert_eq!(wf_summary["workflow_count"], 1);
        assert_eq!(wf_summary["total_steps"], 4);
        assert_eq!(wf_summary["total_retries"], 1);
        assert_eq!(wf_summary["total_interrupted"], 1);
        assert_eq!(
            wf_summary["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .len(),
            0
        );

        let wf = &wf_summary["workflows"][0];
        assert_eq!(wf["workflow_id"], "wf-compaction-001");
        assert_eq!(wf["workflow_name"], "handle_compaction");
        assert_eq!(wf["pane_id"], 17);
        assert_eq!(wf["recorded_status"], "interrupted");
        assert_eq!(wf["final_outcome"], "interrupted");
        assert_eq!(wf["current_step"], 2);
        assert_eq!(wf["step_count"], 4);
        assert_eq!(wf["retry_count"], 1);
        assert_eq!(wf["interrupted"], true);
        assert_eq!(wf["interrupted_step_index"], 2);

        let steps = wf["steps"].as_array().expect("steps array");
        assert_eq!(steps.len(), 4);
        let observed: Vec<(i64, i64, &str, &str, u64, &str, i64)> = steps
            .iter()
            .map(|s| {
                (
                    s["log_id"].as_i64().unwrap(),
                    s["step_index"].as_i64().unwrap(),
                    s["step_name"].as_str().unwrap(),
                    s["step_id"].as_str().unwrap(),
                    s["attempt"].as_u64().unwrap(),
                    s["result_type"].as_str().unwrap(),
                    s["duration_ms"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            observed,
            vec![
                (101, 0, "capture_state", "step.capture", 1, "continue", 350),
                (102, 1, "send_refresh", "step.refresh", 1, "retry", 500),
                (103, 1, "send_refresh", "step.refresh", 2, "continue", 750),
                (104, 2, "wait_prompt", "step.wait", 1, "interrupted", 1200),
            ]
        );
        assert_eq!(steps[3]["error_code"], "WF_INTERRUPTED");
    }

    // Human-readable text mode also succeeds and reports offline summary.
    let text_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            bundle_arg,
            "--mode",
            "workflow",
            "--format",
            "text",
        ],
        None,
        tmp.path(),
    );
    assert!(text_out.status.success());
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(text.contains("Mode:    workflow_trace"));
    assert!(text.contains("Status:  pass"));
    assert!(text.contains("Effects executed: false"));
    assert!(text.contains("wf-compaction-001 (handle_compaction) outcome=interrupted"));
}

#[test]
fn acceptance_2_distinct_incomplete_and_failed_diagnostics_for_corrupted_bundles() {
    let tmp = TempDir::new().expect("tempdir");
    let secret_in_error = synthetic_api_secret();
    let secret_in_raw = synthetic_aws_secret();
    let base_bundle = collect_fixture_bundle(&tmp, &secret_in_error, &secret_in_raw);

    // 2a. Remove all workflow records from an otherwise valid manifest -> `incomplete`
    let missing_dir = tmp.path().join("case_missing_records");
    copy_dir_recursive(&base_bundle, &missing_dir);
    fs::remove_file(missing_dir.join("workflow_traces.json")).expect("remove workflow_traces.json");
    let mut manifest: Value = serde_json::from_str(
        &fs::read_to_string(missing_dir.join("incident_manifest.json")).unwrap(),
    )
    .unwrap();
    manifest["files"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f.as_str() != Some("workflow_traces.json"));
    manifest["swarm"]["sources"]
        .as_array_mut()
        .unwrap()
        .retain(|s| s["name"].as_str() != Some("workflow_traces"));
    fs::write(
        missing_dir.join("incident_manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let missing_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            missing_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        None,
        tmp.path(),
    );
    let missing_payload = parse_replay_json(&missing_out);
    assert_eq!(missing_payload["replay"]["status"], "incomplete");
    assert_eq!(missing_payload["verification"]["status"], "pass");
    assert!(
        diagnostic_codes(&missing_payload).contains(&("WF-TRACE-MISSING-EVIDENCE", "incomplete"))
    );

    // 2b. Empty workflows array with valid schema -> `incomplete`
    let empty_dir = tmp.path().join("case_empty_workflows");
    copy_dir_recursive(&base_bundle, &empty_dir);
    fs::write(
        empty_dir.join("workflow_traces.json"),
        r#"{"schema_version": 1, "workflows": []}"#,
    )
    .unwrap();
    let empty_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            empty_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        None,
        tmp.path(),
    );
    let empty_payload = parse_replay_json(&empty_out);
    assert_eq!(empty_payload["replay"]["status"], "incomplete");
    assert!(
        diagnostic_codes(&empty_payload).contains(&("WF-TRACE-MISSING-EVIDENCE", "incomplete"))
    );

    // 2c. Reversed timestamps -> `fail` with WF-TRACE-REVERSED-TIMESTAMP
    let reversed_dir = tmp.path().join("case_reversed_timestamps");
    copy_dir_recursive(&base_bundle, &reversed_dir);
    let mut traces: IncidentWorkflowTraceBundle = serde_json::from_str(
        &fs::read_to_string(reversed_dir.join("workflow_traces.json")).unwrap(),
    )
    .unwrap();
    let step2 = &mut traces.workflows[0].steps[3];
    std::mem::swap(&mut step2.started_at, &mut step2.completed_at);
    fs::write(
        reversed_dir.join("workflow_traces.json"),
        serde_json::to_string_pretty(&traces).unwrap(),
    )
    .unwrap();
    let reversed_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            reversed_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        None,
        tmp.path(),
    );
    let reversed_payload = parse_replay_json(&reversed_out);
    assert_eq!(reversed_payload["replay"]["status"], "fail");
    assert!(
        diagnostic_codes(&reversed_payload).contains(&("WF-TRACE-REVERSED-TIMESTAMP", "error"))
    );

    // 2d. Duplicate a step -> `fail` with WF-TRACE-DUPLICATE-STEP
    let dup_dir = tmp.path().join("case_duplicate_step");
    copy_dir_recursive(&base_bundle, &dup_dir);
    let mut dup_traces: IncidentWorkflowTraceBundle =
        serde_json::from_str(&fs::read_to_string(dup_dir.join("workflow_traces.json")).unwrap())
            .unwrap();
    let mut duplicate = dup_traces.workflows[0].steps[0].clone();
    duplicate.started_at = 1_700_000_000_500;
    duplicate.completed_at = 1_700_000_000_850;
    duplicate.duration_ms = 350;
    dup_traces.workflows[0].steps.insert(1, duplicate);
    fs::write(
        dup_dir.join("workflow_traces.json"),
        serde_json::to_string_pretty(&dup_traces).unwrap(),
    )
    .unwrap();
    let dup_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            dup_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        None,
        tmp.path(),
    );
    let dup_payload = parse_replay_json(&dup_out);
    assert_eq!(dup_payload["replay"]["status"], "fail");
    assert!(diagnostic_codes(&dup_payload).contains(&("WF-TRACE-DUPLICATE-STEP", "error")));

    // 2e. Incompatible workflow schema -> `fail` with WF-TRACE-INCOMPATIBLE-SCHEMA
    let bad_wf_schema_dir = tmp.path().join("case_incompatible_wf_schema");
    copy_dir_recursive(&base_bundle, &bad_wf_schema_dir);
    let mut bad_wf_json: Value = serde_json::from_str(
        &fs::read_to_string(bad_wf_schema_dir.join("workflow_traces.json")).unwrap(),
    )
    .unwrap();
    bad_wf_json["schema_version"] = Value::from(99);
    fs::write(
        bad_wf_schema_dir.join("workflow_traces.json"),
        serde_json::to_string_pretty(&bad_wf_json).unwrap(),
    )
    .unwrap();
    let bad_wf_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            bad_wf_schema_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        None,
        tmp.path(),
    );
    let bad_wf_payload = parse_replay_json(&bad_wf_out);
    assert_eq!(bad_wf_payload["replay"]["status"], "fail");
    assert!(diagnostic_codes(&bad_wf_payload).contains(&("WF-TRACE-INCOMPATIBLE-SCHEMA", "error")));

    // 2f. Incompatible bundle manifest format/schema version -> `fail` with WF-TRACE-INCOMPATIBLE-BUNDLE-VERSION
    let bad_manifest_dir = tmp.path().join("case_incompatible_manifest_version");
    copy_dir_recursive(&base_bundle, &bad_manifest_dir);
    let mut bad_manifest: Value = serde_json::from_str(
        &fs::read_to_string(bad_manifest_dir.join("incident_manifest.json")).unwrap(),
    )
    .unwrap();
    bad_manifest["swarm"]["schema_version"] = Value::from(99);
    bad_manifest["swarm"]["format_version"] = Value::from("2.0");
    fs::write(
        bad_manifest_dir.join("incident_manifest.json"),
        serde_json::to_string_pretty(&bad_manifest).unwrap(),
    )
    .unwrap();
    let bad_manifest_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            bad_manifest_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        None,
        tmp.path(),
    );
    let bad_manifest_payload = parse_replay_json(&bad_manifest_out);
    assert_eq!(bad_manifest_payload["replay"]["status"], "fail");
    assert!(
        diagnostic_codes(&bad_manifest_payload)
            .contains(&("WF-TRACE-INCOMPATIBLE-BUNDLE-VERSION", "error"))
    );
}

#[test]
fn acceptance_3_offline_no_side_effects_no_secret_escape_and_preserves_policy_rules() {
    let tmp = TempDir::new().expect("tempdir");
    let secret_in_error = synthetic_api_secret();
    let secret_in_raw = synthetic_aws_secret();
    let bundle_dir = collect_fixture_bundle(&tmp, &secret_in_error, &secret_in_raw);
    let before_snapshot = snapshot_tree(&bundle_dir);

    // Trap executables on PATH to prove replay spawns zero commands or network clients.
    let trap_bin = tmp.path().join("trap-bin");
    let trap_marker = tmp.path().join("trap-invoked.marker");
    fs::create_dir_all(&trap_bin).expect("create trap bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for tool in ["sh", "bash", "wezterm", "curl", "ssh", "nc", "ps"] {
            let script_path = trap_bin.join(tool);
            fs::write(
                &script_path,
                format!(
                    "#!/bin/sh\necho {tool} >> {}\nexit 99\n",
                    trap_marker.display()
                ),
            )
            .expect("write trap script");
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
                .expect("chmod trap script");
        }
        // Make bundle files read-only so any write attempt fails hard.
        for entry in fs::read_dir(&bundle_dir).expect("read bundle dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o444))
                    .expect("chmod file read-only");
            }
        }
        fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o555))
            .expect("chmod bundle dir read-only");
    }

    let bundle_arg = bundle_dir.to_str().unwrap();

    // Run workflow, policy, and rules modes completely offline.
    let wf_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            bundle_arg,
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        Some(&trap_bin),
        tmp.path(),
    );
    let policy_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            bundle_arg,
            "--mode",
            "policy",
            "--format",
            "json",
        ],
        Some(&trap_bin),
        tmp.path(),
    );
    let rules_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            bundle_arg,
            "--mode",
            "rules",
            "--format",
            "json",
        ],
        Some(&trap_bin),
        tmp.path(),
    );

    // Restore permissions before assertions so TempDir cleanup always succeeds.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o755))
            .expect("restore bundle dir perms");
        for entry in fs::read_dir(&bundle_dir).expect("read bundle dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                    .expect("restore file perms");
            }
        }
    }

    // Zero external commands executed, zero workspace/home created, bundle untouched.
    assert!(
        !trap_marker.exists(),
        "offline replay must not execute external commands"
    );
    assert!(!tmp.path().join("nonexistent-home").exists());
    assert!(!tmp.path().join("nonexistent-workspace").exists());
    assert_eq!(snapshot_tree(&bundle_dir), before_snapshot);

    // Workflow mode passes with zero effects executed.
    let wf_payload = parse_replay_json(&wf_out);
    assert_eq!(wf_payload["replay"]["mode"], "workflow_trace");
    assert_eq!(wf_payload["replay"]["status"], "pass");
    assert_eq!(
        wf_payload["replay"]["workflow_trace"]["effects_executed"],
        false
    );

    // Policy and rules behavior preserved (and workflow_trace omitted from their JSON).
    let policy_payload = parse_replay_json(&policy_out);
    assert_eq!(policy_payload["replay"]["mode"], "policy");
    assert_eq!(policy_payload["replay"]["status"], "pass");
    assert!(policy_payload["replay"].get("workflow_trace").is_none());

    let rules_payload = parse_replay_json(&rules_out);
    assert_eq!(rules_payload["replay"]["mode"], "rules");
    assert_eq!(rules_payload["replay"]["status"], "pass");
    assert!(rules_payload["replay"].get("workflow_trace").is_none());

    // Inject an unredacted secret into a bundle copy and prove replay fails
    // with WF-TRACE-SECRET-LEAKED without echoing the raw secret to stdout/stderr.
    let leaked_dir = tmp.path().join("case_leaked_secret");
    copy_dir_recursive(&bundle_dir, &leaked_dir);
    let injected_secret = synthetic_api_secret();
    let mut leaked_traces: IncidentWorkflowTraceBundle =
        serde_json::from_str(&fs::read_to_string(leaked_dir.join("workflow_traces.json")).unwrap())
            .unwrap();
    leaked_traces.workflows[0].error_summary = Some(format!("leaked {injected_secret}"));
    fs::write(
        leaked_dir.join("workflow_traces.json"),
        serde_json::to_string_pretty(&leaked_traces).unwrap(),
    )
    .unwrap();
    let leaked_out = run_ft_offline(
        &[
            "reproduce",
            "replay",
            leaked_dir.to_str().unwrap(),
            "--mode",
            "workflow",
            "--format",
            "json",
        ],
        Some(&trap_bin),
        tmp.path(),
    );
    let leaked_stdout = String::from_utf8_lossy(&leaked_out.stdout);
    let leaked_stderr = String::from_utf8_lossy(&leaked_out.stderr);
    assert!(
        !leaked_stdout.contains(&injected_secret),
        "unredacted secret escaped into stdout"
    );
    assert!(
        !leaked_stderr.contains(&injected_secret),
        "unredacted secret escaped into stderr"
    );
    let leaked_payload = parse_replay_json(&leaked_out);
    assert_eq!(leaked_payload["replay"]["status"], "fail");
    assert!(diagnostic_codes(&leaked_payload).contains(&("WF-TRACE-SECRET-LEAKED", "error")));

    // Invalid mode exits non-zero and advertises all supported CLI modes.
    let bad_mode_out = run_ft_offline(
        &["reproduce", "replay", bundle_arg, "--mode", "unknown_mode"],
        Some(&trap_bin),
        tmp.path(),
    );
    assert!(!bad_mode_out.status.success());
    let err_msg = String::from_utf8_lossy(&bad_mode_out.stderr);
    for expected_token in ["policy", "rules", "workflow", "workflow_trace"] {
        assert!(
            err_msg.contains(expected_token),
            "unknown mode error missing '{expected_token}': {err_msg}"
        );
    }
}
