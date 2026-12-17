//! Real-process CLI and Robot Mode E2E verification for GH #171:
//! authoritative recorder authorization, redaction, pane scoping, elevation
//! expiry & mid-pagination revocation across restarts, durable hash-chained
//! audit, and failure-class separation without leaks or partial output files.

use std::path::Path;
use std::process::Command;

use frankenterm_core::recorder_storage::{
    AppendLogRecorderStorage, AppendLogStorageConfig, AppendRequest, DurabilityLevel,
    RecorderStorage,
};
use frankenterm_core::recording::{
    RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEvent, RecorderEventCausality, RecorderEventPayload,
    RecorderEventSource, RecorderRedactionLevel, RecorderSegmentKind, RecorderTextEncoding,
};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
use serde_json::Value;

const SYNTHETIC_SECRET_TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

fn ft_cmd(workspace: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ft"));
    cmd.current_dir(workspace);
    cmd.env("FT_WORKSPACE", workspace);
    cmd.env("FT_OUTPUT_FORMAT", "plain");
    cmd
}

fn make_event(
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
        session_id: Some("sess-cli-171".to_string()),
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

fn seed_production_recorder(workspace: &Path) {
    let recorder_dir = workspace.join(".ft").join("recorder-log");
    let storage = AppendLogRecorderStorage::open(AppendLogStorageConfig {
        data_path: recorder_dir.join("events.log"),
        state_path: recorder_dir.join("state.json"),
        queue_capacity: 64,
        ..Default::default()
    })
    .expect("open production AppendLogRecorderStorage");

    let events = vec![
        make_event(
            "cli-evt-7-0",
            7,
            0,
            1_700_000_001_000,
            "synthetic non-sensitive pane 7 line 0",
            RecorderRedactionLevel::None,
        ),
        make_event(
            "cli-evt-7-1",
            7,
            1,
            1_700_000_002_000,
            &format!("deploy token={SYNTHETIC_SECRET_TOKEN} done"),
            RecorderRedactionLevel::None,
        ),
        make_event(
            "cli-evt-7-2",
            7,
            2,
            1_700_000_003_000,
            "restricted-t3-cli-line",
            RecorderRedactionLevel::Full,
        ),
        make_event(
            "cli-evt-8-3",
            8,
            3,
            1_700_000_004_000,
            "synthetic non-sensitive pane 8 line 3",
            RecorderRedactionLevel::None,
        ),
        make_event(
            "cli-evt-8-4",
            8,
            4,
            1_700_000_005_000,
            "synthetic non-sensitive pane 8 line 4",
            RecorderRedactionLevel::None,
        ),
    ];

    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    rt.block_on(async {
        storage
            .append_batch(AppendRequest {
                batch_id: "batch-cli-171".to_string(),
                events,
                required_durability: DurabilityLevel::Fsync,
                producer_ts_ms: 1_700_000_006_000,
            })
            .await
            .expect("append production recorder batch");
    });
}

#[test]
fn cli_and_robot_compare_metadata_only_vs_text_authorized_redaction_ids_and_audit() {
    let tmp = tempfile::tempdir().unwrap();
    seed_production_recorder(tmp.path());

    // 1. CLI metadata-only principal -> stable IDs, zero text.
    let cli_meta = ft_cmd(tmp.path())
        .args([
            "record",
            "query",
            "--pane",
            "7",
            "--allowed-panes",
            "7",
            "--principal",
            "cli-meta-user",
            "--metadata-only",
            "--now-ms",
            "1700000100000",
            "--format",
            "json",
        ])
        .output()
        .expect("run ft record query metadata-only");
    assert!(
        cli_meta.status.success(),
        "cli metadata-only failed: stderr={}",
        String::from_utf8_lossy(&cli_meta.stderr)
    );
    let cli_meta_json: Value = serde_json::from_slice(&cli_meta.stdout).unwrap();
    assert_eq!(cli_meta_json["ok"], true);
    let cli_meta_ids: Vec<&str> = cli_meta_json["response"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        cli_meta_ids,
        vec!["cli-evt-7-0", "cli-evt-7-1", "cli-evt-7-2"]
    );
    assert!(
        cli_meta_json["response"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e.get("text").is_none())
    );

    // 2. Robot metadata-only principal -> exact same stable IDs, zero text.
    let robot_meta = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "query",
            "--pane",
            "7",
            "--allowed-panes",
            "7",
            "--principal",
            "robot-meta-agent",
            "--metadata-only",
            "--now-ms",
            "1700000100001",
        ])
        .output()
        .expect("run ft robot recorder query metadata-only");
    assert!(robot_meta.status.success());
    let robot_meta_json: Value = serde_json::from_slice(&robot_meta.stdout).unwrap();
    assert_eq!(robot_meta_json["ok"], true);
    let robot_meta_ids: Vec<&str> = robot_meta_json["data"]["response"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(robot_meta_ids, cli_meta_ids);

    // 3. Robot text-authorized principal -> same IDs, non-sensitive text intact, secret & T3 redacted.
    let robot_text = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "query",
            "--pane",
            "7",
            "--allowed-panes",
            "7",
            "--principal",
            "robot-text-agent",
            "--now-ms",
            "1700000100002",
        ])
        .output()
        .expect("run ft robot recorder query text");
    assert!(robot_text.status.success());
    let robot_text_json: Value = serde_json::from_slice(&robot_text.stdout).unwrap();
    assert_eq!(robot_text_json["ok"], true);
    let robot_events = robot_text_json["data"]["response"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(
        robot_events[0]["text"].as_str().unwrap(),
        "synthetic non-sensitive pane 7 line 0"
    );
    assert_eq!(robot_events[0]["redacted"], false);
    assert!(
        !robot_events[1]["text"]
            .as_str()
            .unwrap()
            .contains(SYNTHETIC_SECRET_TOKEN)
    );
    assert_eq!(robot_events[1]["redacted"], true);
    assert_eq!(robot_events[2]["redacted"], true);
    assert_ne!(
        robot_events[2]["text"].as_str().unwrap(),
        "restricted-t3-cli-line"
    );

    // 4. CLI export-events writes redacted JSONL and records release-bound durable audit.
    let out_jsonl = tmp.path().join("pane7-export.jsonl");
    let cli_export = ft_cmd(tmp.path())
        .args([
            "record",
            "export-events",
            "--format",
            "jsonl",
            "--pane",
            "7",
            "--allowed-panes",
            "7",
            "--principal",
            "cli-exporter",
            "--actor-kind",
            "robot",
            "--now-ms",
            "1700000100003",
            "--output",
            out_jsonl.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run ft record export-events");
    assert!(
        cli_export.status.success(),
        "export-events failed: stderr={}",
        String::from_utf8_lossy(&cli_export.stderr)
    );
    let exported_body = std::fs::read_to_string(&out_jsonl).unwrap();
    assert!(exported_body.contains("synthetic non-sensitive pane 7 line 0"));
    assert!(!exported_body.contains(SYNTHETIC_SECRET_TOKEN));
    assert!(!exported_body.contains("restricted-t3-cli-line"));

    // 5. Verify durable hash-chained audit via fresh `ft record audit-verify`.
    let audit = ft_cmd(tmp.path())
        .args(["record", "audit-verify", "--format", "json", "--entries"])
        .output()
        .expect("run ft record audit-verify");
    assert!(audit.status.success());
    let audit_json: Value = serde_json::from_slice(&audit.stdout).unwrap();
    assert_eq!(audit_json["ok"], true);
    assert_eq!(audit_json["report"]["chain_intact"], true);
    assert!(audit_json["entries"].as_array().unwrap().len() >= 5);
}

#[test]
fn cli_and_robot_enforce_expiry_and_mid_pagination_revocation_across_fresh_processes() {
    let tmp = tempfile::tempdir().unwrap();
    seed_production_recorder(tmp.path());

    // Grant A2 elevation for robot principal across panes 7,8 with 60s TTL.
    let grant = ft_cmd(tmp.path())
        .args([
            "record",
            "grant",
            "--principal",
            "robot-paged",
            "--actor-kind",
            "robot",
            "--tier",
            "a2",
            "--justification",
            "multi-pane correlation",
            "--allowed-panes",
            "7,8",
            "--ttl-ms",
            "60000",
            "--now-ms",
            "1700000200000",
            "--format",
            "json",
        ])
        .output()
        .expect("grant elevation");
    assert!(grant.status.success());

    // Page 1 (fresh process) succeeds.
    let page1 = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "query",
            "--pane",
            "7,8",
            "--allowed-panes",
            "7,8",
            "--principal",
            "robot-paged",
            "--limit",
            "2",
            "--offset",
            "0",
            "--now-ms",
            "1700000210000",
        ])
        .output()
        .expect("page 1");
    let page1_json: Value = serde_json::from_slice(&page1.stdout).unwrap();
    assert_eq!(page1_json["ok"], true);
    assert_eq!(
        page1_json["data"]["response"]["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Revoke mid-pagination in a separate process.
    let revoke = ft_cmd(tmp.path())
        .args([
            "record",
            "revoke",
            "--principal",
            "robot-paged",
            "--actor-kind",
            "robot",
            "--now-ms",
            "1700000215000",
            "--format",
            "json",
        ])
        .output()
        .expect("revoke elevation");
    assert!(revoke.status.success());

    // Page 2 (fresh process after revocation) is refused with recorder.elevation_required.
    let page2 = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "query",
            "--pane",
            "7,8",
            "--allowed-panes",
            "7,8",
            "--principal",
            "robot-paged",
            "--limit",
            "2",
            "--offset",
            "2",
            "--now-ms",
            "1700000220000",
        ])
        .output()
        .expect("page 2 after revoke");
    let page2_json: Value = serde_json::from_slice(&page2.stdout).unwrap();
    assert_eq!(page2_json["ok"], false);
    assert_eq!(page2_json["error_code"], "recorder.elevation_required");

    // Re-grant and advance clock past TTL -> export fails and creates ZERO partial output file.
    let grant2 = ft_cmd(tmp.path())
        .args([
            "record",
            "grant",
            "--principal",
            "robot-paged",
            "--actor-kind",
            "robot",
            "--tier",
            "a2",
            "--justification",
            "expiry test",
            "--allowed-panes",
            "7,8",
            "--ttl-ms",
            "10000",
            "--now-ms",
            "1700000300000",
        ])
        .output()
        .expect("second grant");
    assert!(grant2.status.success());

    let denied_export_file = tmp.path().join("must-not-exist-expired.jsonl");
    let expired_export = ft_cmd(tmp.path())
        .args([
            "record",
            "export-events",
            "--format",
            "jsonl",
            "--pane",
            "7,8",
            "--allowed-panes",
            "7,8",
            "--principal",
            "robot-paged",
            "--actor-kind",
            "robot",
            "--now-ms",
            "1700000310001",
            "--output",
            denied_export_file.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("expired export");
    assert!(!expired_export.status.success());
    let expired_json: Value = serde_json::from_slice(&expired_export.stdout).unwrap();
    assert_eq!(expired_json["error_code"], "recorder.elevation_required");
    assert!(!denied_export_file.exists());
}

#[test]
fn cli_and_robot_distinguish_disabled_storage_unavailable_policy_reader_failure_and_empty_range() {
    let tmp = tempfile::tempdir().unwrap();
    seed_production_recorder(tmp.path());

    // 1. Legitimate empty range succeeds cleanly with 0 events.
    let empty = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "query",
            "--pane",
            "7",
            "--start-ms",
            "1800000000000",
            "--end-ms",
            "1800000009000",
            "--now-ms",
            "1700000400000",
        ])
        .output()
        .expect("empty range query");
    let empty_json: Value = serde_json::from_slice(&empty.stdout).unwrap();
    assert_eq!(empty_json["ok"], true);
    assert_eq!(empty_json["data"]["response"]["total_count"], 0);

    // 2. Disabled storage -> recorder.storage_disabled, zero partial file.
    let disabled_file = tmp.path().join("must-not-exist-disabled.jsonl");
    let disabled = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "export",
            "--pane",
            "7",
            "--recorder-disabled",
            "--output",
            disabled_file.to_str().unwrap(),
            "--now-ms",
            "1700000400001",
        ])
        .output()
        .expect("disabled storage export");
    let disabled_json: Value = serde_json::from_slice(&disabled.stdout).unwrap();
    assert_eq!(disabled_json["ok"], false);
    assert_eq!(disabled_json["error_code"], "recorder.storage_disabled");
    assert!(!disabled_file.exists());

    // 3. Unavailable policy dependency -> recorder.policy_unavailable, zero partial file.
    let policy_file = tmp.path().join("must-not-exist-policy.jsonl");
    let policy_unavail = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "export",
            "--pane",
            "7",
            "--policy-unavailable",
            "--output",
            policy_file.to_str().unwrap(),
            "--now-ms",
            "1700000400002",
        ])
        .output()
        .expect("policy unavailable export");
    let policy_json: Value = serde_json::from_slice(&policy_unavail.stdout).unwrap();
    assert_eq!(policy_json["ok"], false);
    assert_eq!(policy_json["error_code"], "recorder.policy_unavailable");
    assert!(!policy_file.exists());

    // 4. Unsupported export format -> recorder.export_surface_disabled, zero partial file.
    let raw_file = tmp.path().join("must-not-exist-raw.bin");
    let raw_export = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "export",
            "--pane",
            "7",
            "--format",
            "raw",
            "--output",
            raw_file.to_str().unwrap(),
            "--now-ms",
            "1700000400003",
        ])
        .output()
        .expect("unsupported export format");
    let raw_json: Value = serde_json::from_slice(&raw_export.stdout).unwrap();
    assert_eq!(raw_json["ok"], false);
    assert_eq!(raw_json["error_code"], "recorder.export_surface_disabled");
    assert!(!raw_file.exists());

    // 5. Reader failure on corrupt log containing raw canary -> recorder.reader_failed, zero canary leak, zero partial file.
    let corrupt_dir = tmp.path().join("corrupt-recorder-log");
    std::fs::create_dir_all(&corrupt_dir).unwrap();
    let canary = "RAW_UNREDACTED_CANARY_MUST_NOT_LEAK_7744";
    let bad_payload = format!("{{{canary} {SYNTHETIC_SECRET_TOKEN} truncated");
    let mut bad_frame = u32::try_from(bad_payload.len())
        .unwrap()
        .to_le_bytes()
        .to_vec();
    bad_frame.extend_from_slice(bad_payload.as_bytes());
    std::fs::write(corrupt_dir.join("events.log"), bad_frame).unwrap();

    let reader_fail_file = tmp.path().join("must-not-exist-reader-fail.jsonl");
    let reader_fail = ft_cmd(tmp.path())
        .args([
            "robot",
            "recorder",
            "export",
            "--pane",
            "7",
            "--recorder-dir",
            corrupt_dir.to_str().unwrap(),
            "--output",
            reader_fail_file.to_str().unwrap(),
            "--now-ms",
            "1700000400004",
        ])
        .output()
        .expect("reader failure export");
    let stdout_str = String::from_utf8_lossy(&reader_fail.stdout);
    let stderr_str = String::from_utf8_lossy(&reader_fail.stderr);
    let reader_json: Value = serde_json::from_str(&stdout_str).unwrap();
    assert_eq!(reader_json["ok"], false);
    assert_eq!(reader_json["error_code"], "recorder.reader_failed");
    assert!(!stdout_str.contains(canary) && !stderr_str.contains(canary));
    assert!(
        !stdout_str.contains(SYNTHETIC_SECRET_TOKEN)
            && !stderr_str.contains(SYNTHETIC_SECRET_TOKEN)
    );
    assert!(!reader_fail_file.exists());
}
