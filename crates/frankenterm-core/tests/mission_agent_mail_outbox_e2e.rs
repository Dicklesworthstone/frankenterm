//! Real-transport E2E acceptance tests for mission Agent Mail coordination and
//! durable bounded outbox persistence (FrankenOS audit / #170).

use std::path::Path;

use frankenterm_core::agent_mail_outbox::AgentMailOutboxStoreConfig;
use frankenterm_core::mission_agent_mail::{
    CoordinationDeliveryState, MissionActorIdentity, MissionCoordinationContext,
    MissionMailCoordinator, agent_mail_feature_enabled,
};

fn actor_id(actor: &str, project_root: &Path) -> MissionActorIdentity {
    MissionActorIdentity {
        actor: actor.to_owned(),
        project_key: project_root.display().to_string(),
        program: "frankenterm".to_owned(),
        model: "mission-coordinator".to_owned(),
    }
}

fn mission_ctx(
    mission_id: &str,
    bead_id: &str,
    correlation_id: &str,
    thread_id: Option<&str>,
) -> MissionCoordinationContext {
    MissionCoordinationContext {
        mission_id: mission_id.to_owned(),
        fleet_id: Some("fleet-iso".to_owned()),
        bead_id: Some(bead_id.to_owned()),
        assignment_id: Some(format!("assign-{bead_id}")),
        thread_id: thread_id.map(str::to_owned),
        correlation_id: correlation_id.to_owned(),
        scenario_id: Some("gh-170-e2e".to_owned()),
    }
}

#[test]
fn acceptance_3b_feature_disabled_reports_disabled_distinct_from_unavailable_and_queued() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let actor = actor_id("CoordinatorDisabled", workspace.path());
    let coordinator = MissionMailCoordinator::disabled(
        workspace.path(),
        actor,
        AgentMailOutboxStoreConfig::default(),
    );

    assert!(!coordinator.feature_enabled());
    assert_eq!(agent_mail_feature_enabled(), cfg!(feature = "agent-mail"));

    let ctx = mission_ctx("mission-disabled", "ft-170", "corr-dis-1", Some("thr-dis"));
    let start = coordinator.emit_mission_start_at(
        1_796_054_400_000,
        vec!["WorkerA".to_owned()],
        ctx.clone(),
        "start while disabled",
        "mission start body",
    );
    assert!(!start.feature_enabled);
    assert!(!start.transport_available);
    assert_eq!(start.outcomes.len(), 1);
    assert_eq!(start.outcomes[0].state, CoordinationDeliveryState::Disabled);
    assert!(start.outcomes[0].message_id.is_none());
    assert!(start.outcomes[0].replay_id.is_none());

    let handoff = coordinator.emit_mission_handoff_at(
        1_796_054_405_000,
        vec!["WorkerB".to_owned()],
        ctx.clone(),
        "handoff while disabled",
        "handoff body",
    );
    assert_eq!(
        handoff.outcomes[0].state,
        CoordinationDeliveryState::Disabled
    );

    let res = coordinator.reserve_mission_files_at(
        1_796_054_410_000,
        &ctx,
        vec!["crates/frankenterm-core/src/mission_agent_mail.rs".to_owned()],
        true,
        300,
        "reserve while disabled",
        vec!["WorkerA".to_owned()],
    );
    assert_eq!(res.state, CoordinationDeliveryState::Disabled);
    assert!(res.granted_paths.is_empty());
    assert!(res.replay_id.is_none());

    let ack = coordinator.poll_and_acknowledge_at(1_796_054_415_000, "ack");
    assert!(!ack.feature_enabled);
    assert_eq!(ack.pending_found, 0);

    // Disabled coordinator writes zero outbox files.
    assert!(!coordinator.outbox_store().manifest_path().exists());

    // Read-only recovery on empty store succeeds with feature_enabled = false.
    let rec = coordinator
        .recover_and_reconcile_outbox_at(1_796_054_420_000, &["WorkerA".to_owned()], true)
        .expect("recover disabled");
    assert!(!rec.feature_enabled);
    assert_eq!(rec.recovered_valid, 0);
    assert!(rec.corrupt_entries.is_empty());
}

#[cfg(all(unix, feature = "agent-mail"))]
mod live_transport_e2e {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    use frankenterm_core::agent_mail_bridge::AgentMailBridge;
    use frankenterm_core::agent_mail_outbox::{
        AgentMailOutboxStore, DEFAULT_OUTBOX_MAX_TOTAL_BYTES, OutboxDeliveryClaim, OutboxState,
        SourceOperation, load_agent_mail_outbox_surface,
    };
    use frankenterm_core::beads_types::{BeadIssueDetail, BeadIssueType, BeadStatus};
    use frankenterm_core::mission_agent_mail::CoordinationEventKind;
    use frankenterm_core::mission_loop::{
        ActiveBeadClaim, KnownReservation, MissionLoop, MissionLoopConfig,
    };
    use frankenterm_core::planner_features::{
        Assignment, AssignmentSet, PlannerExtractionContext, SolverConfig,
    };
    use serde_json::{Value, json};

    const FAKE_AGENT_MAIL_CLI: &str = r#"#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

STATE_FILE = Path(os.environ["FT_TEST_AM_STATE"])

def load_state():
    if STATE_FILE.exists():
        return json.loads(STATE_FILE.read_text(encoding="utf-8"))
    return {
        "mode": "ok",
        "lookup_supported": True,
        "revoked_actors": [],
        "next_msg_id": 1,
        "send_calls": 0,
        "reserve_calls": 0,
        "lookup_calls": 0,
        "ack_calls": 0,
        "messages": [],
        "acks": [],
        "reservations": [],
    }

def save_state(state):
    tmp = STATE_FILE.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, indent=2), encoding="utf-8")
    os.replace(tmp, STATE_FILE)

def parse_args(argv):
    cmd = argv[1]
    opts = {}
    i = 2
    while i < len(argv):
        tok = argv[i]
        if tok.startswith("--"):
            if "=" in tok:
                k, v = tok[2:].split("=", 1)
                opts[k] = v
                i += 1
            elif tok in ("--ack-required", "--exclusive"):
                opts[tok[2:]] = True
                i += 1
            else:
                opts[tok[2:]] = argv[i + 1]
                i += 2
        else:
            i += 1
    return cmd, opts

def main():
    cmd, opts = parse_args(sys.argv)
    state = load_state()

    if cmd == "whoami":
        actor = opts.get("agent", "")
        if actor in state.get("revoked_actors", []):
            print(json.dumps({"active": False, "revoked": True, "reason": "actor revoked by operator"}))
        else:
            print(json.dumps({"active": True, "revoked": False}))
        return

    if cmd == "send":
        state["send_calls"] = state.get("send_calls", 0) + 1
        actor = opts.get("from", "")
        if actor in state.get("revoked_actors", []):
            save_state(state)
            print(json.dumps({"success": False, "error_code": "sender_revoked", "error": "sender authority revoked"}))
            return
        mode = state.get("mode", "ok")
        if mode == "fail_before_submit":
            save_state(state)
            sys.exit(75)
        if mode == "accept_then_interrupt":
            msg_id = f"msg-{state['next_msg_id']}"
            state["next_msg_id"] += 1
            state["messages"].append({
                "id": msg_id,
                "project": opts.get("project"),
                "from": opts.get("from"),
                "to": opts.get("to"),
                "thread_id": opts.get("thread"),
                "operation_id": opts.get("operation-id"),
                "mission_id": opts.get("mission-id"),
                "task_id": opts.get("task-id"),
                "subject": opts.get("subject", ""),
                "body": opts.get("body", ""),
                "ack_required": bool(opts.get("ack-required", False)),
                "read": False,
            })
            save_state(state)
            # Simulate transport drop / truncated stdout AFTER server accepted the message.
            sys.stdout.write('{"success": true, "message_id": "trunc')
            sys.stdout.flush()
            sys.exit(0)
        msg_id = f"msg-{state['next_msg_id']}"
        state["next_msg_id"] += 1
        state["messages"].append({
            "id": msg_id,
            "project": opts.get("project"),
            "from": opts.get("from"),
            "to": opts.get("to"),
            "thread_id": opts.get("thread"),
            "operation_id": opts.get("operation-id"),
            "mission_id": opts.get("mission-id"),
            "task_id": opts.get("task-id"),
            "subject": opts.get("subject", ""),
            "body": opts.get("body", ""),
            "ack_required": bool(opts.get("ack-required", False)),
            "read": False,
        })
        save_state(state)
        print(json.dumps({"success": True, "message_id": msg_id}))
        return

    if cmd == "inbox":
        agent = opts.get("agent")
        project = opts.get("project")
        items = [
            m for m in state.get("messages", [])
            if m.get("to") == agent and (project is None or m.get("project") == project)
        ]
        print(json.dumps(items))
        return

    if cmd == "ack":
        state["ack_calls"] = state.get("ack_calls", 0) + 1
        msg_id = opts.get("message-id")
        for m in state.get("messages", []):
            if m.get("id") == msg_id:
                m["read"] = True
        state["acks"].append({
            "project": opts.get("project"),
            "agent": opts.get("agent"),
            "message_id": msg_id,
            "thread_id": opts.get("thread"),
            "operation_id": opts.get("operation-id"),
        })
        save_state(state)
        print(json.dumps({"success": True, "message_id": msg_id}))
        return

    if cmd == "lookup":
        state["lookup_calls"] = state.get("lookup_calls", 0) + 1
        save_state(state)
        if not state.get("lookup_supported", True):
            print(json.dumps({"supported": False, "found": False, "reason": "authoritative lookup disabled"}))
            return
        op_id = opts.get("operation-id")
        project = opts.get("project")
        recipient = opts.get("to")
        for m in state.get("messages", []):
            if (
                m.get("operation_id") == op_id
                and m.get("project") == project
                and m.get("to") == recipient
            ):
                print(json.dumps({
                    "supported": True,
                    "found": True,
                    "message_id": m["id"],
                    "acknowledged": bool(m.get("read", False)),
                }))
                return
        print(json.dumps({"supported": True, "found": False}))
        return

    if cmd == "reserve":
        state["reserve_calls"] = state.get("reserve_calls", 0) + 1
        actor = opts.get("agent", "")
        if actor in state.get("revoked_actors", []):
            save_state(state)
            print(json.dumps({"status": "unavailable", "error_code": "sender_revoked", "error": "sender revoked"}))
            return
        mode = state.get("mode", "ok")
        if mode == "fail_before_submit":
            save_state(state)
            sys.exit(75)
        paths = [p for p in opts.get("paths", "").split(",") if p]
        state["reservations"].append({
            "project": opts.get("project"),
            "agent": actor,
            "paths": paths,
            "operation_id": opts.get("operation-id"),
            "ttl_seconds": int(opts.get("ttl-seconds", "300")),
        })
        save_state(state)
        print(json.dumps({"status": "granted", "granted": paths, "conflicts": []}))
        return

    sys.exit(64)

if __name__ == "__main__":
    main()
"#;

    struct IsolatedTransportHarness {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        bin_path: PathBuf,
        state_path: PathBuf,
    }

    impl IsolatedTransportHarness {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("harness tempdir");
            let workspace = dir.path().join("workspace");
            fs::create_dir_all(&workspace).expect("create workspace");
            let state_path = dir.path().join("agent_mail_server_state.json");
            let bin_path = dir.path().join("agent_mail_shim");
            let script = FAKE_AGENT_MAIL_CLI.replace(
                r#"os.environ["FT_TEST_AM_STATE"]"#,
                &format!("{:?}", state_path.to_string_lossy()),
            );
            fs::write(&bin_path, script).expect("write agent_mail shim");
            let mut perms = fs::metadata(&bin_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin_path, perms).expect("chmod +x");
            let harness = Self {
                _dir: dir,
                workspace,
                bin_path,
                state_path,
            };
            harness.write_control("ok", true, &[]);
            harness
        }

        fn bridge(&self) -> AgentMailBridge {
            AgentMailBridge::with_binary_name(self.bin_path.to_string_lossy().as_ref())
                .with_timeout(Duration::from_secs(10))
        }

        fn read_server_state(&self) -> Value {
            let raw = fs::read_to_string(&self.state_path).expect("read server state");
            serde_json::from_str(&raw).expect("parse server state")
        }

        fn write_control(&self, mode: &str, lookup_supported: bool, revoked_actors: &[&str]) {
            let mut state = if self.state_path.exists() {
                self.read_server_state()
            } else {
                json!({
                    "mode": "ok",
                    "lookup_supported": true,
                    "revoked_actors": [],
                    "next_msg_id": 1,
                    "send_calls": 0,
                    "reserve_calls": 0,
                    "lookup_calls": 0,
                    "ack_calls": 0,
                    "messages": [],
                    "acks": [],
                    "reservations": [],
                })
            };
            state["mode"] = json!(mode);
            state["lookup_supported"] = json!(lookup_supported);
            state["revoked_actors"] = json!(revoked_actors);
            fs::write(
                &self.state_path,
                serde_json::to_vec_pretty(&state).expect("encode state"),
            )
            .expect("write control state");
        }
    }

    #[test]
    fn acceptance_1_isolated_project_lifecycle_identities_and_both_outbox_readers() {
        let harness = IsolatedTransportHarness::new();
        let coord_a = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("LeadAlpha", &harness.workspace),
            harness.bridge(),
            AgentMailOutboxStoreConfig::default(),
        );
        let coord_b = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("WorkerBeta", &harness.workspace),
            harness.bridge(),
            AgentMailOutboxStoreConfig::default(),
        );
        assert!(coord_a.feature_enabled());

        let base_ms = 1_796_054_400_000i64;
        let ctx = mission_ctx(
            "mission-iso-1",
            "ft-170.1",
            "corr-iso-1",
            Some("mission-iso-thread-1"),
        );

        // 1. Mission start (ack-required) over real subprocess transport.
        let start_report = coord_a.emit_mission_start_at(
            base_ms,
            vec!["WorkerBeta".to_owned()],
            ctx.clone(),
            "start mission-iso-1",
            "Starting isolated mission wave.",
        );
        assert!(start_report.feature_enabled);
        assert!(start_report.transport_available);
        assert_eq!(start_report.outcomes.len(), 1);
        let start_out = &start_report.outcomes[0];
        assert_eq!(
            start_out.state,
            CoordinationDeliveryState::DeliveredPendingAck
        );
        let start_msg_id = start_out.message_id.clone().expect("start message id");

        // 2. Contention via live MissionLoop::detect_conflicts_and_coordinate.
        let mut mission_loop = MissionLoop::new(MissionLoopConfig::default());
        let assignment_set = AssignmentSet {
            assignments: vec![Assignment {
                bead_id: "ft-170.1".to_owned(),
                agent_id: "WorkerBeta".to_owned(),
                score: 0.95,
                rank: 1,
            }],
            rejected: Vec::new(),
            solver_config: SolverConfig::default(),
        };
        let known_res = vec![KnownReservation {
            holder: "WorkerGamma".to_owned(),
            paths: vec!["crates/frankenterm-core/src/mission_agent_mail.rs".to_owned()],
            exclusive: true,
            bead_id: Some("ft-170.1".to_owned()),
            expires_at_ms: Some(base_ms + 300_000),
        }];
        let active_claims = vec![ActiveBeadClaim {
            bead_id: "ft-170.1".to_owned(),
            agent_id: "WorkerGamma".to_owned(),
            claimed_at_ms: base_ms - 5_000,
        }];
        let issues = vec![BeadIssueDetail {
            id: "ft-170.1".to_owned(),
            title: "Wire agent mail".to_owned(),
            status: BeadStatus::InProgress,
            priority: 1,
            issue_type: BeadIssueType::Task,
            assignee: Some("WorkerBeta".to_owned()),
            labels: Vec::new(),
            dependencies: Vec::new(),
            dependents: Vec::new(),
            parent: None,
            ingest_warning: None,
            extra: HashMap::new(),
        }];
        let _eval = mission_loop.evaluate(
            base_ms,
            frankenterm_core::mission_loop::MissionTrigger::ManualTrigger {
                reason: "gh-170-e2e".to_owned(),
            },
            &issues,
            &[],
            &PlannerExtractionContext::default(),
        );
        let (conflicts, contention_report) = mission_loop.detect_conflicts_and_coordinate(
            &assignment_set,
            &known_res,
            &active_claims,
            base_ms + 1_000,
            &issues,
            &ctx,
            &coord_a,
        );
        assert!(
            !conflicts.conflicts.is_empty(),
            "expected overlapping reservation conflict"
        );
        assert!(
            !contention_report.outcomes.is_empty(),
            "expected contention signal emission"
        );
        assert!(contention_report.outcomes.iter().all(|o| o.state
            == CoordinationDeliveryState::DeliveredPendingAck
            && o.event_kind == CoordinationEventKind::ContentionSignal));

        // 3. Required acknowledgement by WorkerBeta over real transport.
        let ack_report = coord_b.poll_and_acknowledge_at(base_ms + 2_000, "received and aligned");
        assert!(ack_report.feature_enabled);
        assert!(ack_report.pending_found >= 1);
        assert!(ack_report.unresolved.is_empty());
        assert_eq!(ack_report.acknowledged.len(), ack_report.pending_found);
        assert!(
            ack_report
                .acknowledged
                .iter()
                .all(|o| o.state == CoordinationDeliveryState::Acknowledged
                    && o.project_key == harness.workspace.display().to_string()
                    && o.actor == "WorkerBeta")
        );

        // Compare received server identities with producer observations.
        let server = harness.read_server_state();
        let messages = server["messages"].as_array().expect("server messages");
        let received_start = messages
            .iter()
            .find(|m| m["id"] == start_msg_id)
            .expect("start message in server store");
        assert_eq!(
            received_start["project"].as_str(),
            Some(start_out.project_key.as_str())
        );
        assert_eq!(
            received_start["from"].as_str(),
            Some(start_out.actor.as_str())
        );
        assert_eq!(
            received_start["to"].as_str(),
            Some(start_out.recipient.as_str())
        );
        assert_eq!(
            received_start["thread_id"].as_str(),
            Some(start_out.thread_id.as_str())
        );
        assert_eq!(
            received_start["operation_id"].as_str(),
            Some(start_out.operation_id.as_str())
        );
        assert_eq!(
            received_start["task_id"].as_str(),
            start_out.task_id.as_deref()
        );
        assert_eq!(received_start["read"], json!(true));

        let acks = server["acks"].as_array().expect("server acks");
        assert!(acks.iter().any(|a| {
            a["message_id"] == start_msg_id
                && a["operation_id"] == start_out.operation_id
                && a["thread_id"] == start_out.thread_id
                && a["agent"] == "WorkerBeta"
        }));

        // 4. Handoff during outage -> persists to live outbox -> verified via BOTH readers.
        harness.write_control("fail_before_submit", true, &[]);
        let handoff_report = coord_a.emit_mission_handoff_at(
            base_ms + 3_000,
            vec!["WorkerBeta".to_owned()],
            ctx,
            "handoff mission-iso-1",
            "Handing off ownership to WorkerBeta.",
        );
        assert_eq!(handoff_report.outcomes.len(), 1);
        let handoff_out = &handoff_report.outcomes[0];
        assert_eq!(handoff_out.state, CoordinationDeliveryState::Queued);
        let handoff_replay_id = handoff_out.replay_id.clone().expect("queued replay id");

        // Reader 1: robot CLI surface reader (`load_agent_mail_outbox_surface`).
        let robot_surface =
            load_agent_mail_outbox_surface(&harness.workspace, None, &[]).expect("robot reader");
        assert_eq!(robot_surface.summary.total, 1);
        assert_eq!(robot_surface.summary.queued, 1);
        assert_eq!(robot_surface.summary.delivery_unclaimed, 1);
        assert_eq!(robot_surface.entries[0].replay_id, handoff_replay_id);
        assert_eq!(robot_surface.entries[0].state, OutboxState::Queued);
        assert_eq!(
            robot_surface.entries[0].delivery_claim,
            OutboxDeliveryClaim::NotDelivered
        );
        assert_eq!(
            robot_surface.entries[0].source_operation,
            SourceOperation::StaleOwnerHandoffNotice
        );
        assert_eq!(
            robot_surface.entries[0].thread_id.as_deref(),
            Some("mission-iso-thread-1")
        );

        // Reader 2: MCP resource reader (`wa://agent-mail/outbox`).
        #[cfg(feature = "mcp")]
        {
            let mcp_env =
                frankenterm_core::mcp::read_agent_mail_outbox_mcp_resource_json(&harness.workspace);
            assert_eq!(mcp_env["ok"], json!(true));
            let mcp_surface: frankenterm_core::agent_mail_outbox::AgentMailOutboxSurface =
                serde_json::from_value(mcp_env["data"].clone()).expect("decode MCP surface");
            assert_eq!(mcp_surface.summary, robot_surface.summary);
            assert_eq!(mcp_surface.entries, robot_surface.entries);
        }
    }

    #[test]
    fn acceptance_2_interrupt_before_and_after_submit_restart_recovery_and_ambiguous_unresolved() {
        let harness = IsolatedTransportHarness::new();
        let base_ms = 1_796_060_000_000i64;

        // Producer instance 1 experiences two distinct interruption modes:
        let (before_op_id, before_replay_id, after_op_id, after_replay_id) = {
            let producer = MissionMailCoordinator::live_with_bridge(
                &harness.workspace,
                actor_id("ProducerOne", &harness.workspace),
                harness.bridge(),
                AgentMailOutboxStoreConfig::default(),
            );

            // A: Interrupt BEFORE submission (server refuses before recording; 1 retry -> queued).
            harness.write_control("fail_before_submit", false, &[]);
            let ctx_a = mission_ctx("mission-rec", "ft-170.2a", "corr-before", Some("thr-rec"));
            let out_a = producer.emit_mission_start_at(
                base_ms,
                vec!["WorkerBeta".to_owned()],
                ctx_a,
                "before submit",
                "Message failed before reaching server.",
            );
            assert_eq!(out_a.outcomes[0].state, CoordinationDeliveryState::Queued);
            assert_eq!(
                harness.read_server_state()["send_calls"],
                json!(2),
                "pre-submit failure must perform initial attempt + 1 allowed retry"
            );
            assert_eq!(
                harness.read_server_state()["messages"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );

            // B: Interrupt AFTER server acceptance while lookup is unavailable -> AmbiguousUnresolved!
            harness.write_control("accept_then_interrupt", false, &[]);
            let ctx_b = mission_ctx("mission-rec", "ft-170.2b", "corr-after", Some("thr-rec"));
            let out_b = producer.emit_mission_handoff_at(
                base_ms + 60_000,
                vec!["WorkerBeta".to_owned()],
                ctx_b,
                "after submit",
                "Server accepted then transport dropped stdout.",
            );
            assert_eq!(
                out_b.outcomes[0].state,
                CoordinationDeliveryState::AmbiguousUnresolved
            );
            assert_eq!(
                harness.read_server_state()["send_calls"],
                json!(3),
                "ambiguous failure without lookup must NOT blindly retry"
            );
            assert_eq!(
                harness.read_server_state()["messages"]
                    .as_array()
                    .unwrap()
                    .len(),
                1,
                "server already accepted message B once"
            );

            (
                out_a.outcomes[0].operation_id.clone(),
                out_a.outcomes[0].replay_id.clone().expect("replay A"),
                out_b.outcomes[0].operation_id.clone(),
                out_b.outcomes[0].replay_id.clone().expect("replay B"),
            )
        };

        // Restart producer (brand-new coordinator instance) with transport online,
        // FIRST with authoritative lookup disabled:
        // - Entry A (NotSubmitted) replays cleanly ONCE.
        // - Entry B (AmbiguousAfterSubmit) stays UNRESOLVED with ZERO duplicate send!
        harness.write_control("ok", false, &[]);
        let restarted = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("ProducerOne", &harness.workspace),
            harness.bridge(),
            AgentMailOutboxStoreConfig::default(),
        );
        let rec_no_lookup = restarted
            .recover_and_reconcile_outbox_at(base_ms + 120_000, &["WorkerBeta".to_owned()], true)
            .expect("recover without lookup");
        assert_eq!(rec_no_lookup.recovered_valid, 2);
        assert!(rec_no_lookup.corrupt_entries.is_empty());

        let res_a = rec_no_lookup
            .outcomes
            .iter()
            .find(|o| o.replay_id == before_replay_id)
            .expect("outcome A");
        assert_eq!(res_a.new_state, OutboxState::Replayed);
        assert_eq!(res_a.operation_id.as_deref(), Some(before_op_id.as_str()));
        assert!(res_a.delivered_message_id.is_some());

        let res_b_unresolved = rec_no_lookup
            .outcomes
            .iter()
            .find(|o| o.replay_id == after_replay_id)
            .expect("outcome B");
        assert_eq!(res_b_unresolved.new_state, OutboxState::Queued);
        assert_eq!(
            res_b_unresolved.delivery_state,
            CoordinationDeliveryState::AmbiguousUnresolved
        );
        assert!(res_b_unresolved.delivered_message_id.is_none());

        // Server must have exactly 2 messages (1 for B from original acceptance, 1 for A from replay).
        let state_mid = harness.read_server_state();
        let mid_msgs = state_mid["messages"].as_array().unwrap();
        assert_eq!(mid_msgs.len(), 2);
        assert_eq!(
            mid_msgs
                .iter()
                .filter(|m| m["operation_id"] == after_op_id)
                .count(),
            1
        );
        assert_eq!(
            mid_msgs
                .iter()
                .filter(|m| m["operation_id"] == before_op_id)
                .count(),
            1
        );

        // Now enable authoritative lookup and reconcile again after another restart:
        // Entry B reconciles to Replayed with its original server message_id and ZERO duplicate sends!
        harness.write_control("ok", true, &[]);
        let restarted_2 = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("ProducerOne", &harness.workspace),
            harness.bridge(),
            AgentMailOutboxStoreConfig::default(),
        );
        let send_calls_before = harness.read_server_state()["send_calls"].as_u64().unwrap();
        let rec_with_lookup = restarted_2
            .recover_and_reconcile_outbox_at(base_ms + 180_000, &["WorkerBeta".to_owned()], true)
            .expect("recover with authoritative lookup");
        let res_b_reconciled = rec_with_lookup
            .outcomes
            .iter()
            .find(|o| o.replay_id == after_replay_id)
            .expect("reconciled outcome B");
        assert_eq!(res_b_reconciled.new_state, OutboxState::Replayed);
        assert_eq!(
            res_b_reconciled.delivered_message_id.as_deref(),
            Some("msg-1")
        );
        assert_eq!(
            harness.read_server_state()["send_calls"].as_u64().unwrap(),
            send_calls_before,
            "authoritative reconciliation must not issue a duplicate send"
        );
        assert_eq!(
            harness.read_server_state()["messages"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Confirm both outbox readers observe both entries cleanly Replayed.
        let surface = load_agent_mail_outbox_surface(&harness.workspace, None, &[])
            .expect("surface after reconciliation");
        assert_eq!(surface.summary.total, 2);
        assert_eq!(surface.summary.replayed, 2);
        assert_eq!(surface.summary.delivery_unclaimed, 0);
    }

    #[test]
    fn acceptance_3_expired_reservation_revoked_sender_queue_pressure_redaction_and_corrupt() {
        let harness = IsolatedTransportHarness::new();
        let base_ms = 1_796_070_000_000i64;
        let bounded_cfg = AgentMailOutboxStoreConfig {
            max_entries: 3,
            max_total_bytes: DEFAULT_OUTBOX_MAX_TOTAL_BYTES,
        };

        // 1. Queue a reservation (TTL 60s), a redacted secret-bearing handoff, and a third message.
        harness.write_control("fail_before_submit", true, &[]);
        let producer = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("SenderRevokable", &harness.workspace),
            harness.bridge(),
            bounded_cfg,
        );
        let ctx_res = mission_ctx("mission-sec", "ft-170.3a", "corr-res", Some("thr-sec"));
        let res_out = producer.reserve_mission_files_at(
            base_ms,
            &ctx_res,
            vec!["crates/frankenterm-core/src/agent_mail_outbox.rs".to_owned()],
            true,
            60,
            "Reserve outbox module sk-live-secret123",
            vec!["WorkerBeta".to_owned()],
        );
        assert_eq!(res_out.state, CoordinationDeliveryState::Queued);
        let res_replay_id = res_out.replay_id.clone().expect("res replay id");

        let ctx_msg = mission_ctx("mission-sec", "ft-170.3b", "corr-sec", Some("thr-sec"));
        let secret_out = producer.emit_mission_handoff_at(
            base_ms + 1_000,
            vec!["WorkerBeta".to_owned()],
            ctx_msg,
            "handoff token=abc123",
            "Body with sk-live-secret123 password=hunter2 ghp_secret999 Bearer mytok \u{1b}[31mraw pane ft robot get-text\u{1b}[0m",
        );
        assert_eq!(
            secret_out.outcomes[0].state,
            CoordinationDeliveryState::Queued
        );
        let msg_replay_id = secret_out.outcomes[0]
            .replay_id
            .clone()
            .expect("msg replay id");

        // Verify redaction on disk across both entries/ and state/.
        for dir in [
            producer.outbox_store().entries_dir(),
            producer.outbox_store().state_dir(),
        ] {
            for item in fs::read_dir(&dir).expect("read outbox dir") {
                let raw = fs::read_to_string(item.expect("dir entry").path()).expect("read file");
                for forbidden in [
                    "sk-live-secret123",
                    "hunter2",
                    "ghp_secret999",
                    "mytok",
                    "ft robot get-text",
                    "\u{1b}[",
                ] {
                    assert!(
                        !raw.contains(forbidden),
                        "outbox file leaked forbidden token {forbidden}"
                    );
                }
            }
        }

        // Fill slot 3, then verify slot 4 fails closed under bounded queue pressure (no auto-discard).
        let ctx_fill = mission_ctx("mission-sec", "ft-170.3c", "corr-fill", Some("thr-sec"));
        let fill_out = producer.emit_mission_start_at(
            base_ms + 2_000,
            vec!["WorkerBeta".to_owned()],
            ctx_fill,
            "fill queue slot 3",
            "Third queued item.",
        );
        assert_eq!(
            fill_out.outcomes[0].state,
            CoordinationDeliveryState::Queued
        );

        let ctx_overflow = mission_ctx("mission-sec", "ft-170.3d", "corr-over", Some("thr-sec"));
        let overflow_out = producer.emit_mission_start_at(
            base_ms + 3_000,
            vec!["WorkerBeta".to_owned()],
            ctx_overflow,
            "overflow queue slot 4",
            "Fourth item must fail closed under bounded queue pressure.",
        );
        assert_eq!(
            overflow_out.outcomes[0].state,
            CoordinationDeliveryState::Unavailable
        );
        assert!(overflow_out.outcomes[0].replay_id.is_none());
        assert!(
            overflow_out.outcomes[0]
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("queue limit reached"))
        );

        // 2. Inject two corrupt entries directly into entries/ before restart recovery.
        let store = AgentMailOutboxStore::new(&harness.workspace, bounded_cfg);
        fs::write(
            store
                .entries_dir()
                .join("amq1-aaaaaaaaaaaaaaaaaaaaaaaa.json"),
            b"{truncated json",
        )
        .expect("write corrupt json");
        fs::write(
            store
                .entries_dir()
                .join("amq1-bbbbbbbbbbbbbbbbbbbbbbbb.json"),
            br#"{"schema_version":99}"#,
        )
        .expect("write invalid schema json");

        // 3. Bring transport online, advance clock past reservation TTL (+120s), AND revoke sender!
        harness.write_control("ok", true, &["SenderRevokable"]);
        let send_calls_before = harness.read_server_state()["send_calls"].as_u64().unwrap();
        let reserve_calls_before = harness.read_server_state()["reserve_calls"]
            .as_u64()
            .unwrap();

        let restarted = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("SenderRevokable", &harness.workspace),
            harness.bridge(),
            bounded_cfg,
        );
        let rec = restarted
            .recover_and_reconcile_outbox_at(base_ms + 120_000, &["WorkerBeta".to_owned()], true)
            .expect("recover under revoked sender + expired reservation + corrupt files");

        assert_eq!(rec.recovered_valid, 3);
        assert_eq!(rec.corrupt_entries.len(), 2);
        // Revoked sender MUST NOT send or reserve anything on replay!
        assert_eq!(
            harness.read_server_state()["send_calls"].as_u64().unwrap(),
            send_calls_before
        );
        assert_eq!(
            harness.read_server_state()["reserve_calls"]
                .as_u64()
                .unwrap(),
            reserve_calls_before
        );
        let revoked_msg = rec
            .outcomes
            .iter()
            .find(|o| o.replay_id == msg_replay_id)
            .expect("revoked msg outcome");
        assert_eq!(revoked_msg.new_state, OutboxState::ReplayFailed);
        assert_eq!(
            revoked_msg.delivery_state,
            CoordinationDeliveryState::NeedsFreshDecision
        );

        // 4. Test pure reservation expiry with an ACTIVE sender (unrevoked) in a fresh reservation:
        harness.write_control("fail_before_submit", true, &[]);
        let active_cfg = AgentMailOutboxStoreConfig {
            max_entries: 16,
            max_total_bytes: DEFAULT_OUTBOX_MAX_TOTAL_BYTES,
        };
        let active_producer = MissionMailCoordinator::live_with_bridge(
            &harness.workspace,
            actor_id("ActiveSender", &harness.workspace),
            harness.bridge(),
            active_cfg,
        );
        let ctx_exp = mission_ctx("mission-exp", "ft-170.3e", "corr-exp", Some("thr-exp"));
        let exp_out = active_producer.reserve_mission_files_at(
            base_ms + 200_000,
            &ctx_exp,
            vec!["crates/frankenterm-core/src/mission_loop.rs".to_owned()],
            true,
            60,
            "Expiring reservation check",
            vec!["WorkerBeta".to_owned()],
        );
        assert_eq!(exp_out.state, CoordinationDeliveryState::Queued);
        let exp_replay_id = exp_out.replay_id.clone().expect("exp replay id");
        assert_ne!(exp_replay_id, res_replay_id);

        harness.write_control("ok", true, &[]);
        let reserve_calls_before_exp = harness.read_server_state()["reserve_calls"]
            .as_u64()
            .unwrap();
        let rec_exp = active_producer
            .recover_and_reconcile_outbox_at(base_ms + 320_000, &["WorkerBeta".to_owned()], true)
            .expect("recover expired reservation with active sender");
        let exp_outcome = rec_exp
            .outcomes
            .iter()
            .find(|o| o.replay_id == exp_replay_id)
            .expect("expired reservation outcome");
        assert_eq!(exp_outcome.new_state, OutboxState::Superseded);
        assert_eq!(
            exp_outcome.delivery_state,
            CoordinationDeliveryState::NeedsFreshDecision
        );
        assert_eq!(
            harness.read_server_state()["reserve_calls"]
                .as_u64()
                .unwrap(),
            reserve_calls_before_exp,
            "expired reservation replay must not claim new reservation authority"
        );
    }
}
