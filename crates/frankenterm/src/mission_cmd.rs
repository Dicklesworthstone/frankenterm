//! `ft mission` CLI subcommand family (`objective-plan`, `plan`, `run`, `status`,
//! `explain`, `pause`, `resume`, `abort`).
//!
//! Extracted from `crates/frankenterm/src/main.rs` under `ft-mgy5t2.25` /
//! `ft-xxfwy.26` to shrink the CLI monolith monotonically without altering
//! `--help`, plain output, JSON payloads, or fail-closed revision-token guards.

use std::collections::HashMap;
use std::path::PathBuf;

use clap::Subcommand;

use crate::{
    MISSION_EXIT_INVALID_INPUT, MISSION_EXIT_VALIDATION, MissionCommandError,
    MissionCommandOutputFormat, MissionLifecycleVerb, MissionObjectivePlanArgs,
    acquire_mission_mutation, apply_mission_transition_plan,
    build_mission_decision_provenance_data, build_mission_objective_plan_surface,
    build_mission_operator_view_data, emit_mission_error, emit_mission_success,
    load_mission_from_path, mission_assignment_counters, mission_available_transitions,
    mission_decision_snapshot, mission_now_ms, mission_objective_plain_lines,
    mission_run_transition_plan, mission_store_error, resolve_mission_file_path,
    run_mission_lifecycle,
};

#[derive(Subcommand)]
pub(crate) enum MissionCommands {
    /// Compile an operator objective into a read-only dry-run plan
    ObjectivePlan {
        #[command(flatten)]
        args: Box<MissionObjectivePlanArgs>,
    },

    /// Validate mission contract and compute deterministic planning summary
    Plan {
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Include candidate dispatch contracts in output
        #[arg(long)]
        include_dispatch_contracts: bool,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Advance mission lifecycle into execution state and persist updated mission
    Run {
        /// Expected revision_token JSON from mission status; stale tokens fail closed
        #[arg(long)]
        expected_token: Option<String>,
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Show mission lifecycle and assignment/approval status counts
    Status {
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Explain legal lifecycle transitions and optional assignment dispatch target
    Explain {
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Optional assignment ID to resolve dispatch targeting context
        #[arg(long)]
        assignment_id: Option<String>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Pause mission execution using canonical blocked lifecycle transition
    Pause {
        /// Expected revision_token JSON from mission status
        #[arg(long)]
        expected_token: Option<String>,
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Operator reason attached to the pause summary output
        #[arg(long)]
        reason: Option<String>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Resume mission execution from blocked or retry-pending state
    Resume {
        /// Expected revision_token JSON from mission status
        #[arg(long)]
        expected_token: Option<String>,
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Abort mission execution using canonical cancelled lifecycle transition
    Abort {
        /// Expected revision_token JSON from mission status
        #[arg(long)]
        expected_token: Option<String>,
        /// Mission JSON file (default: .ft/mission/active.json)
        #[arg(long)]
        mission_file: Option<PathBuf>,

        /// Operator reason attached to the abort summary output
        #[arg(long)]
        reason: Option<String>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },
}

pub(crate) fn handle_mission_command(
    command: MissionCommands,
    layout: &frankenterm_core::config::WorkspaceLayout,
) -> anyhow::Result<()> {
    match command {
        MissionCommands::ObjectivePlan { args } => {
            let output_format = MissionCommandOutputFormat::from_flag(&args.format);
            let surface = match build_mission_objective_plan_surface(&args.common, "ft.mission.cli")
            {
                Ok(surface) => surface,
                Err(err) => emit_mission_error(output_format, err),
            };
            let plain_lines = mission_objective_plain_lines(&surface);
            emit_mission_success(output_format, serde_json::to_value(&surface)?, &plain_lines)?;
        }

        MissionCommands::Plan {
            mission_file,
            include_dispatch_contracts,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let mission = match load_mission_from_path(&mission_path) {
                Ok(mission) => mission,
                Err(err) => emit_mission_error(output_format, err),
            };

            let mut dispatch_contracts = Vec::new();
            if include_dispatch_contracts {
                for candidate in &mission.candidates {
                    let contract =
                        match mission.dispatch_contract_for_candidate(&candidate.candidate_id) {
                            Ok(contract) => contract,
                            Err(err) => emit_mission_error(
                                output_format,
                                MissionCommandError {
                                    exit_code: MISSION_EXIT_VALIDATION,
                                    error_code: "mission.dispatch_contract_failed",
                                    message: format!(
                                        "Failed to build dispatch contract for {}: {err}",
                                        candidate.candidate_id.0
                                    ),
                                    hint: Some(
                                        "Verify candidate action payload and mission provenance."
                                            .to_string(),
                                    ),
                                },
                            ),
                        };
                    dispatch_contracts.push(contract);
                }
            }

            let counters = mission_assignment_counters(&mission);
            let transitions = mission_available_transitions(mission.lifecycle_state);
            let transitions_json = transitions
                .iter()
                .map(|(kind, to)| {
                    serde_json::json!({
                        "kind": kind.to_string(),
                        "to": to.to_string(),
                    })
                })
                .collect::<Vec<_>>();
            let mission_id = mission.mission_id.0.clone();
            let mission_title = mission.title.clone();
            let mission_hash = mission.compute_hash();
            let data = serde_json::json!({
                "command": "plan",
                "mission_file": mission_path.display().to_string(),
                "mission_id": mission_id,
                "title": mission_title,
                "lifecycle_state": mission.lifecycle_state.to_string(),
                "mission_hash": mission_hash,
                "candidate_count": mission.candidates.len(),
                "assignment_count": mission.assignments.len(),
                "assignment_counters": {
                    "pending_approval": counters.pending_approval,
                    "approved": counters.approved,
                    "denied": counters.denied,
                    "expired": counters.expired,
                    "succeeded": counters.succeeded,
                    "failed": counters.failed,
                    "cancelled": counters.cancelled,
                    "unresolved": counters.unresolved,
                },
                "available_transitions": transitions_json,
                "dispatch_contract_count": dispatch_contracts.len(),
                "dispatch_contracts": dispatch_contracts,
            });
            let plain_lines = vec![
                format!("Mission plan summary for {}", mission.mission_id.0.as_str()),
                format!("  File: {}", mission_path.display()),
                format!("  Title: {}", mission.title.as_str()),
                format!("  Lifecycle: {}", mission.lifecycle_state),
                format!("  Hash: {}", mission_hash),
                format!("  Candidates: {}", mission.candidates.len()),
                format!("  Assignments: {}", mission.assignments.len()),
                format!(
                    "  Dispatch contracts: {}",
                    if include_dispatch_contracts {
                        "included"
                    } else {
                        "skipped"
                    }
                ),
            ];
            emit_mission_success(output_format, data, &plain_lines)?;
        }

        MissionCommands::Status {
            mission_file,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let mission = match load_mission_from_path(&mission_path) {
                Ok(mission) => mission,
                Err(err) => emit_mission_error(output_format, err),
            };

            let counters = mission_assignment_counters(&mission);
            let transitions = mission_available_transitions(mission.lifecycle_state);
            let transitions_json = transitions
                .iter()
                .map(|(kind, to)| {
                    serde_json::json!({
                        "kind": kind.to_string(),
                        "to": to.to_string(),
                    })
                })
                .collect::<Vec<_>>();
            let mission_id = mission.mission_id.0.clone();
            let mission_title = mission.title.clone();
            let mission_hash = mission.compute_hash();
            let operator_view = build_mission_operator_view_data(&mission, 10);
            let degraded_state = operator_view.degraded_state.clone();
            let active_decisions_count = operator_view.active_decisions.len();
            let blocked_work_count = operator_view.blocked_work.len();
            let recent_outcomes_count = operator_view.recent_outcomes.len();

            let mut blocked_preview = operator_view
                .blocked_work
                .iter()
                .take(3)
                .map(|entry| {
                    format!(
                        "{} [{}] assignee={} reason={}",
                        entry.assignment_id,
                        entry.decision_path,
                        entry.assignee,
                        entry.reason_code.as_deref().unwrap_or("none")
                    )
                })
                .collect::<Vec<_>>();
            if blocked_preview.is_empty() {
                blocked_preview.push("none".to_string());
            }

            let mut outcome_preview = operator_view
                .recent_outcomes
                .iter()
                .take(3)
                .map(|entry| {
                    format!(
                        "{} [{}] reason={} error={}",
                        entry.assignment_id,
                        entry.decision_path,
                        entry.reason_code.as_deref().unwrap_or("none"),
                        entry.error_code.as_deref().unwrap_or("none")
                    )
                })
                .collect::<Vec<_>>();
            if outcome_preview.is_empty() {
                outcome_preview.push("none".to_string());
            }

            let data = serde_json::json!({
                "command": "status",
                "revision_token": frankenterm_core::tx_execution::MissionRevisionToken::from_mission(&mission)?,
                "owner_acknowledgement": "unavailable_no_mission_driver",
                "mission_file": mission_path.display().to_string(),
                "mission_id": mission_id,
                "title": mission_title,
                "lifecycle_state": mission.lifecycle_state.to_string(),
                "terminal": mission.lifecycle_state.is_terminal(),
                "mission_hash": mission_hash,
                "candidate_count": mission.candidates.len(),
                "assignment_count": mission.assignments.len(),
                "assignment_counters": {
                    "pending_approval": counters.pending_approval,
                    "approved": counters.approved,
                    "denied": counters.denied,
                    "expired": counters.expired,
                    "succeeded": counters.succeeded,
                    "failed": counters.failed,
                    "cancelled": counters.cancelled,
                    "unresolved": counters.unresolved,
                },
                "available_transitions": transitions_json,
                "operator_view": operator_view,
            });
            let plain_lines = vec![
                format!("Mission status: {}", mission.mission_id.0.as_str()),
                "  Lifecycle is persisted state; mission-driver acknowledgement unavailable"
                    .to_string(),
                format!("  File: {}", mission_path.display()),
                format!("  Lifecycle: {}", mission.lifecycle_state),
                format!("  Terminal: {}", mission.lifecycle_state.is_terminal()),
                format!("  Hash: {}", mission_hash),
                format!("  Candidates: {}", mission.candidates.len()),
                format!(
                    "  Assignments: {} (succeeded={}, failed={}, unresolved={})",
                    mission.assignments.len(),
                    counters.succeeded,
                    counters.failed,
                    counters.unresolved
                ),
                format!("  Awaiting approval: {}", counters.pending_approval),
                format!(
                    "  Legal transitions from current state: {}",
                    transitions.len()
                ),
                format!(
                    "  Degraded: {} ({}, severity={})",
                    degraded_state.is_degraded,
                    degraded_state.code.as_str(),
                    degraded_state.severity.as_str()
                ),
                format!("  Degraded summary: {}", degraded_state.summary.as_str()),
                format!(
                    "  Operator action: {}",
                    degraded_state.operator_action.as_str()
                ),
                format!("  Active decisions: {}", active_decisions_count),
                format!(
                    "  Blocked work: {} ({})",
                    blocked_work_count,
                    blocked_preview.join("; ")
                ),
                format!(
                    "  Recent outcomes: {} ({})",
                    recent_outcomes_count,
                    outcome_preview.join("; ")
                ),
            ];
            emit_mission_success(output_format, data, &plain_lines)?;
        }

        MissionCommands::Explain {
            mission_file,
            assignment_id,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let mission = match load_mission_from_path(&mission_path) {
                Ok(mission) => mission,
                Err(err) => emit_mission_error(output_format, err),
            };

            let transitions = mission_available_transitions(mission.lifecycle_state);
            let transitions_json = transitions
                .iter()
                .map(|(kind, to)| {
                    serde_json::json!({
                        "kind": kind.to_string(),
                        "to": to.to_string(),
                    })
                })
                .collect::<Vec<_>>();
            let requested_assignment_id = assignment_id.map(|raw_assignment_id| {
                let trimmed = raw_assignment_id.trim().to_string();
                if trimmed.is_empty() {
                    emit_mission_error(
                        output_format,
                        MissionCommandError {
                            exit_code: MISSION_EXIT_INVALID_INPUT,
                            error_code: "mission.assignment_id_empty",
                            message: "assignment_id cannot be empty".to_string(),
                            hint: None,
                        },
                    );
                }
                trimmed
            });
            let candidate_lookup: HashMap<&str, &frankenterm_core::plan::CandidateAction> = mission
                .candidates
                .iter()
                .map(|candidate| (candidate.candidate_id.0.as_str(), candidate))
                .collect();
            let assignment_context = if let Some(requested_assignment_id) =
                requested_assignment_id.as_deref()
            {
                let assignment = match mission
                    .assignments
                    .iter()
                    .find(|assignment| assignment.assignment_id.0 == requested_assignment_id)
                {
                    Some(assignment) => assignment,
                    None => emit_mission_error(
                        output_format,
                        MissionCommandError {
                            exit_code: MISSION_EXIT_INVALID_INPUT,
                            error_code: "mission.assignment_not_found",
                            message: format!(
                                "Unable to resolve assignment dispatch target for {}",
                                requested_assignment_id
                            ),
                            hint: Some(
                                "Use `ft mission status` to inspect known assignment IDs."
                                    .to_string(),
                            ),
                        },
                    ),
                };
                let candidate_action = candidate_lookup
                    .get(assignment.candidate_id.0.as_str())
                    .copied();
                let assignment_snapshot = mission_decision_snapshot(assignment, candidate_action);
                let assignment_decision_path = assignment_snapshot.decision_path.clone();
                let dispatch_contract =
                    match mission.dispatch_contract_for_candidate(&assignment.candidate_id) {
                        Ok(contract) => contract,
                        Err(err) => emit_mission_error(
                            output_format,
                            MissionCommandError {
                                exit_code: MISSION_EXIT_VALIDATION,
                                error_code: "mission.dispatch_contract_failed",
                                message: format!(
                                    "Unable to build dispatch contract for assignment {}: {err}",
                                    assignment.assignment_id.0
                                ),
                                hint: Some(
                                    "Verify candidate action payload and mission provenance."
                                        .to_string(),
                                ),
                            },
                        ),
                    };
                let target = match mission.resolve_dispatch_target(&assignment.assignment_id) {
                    Ok(target) => target,
                    Err(err) => emit_mission_error(
                        output_format,
                        MissionCommandError {
                            exit_code: MISSION_EXIT_INVALID_INPUT,
                            error_code: "mission.assignment_not_found",
                            message: format!(
                                "Unable to resolve assignment dispatch target for {}: {err}",
                                assignment.assignment_id.0
                            ),
                            hint: Some(
                                "Use `ft mission status` to inspect known assignment IDs."
                                    .to_string(),
                            ),
                        },
                    ),
                };
                let dry_run = match mission
                    .dispatch_assignment_dry_run(&assignment.assignment_id, mission_now_ms())
                {
                    Ok(execution) => execution,
                    Err(err) => emit_mission_error(
                        output_format,
                        MissionCommandError {
                            exit_code: MISSION_EXIT_VALIDATION,
                            error_code: "mission.dispatch_dry_run_failed",
                            message: format!(
                                "Unable to generate dry-run dispatch envelope for {}: {err}",
                                assignment.assignment_id.0
                            ),
                            hint: None,
                        },
                    ),
                };
                Some(serde_json::json!({
                    "assignment_id": assignment.assignment_id.0.clone(),
                    "candidate_id": assignment.candidate_id.0.clone(),
                    "decision_path": assignment_decision_path,
                    "assignment_state": assignment_snapshot,
                    "target": target,
                    "dispatch_contract": dispatch_contract,
                    "dry_run_execution": dry_run,
                }))
            } else {
                None
            };
            let failure_catalog = [
                frankenterm_core::plan::MissionFailureCode::PolicyDenied,
                frankenterm_core::plan::MissionFailureCode::ReservationConflict,
                frankenterm_core::plan::MissionFailureCode::RateLimited,
                frankenterm_core::plan::MissionFailureCode::StaleState,
                frankenterm_core::plan::MissionFailureCode::DispatchError,
                frankenterm_core::plan::MissionFailureCode::ApprovalRequired,
                frankenterm_core::plan::MissionFailureCode::ApprovalDenied,
                frankenterm_core::plan::MissionFailureCode::ApprovalExpired,
            ]
            .iter()
            .map(|code| {
                serde_json::json!({
                    "code": format!("{code:?}"),
                    "reason_code": code.reason_code(),
                    "error_code": code.error_code(),
                })
            })
            .collect::<Vec<_>>();
            let mission_id = mission.mission_id.0.clone();
            let operator_view = build_mission_operator_view_data(&mission, 10);
            let degraded_state = operator_view.degraded_state.clone();
            let decision_provenance = build_mission_decision_provenance_data(
                &mission,
                requested_assignment_id.as_deref(),
                10,
            );
            let active_decisions_count = operator_view.active_decisions.len();
            let blocked_work_count = operator_view.blocked_work.len();
            let recent_outcomes_count = operator_view.recent_outcomes.len();
            let decision_provenance_count = decision_provenance.len();

            let data = serde_json::json!({
                "command": "explain",
                "mission_file": mission_path.display().to_string(),
                "mission_id": mission_id,
                "lifecycle_state": mission.lifecycle_state.to_string(),
                "available_transitions": transitions_json,
                "failure_catalog": failure_catalog,
                "assignment_context": assignment_context,
                "operator_view": operator_view,
                "decision_provenance": decision_provenance,
            });
            let mut plain_lines = vec![
                format!("Mission explain: {}", mission.mission_id.0.as_str()),
                format!("  File: {}", mission_path.display()),
                format!("  Lifecycle: {}", mission.lifecycle_state),
                format!(
                    "  Degraded: {} ({}, severity={})",
                    degraded_state.is_degraded,
                    degraded_state.code.as_str(),
                    degraded_state.severity.as_str()
                ),
                format!("  Degraded summary: {}", degraded_state.summary.as_str()),
                format!(
                    "  Operator action: {}",
                    degraded_state.operator_action.as_str()
                ),
                format!("  Active decisions: {}", active_decisions_count),
                format!("  Blocked work: {}", blocked_work_count),
                format!("  Recent outcomes: {}", recent_outcomes_count),
                format!(
                    "  Decision provenance traces: {}",
                    decision_provenance_count
                ),
                "  Legal transitions:".to_string(),
            ];
            for (kind, to) in &transitions {
                plain_lines.push(format!("    - {} -> {}", kind, to));
            }
            if let Some(context) = data
                .get("assignment_context")
                .and_then(|value| value.as_object())
                .filter(|obj| !obj.is_empty())
            {
                plain_lines.push("  Assignment context:".to_string());
                if let Some(assignment) = context
                    .get("assignment_id")
                    .and_then(serde_json::Value::as_str)
                {
                    plain_lines.push(format!("    - assignment_id: {assignment}"));
                }
                if let Some(decision_path) = context
                    .get("decision_path")
                    .and_then(serde_json::Value::as_str)
                {
                    plain_lines.push(format!("    - decision_path: {decision_path}"));
                }
            }
            if let Some(traces) = data
                .get("decision_provenance")
                .and_then(serde_json::Value::as_array)
            {
                for trace in traces.iter().take(3) {
                    let assignment_id = trace
                        .get("assignment")
                        .and_then(|value| value.get("assignment_id"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    let decision_path = trace
                        .get("assignment")
                        .and_then(|value| value.get("decision_path"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    plain_lines.push(format!(
                        "  Provenance trace: {} [{}]",
                        assignment_id, decision_path
                    ));
                }
            }
            emit_mission_success(output_format, data, &plain_lines)?;
        }

        MissionCommands::Run {
            expected_token,
            mission_file,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let mutation =
                match acquire_mission_mutation(layout, &mission_path, expected_token.as_deref()) {
                    Ok(guard) => guard,
                    Err(err) => emit_mission_error(output_format, err),
                };
            let mut mission = mutation.mission().clone();
            let plan = match mission_run_transition_plan(mission.lifecycle_state) {
                Ok(plan) => plan,
                Err(err) => emit_mission_error(output_format, err),
            };
            let transitions = match apply_mission_transition_plan(
                &mut mission,
                &plan,
                mission_now_ms(),
                "cli_run",
            ) {
                Ok(transitions) => transitions,
                Err(err) => emit_mission_error(output_format, err),
            };
            let mutation = match mutation.commit(&mut mission).map_err(mission_store_error) {
                Ok(receipt) => receipt,
                Err(err) => emit_mission_error(output_format, err),
            };
            let transitions_json = transitions
                .iter()
                .map(|transition| {
                    serde_json::json!({
                        "from": transition.from.to_string(),
                        "to": transition.to.to_string(),
                        "kind": transition.kind.to_string(),
                    })
                })
                .collect::<Vec<_>>();
            let mission_hash = mission.compute_hash();
            let data = serde_json::json!({
                "command": "run",
                "mutation": mutation,
                "mission_file": mission_path.display().to_string(),
                "mission_id": mission.mission_id.0.clone(),
                "lifecycle_state": mission.lifecycle_state.to_string(),
                "no_op": transitions.is_empty(),
                "transitions": transitions_json,
                "mission_hash": mission_hash,
            });
            let plain_lines = vec![
                format!("Mission run: {}", mission.mission_id.0.as_str()),
                format!(
                    "  Persistence: {}; request only, mission-driver acknowledgement unavailable",
                    mutation.durability
                ),
                format!("  File: {}", mission_path.display()),
                format!("  Lifecycle: {}", mission.lifecycle_state),
                format!("  Transitions applied: {}", transitions.len()),
                format!("  Hash: {}", mission_hash),
            ];
            emit_mission_success(output_format, data, &plain_lines)?;
        }

        MissionCommands::Pause {
            expected_token,
            mission_file,
            reason,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let (data, plain_lines) = match run_mission_lifecycle(
                layout,
                &mission_path,
                MissionLifecycleVerb::Pause,
                expected_token.as_deref(),
                reason.as_deref(),
                "cli-operator",
            ) {
                Ok(result) => result,
                Err(err) => emit_mission_error(output_format, err),
            };
            emit_mission_success(output_format, data, &plain_lines)?;
        }

        MissionCommands::Resume {
            expected_token,
            mission_file,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let (data, plain_lines) = match run_mission_lifecycle(
                layout,
                &mission_path,
                MissionLifecycleVerb::Resume,
                expected_token.as_deref(),
                None,
                "cli-operator",
            ) {
                Ok(result) => result,
                Err(err) => emit_mission_error(output_format, err),
            };
            emit_mission_success(output_format, data, &plain_lines)?;
        }

        MissionCommands::Abort {
            expected_token,
            mission_file,
            reason,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let mission_path = resolve_mission_file_path(layout, mission_file);
            let (data, plain_lines) = match run_mission_lifecycle(
                layout,
                &mission_path,
                MissionLifecycleVerb::Abort,
                expected_token.as_deref(),
                reason.as_deref(),
                "cli-operator",
            ) {
                Ok(result) => result,
                Err(err) => emit_mission_error(output_format, err),
            };
            emit_mission_success(output_format, data, &plain_lines)?;
        }
    }

    Ok(())
}
