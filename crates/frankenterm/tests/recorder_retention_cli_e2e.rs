//! Real-process CLI E2E verification for GH #172 (ft-y7x56):
//! `ft record retention status|preview|sweep|hold|release-hold|register-reader|release-reader`.
//!
//! Spawns fresh `ft` processes against a real multi-segment `AppendLog` store to
//! prove what the CLI reports for:
//! 1. A disabled policy (non-destructive migration default)
//! 2. Unsupported backends (`rusqlite`, `frankensqlite`)
//! 3. Unauthorized sweep refusal (`--apply` omitted)
//! 4. An interrupted sweep, status reporting, non-resume refusal, and clean
//!    recovery with `--resume` (both unheld completion and mid-interruption
//!    hold deferral), verifying the exact same records through BOTH the real
//!    `AppendLogEventReader` AND `ft record query` before and after recovery.

use std::path::Path;
use std::process::Command;

use frankenterm_core::recorder_storage::{
    AppendLogEventReader, AppendLogReadLimits, AppendLogRecorderStorage, AppendLogRetention,
    AppendLogStorageConfig, AppendRequest, DurabilityLevel, RecorderEventReader, RecorderStorage,
};
use frankenterm_core::recording::{
    RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEvent, RecorderEventCausality, RecorderEventPayload,
    RecorderEventSource, RecorderRedactionLevel, RecorderSegmentKind, RecorderTextEncoding,
};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
use serde_json::Value;
use tempfile::TempDir;

const HOUR_MS: u64 = 3_600 * 1_000;
const DAY_MS: u64 = 24 * HOUR_MS;
const BASE_T0_MS: u64 = 1_700_000_000_000;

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
        session_id: Some("sess-cli-retention-172".to_string()),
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

fn seed_cli_workspace(workspace: &Path, now_ms: u64) {
    let recorder_dir = workspace.join(".ft").join("recorder-log");
    let cfg = AppendLogStorageConfig {
        data_path: recorder_dir.join("events.log"),
        state_path: recorder_dir.join("state.json"),
        queue_capacity: 64,
        ..Default::default()
    };
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");

    // Roll 3 sealed T3 segments (seg-000, seg-001, seg-002 anchor) past t3_max_hours (12h).
    {
        let rolling = AppendLogRecorderStorage::open(cfg.clone())
            .expect("open rolling AppendLog")
            .with_retention(AppendLogRetention {
                roll_at_bytes: 1,
                max_total_bytes: u64::MAX,
                max_age_ms: None,
                roll_after_ms: None,
            });
        rt.block_on(async {
            for i in 0..3u64 {
                rolling
                    .append_batch(AppendRequest {
                        batch_id: format!("cli-sealed-{i}"),
                        events: vec![make_event(
                            &format!("cli-ret-evt-{i}"),
                            11,
                            i,
                            now_ms - 48 * HOUR_MS,
                            &format!("cli retention sealed record {i}"),
                            RecorderRedactionLevel::Full,
                        )],
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: BASE_T0_MS + i,
                    })
                    .await
                    .expect("append sealed batch");
            }
        });
    }

    // Append active T1 record into live events.log.
    {
        let active = AppendLogRecorderStorage::open(cfg).expect("open active AppendLog");
        rt.block_on(async {
            active
                .append_batch(AppendRequest {
                    batch_id: "cli-active".to_string(),
                    events: vec![make_event(
                        "cli-ret-evt-active",
                        11,
                        3,
                        now_ms - HOUR_MS,
                        "cli retention active record",
                        RecorderRedactionLevel::None,
                    )],
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: BASE_T0_MS + 99,
                })
                .await
                .expect("append active batch");
        });
    }
}

fn read_surviving_via_real_reader(workspace: &Path) -> Vec<(u64, String, String)> {
    let log_path = workspace
        .join(".ft")
        .join("recorder-log")
        .join("events.log");
    let reader = AppendLogEventReader::open(&log_path, AppendLogReadLimits::default())
        .expect("open real AppendLogEventReader");
    let mut cursor = reader
        .open_cursor_from_start()
        .expect("open cursor from start");
    let mut out = Vec::new();
    loop {
        let batch = cursor.next_batch(64).expect("read cursor batch");
        if batch.is_empty() {
            break;
        }
        for rec in batch {
            let text = match &rec.event.payload {
                RecorderEventPayload::EgressOutput { text, .. }
                | RecorderEventPayload::IngressText { text, .. } => text.clone(),
                _ => String::new(),
            };
            out.push((rec.offset.ordinal, rec.event.event_id, text));
        }
    }
    out
}

fn query_surviving_ids_via_cli(workspace: &Path, now_ms: u64) -> Vec<String> {
    let now_arg = now_ms.to_string();
    let out = ft_cmd(workspace)
        .args([
            "record",
            "query",
            "--pane",
            "11",
            "--allowed-panes",
            "11",
            "--principal",
            "retention-auditor",
            "--metadata-only",
            "--limit",
            "50",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("spawn ft record query");
    assert!(
        out.status.success(),
        "ft record query failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse query json");
    parsed["response"]["events"]
        .as_array()
        .expect("events array")
        .iter()
        .map(|ev| ev["event_id"].as_str().expect("event_id").to_string())
        .collect()
}

#[test]
fn cli_reports_disabled_policy_unsupported_backends_and_unauthorized_sweep() {
    let temp = TempDir::new().expect("tempdir");
    let workspace = temp.path();
    let now_ms = BASE_T0_MS + 40 * DAY_MS;
    seed_cli_workspace(workspace, now_ms);
    let now_arg = now_ms.to_string();

    // 1. Disabled policy by default (safe migration default).
    let status_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "status",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run disabled status");
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("status json");
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["status"]["policy_enabled"], false);
    assert_eq!(status_json["status"]["status_reason"], "policy_disabled");
    assert_eq!(status_json["status"]["segment_count"], 4);

    let preview_disabled = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "preview",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run disabled preview");
    assert!(!preview_disabled.status.success());
    let disabled_err: Value =
        serde_json::from_slice(&preview_disabled.stdout).expect("disabled preview json");
    assert_eq!(disabled_err["ok"], false);
    assert_eq!(
        disabled_err["error_code"],
        "recorder.retention.policy_disabled"
    );

    let sweep_disabled = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "sweep",
            "--apply",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run disabled sweep");
    assert!(!sweep_disabled.status.success());
    let sweep_disabled_err: Value =
        serde_json::from_slice(&sweep_disabled.stdout).expect("disabled sweep json");
    assert_eq!(
        sweep_disabled_err["error_code"],
        "recorder.retention.policy_disabled"
    );

    // 2. Unsupported backends (`rusqlite` and `frankensqlite`).
    for backend in ["rusqlite", "frankensqlite"] {
        let b_status = ft_cmd(workspace)
            .args([
                "record",
                "retention",
                "status",
                "--backend",
                backend,
                "--enable-policy",
                "--now-ms",
                &now_arg,
                "--format",
                "json",
            ])
            .output()
            .expect("run unsupported backend status");
        assert!(b_status.status.success());
        let b_status_json: Value =
            serde_json::from_slice(&b_status.stdout).expect("backend status json");
        assert_eq!(b_status_json["status"]["backend"], backend);
        assert_eq!(b_status_json["status"]["backend_supported"], false);
        assert!(b_status_json["status"]["status_reason"].is_string());

        let b_preview = ft_cmd(workspace)
            .args([
                "record",
                "retention",
                "preview",
                "--backend",
                backend,
                "--enable-policy",
                "--now-ms",
                &now_arg,
                "--format",
                "json",
            ])
            .output()
            .expect("run unsupported backend preview");
        assert!(!b_preview.status.success());
        let b_preview_err: Value =
            serde_json::from_slice(&b_preview.stdout).expect("backend preview json");
        assert_eq!(
            b_preview_err["error_code"],
            "recorder.retention.unsupported_backend"
        );
    }

    // 3. Enabled policy without `--apply` refuses as unauthorized.
    let unauth_sweep = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "sweep",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run unauthorized sweep");
    assert!(!unauth_sweep.status.success());
    let unauth_err: Value =
        serde_json::from_slice(&unauth_sweep.stdout).expect("unauthorized sweep json");
    assert_eq!(
        unauth_err["error_code"],
        "recorder.retention.execution_not_authorized"
    );

    // Zero segments deleted across all disabled/unsupported/unauthorized invocations.
    assert_eq!(read_surviving_via_real_reader(workspace).len(), 4);
}

#[test]
fn cli_interrupted_sweep_and_recovery_preserve_same_records_in_real_reader() {
    let temp = TempDir::new().expect("tempdir");
    let workspace = temp.path();
    let now_ms = BASE_T0_MS + 40 * DAY_MS;
    seed_cli_workspace(workspace, now_ms);
    let now_arg = now_ms.to_string();

    // Preview shows 5 planned transitions:
    //   0..=2: seg-000, seg-001, seg-002 Sealed -> Archived
    //   3..=4: seg-000, seg-001 Archived -> Purged (seg-002 held as recovery_anchor)
    let preview_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "preview",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run retention preview");
    assert!(preview_out.status.success());
    let preview_json: Value = serde_json::from_slice(&preview_out.stdout).expect("preview json");
    assert_eq!(
        preview_json["preview"]["eligible_transitions"]
            .as_array()
            .expect("eligible_transitions")
            .len(),
        5
    );

    // Run bounded sweep interrupting after 4 steps (seg-000 purged, seg-001 purge pending).
    let interrupted_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "sweep",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--apply",
            "--interrupt-after",
            "4",
            "--format",
            "json",
        ])
        .output()
        .expect("run interrupted sweep");
    assert!(interrupted_out.status.success());
    let interrupted_json: Value =
        serde_json::from_slice(&interrupted_out.stdout).expect("interrupted sweep json");
    assert_eq!(interrupted_json["report"]["interrupted"], true);
    assert_eq!(interrupted_json["report"]["total_completed_steps"], 4);
    assert_eq!(interrupted_json["report"]["remaining_steps"], 1);

    // CLI status explicitly reports the interrupted sweep checkpoint.
    let status_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "status",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("run interrupted status");
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("status json");
    assert_eq!(
        status_json["status"]["status_reason"],
        "interrupted_sweep_pending"
    );
    assert_eq!(
        status_json["status"]["interrupted_sweep"]["next_step_index"],
        4
    );

    // Non-resume sweep refuses with `recorder.retention.interrupted_sweep_pending`.
    let non_resume = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "sweep",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--apply",
            "--format",
            "json",
        ])
        .output()
        .expect("run non-resume sweep");
    assert!(!non_resume.status.success());
    let non_resume_err: Value =
        serde_json::from_slice(&non_resume.stdout).expect("non-resume json");
    assert_eq!(
        non_resume_err["error_code"],
        "recorder.retention.interrupted_sweep_pending"
    );

    // Check surviving records BEFORE recovery through BOTH real AppendLogEventReader AND `ft record query`.
    let reader_before_recovery = read_surviving_via_real_reader(workspace);
    let cli_ids_before_recovery = query_surviving_ids_via_cli(workspace, now_ms);
    assert_eq!(
        reader_before_recovery
            .iter()
            .map(|r| r.1.as_str())
            .collect::<Vec<_>>(),
        vec!["cli-ret-evt-1", "cli-ret-evt-2", "cli-ret-evt-active"]
    );
    assert_eq!(
        cli_ids_before_recovery,
        vec![
            "cli-ret-evt-1".to_string(),
            "cli-ret-evt-2".to_string(),
            "cli-ret-evt-active".to_string()
        ]
    );

    // Pin a hold on seg-001 via CLI while interrupted, then recover with `--resume`!
    // Recovery MUST defer seg-001 cleanly and leave the EXACT SAME 3 records intact
    // before and after recovery.
    let hold_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "hold",
            "--segment",
            "seg-00000000000000000001",
            "--holder",
            "cli-recovery-verifier",
            "--reason",
            "hold pinned before recovery",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("pin hold via CLI");
    assert!(hold_out.status.success());

    let resume_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "sweep",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--apply",
            "--resume",
            "--format",
            "json",
        ])
        .output()
        .expect("resume interrupted sweep");
    assert!(resume_out.status.success());
    let resume_json: Value = serde_json::from_slice(&resume_out.stdout).expect("resume json");
    assert_eq!(resume_json["report"]["resumed"], true);
    assert_eq!(resume_json["report"]["interrupted"], false);
    assert_eq!(resume_json["report"]["remaining_steps"], 0);
    assert_eq!(
        resume_json["report"]["deferred_at_application"][0]["segment_id"],
        "seg-00000000000000000001"
    );
    assert_eq!(
        resume_json["report"]["deferred_at_application"][0]["reason"],
        "pinned_hold"
    );

    // Status clears interrupted_sweep after recovery.
    let recovered_status = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "status",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--format",
            "json",
        ])
        .output()
        .expect("status after recovery");
    assert!(recovered_status.status.success());
    let recovered_status_json: Value =
        serde_json::from_slice(&recovered_status.stdout).expect("recovered status json");
    assert!(recovered_status_json["status"]["interrupted_sweep"].is_null());

    // Exact same records through BOTH real AppendLogEventReader AND `ft record query` after recovery!
    let reader_after_recovery = read_surviving_via_real_reader(workspace);
    let cli_ids_after_recovery = query_surviving_ids_via_cli(workspace, now_ms + 1);
    assert_eq!(reader_after_recovery, reader_before_recovery);
    assert_eq!(cli_ids_after_recovery, cli_ids_before_recovery);

    // Finally release the hold and execute clean purge of seg-001, verifying remaining
    // anchor (seg-002) and active records still match pre-recovery records identically!
    let release_out = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "release-hold",
            "--segment",
            "seg-00000000000000000001",
            "--holder",
            "cli-recovery-verifier",
            "--format",
            "json",
        ])
        .output()
        .expect("release hold via CLI");
    assert!(release_out.status.success());

    let final_sweep = ft_cmd(workspace)
        .args([
            "record",
            "retention",
            "sweep",
            "--enable-policy",
            "--t3-max-hours",
            "12",
            "--now-ms",
            &now_arg,
            "--apply",
            "--format",
            "json",
        ])
        .output()
        .expect("final purge sweep");
    assert!(final_sweep.status.success());
    let final_reader = read_surviving_via_real_reader(workspace);
    let final_cli_ids = query_surviving_ids_via_cli(workspace, now_ms + 2);
    assert_eq!(final_reader, reader_before_recovery[1..]);
    assert_eq!(final_cli_ids, cli_ids_before_recovery[1..]);
}
