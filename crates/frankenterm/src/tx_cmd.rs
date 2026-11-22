//! `ft tx` CLI subcommand family (`plan`, `run`, `rollback`, `show`, `reconcile`).
//!
//! Extracted from `crates/frankenterm/src/main.rs` under `ft-mgy5t2.25` /
//! `ft-xxfwy.26` to shrink the CLI monolith monotonically without altering
//! `--help`, plain output, JSON payloads, or fail-closed execution contracts.

use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::Subcommand;

use crate::{
    MISSION_EXIT_INVALID_INPUT, MISSION_EXIT_IO, MISSION_EXIT_VALIDATION, MissionCommandError,
    MissionCommandOutputFormat, RobotMissionKillSwitchLevelArg, RobotTxPlanData, RobotTxShowData,
    TxCommandExecutionError, TxRuntimeUnavailable, emit_mission_error, emit_mission_success,
    execute_tx_rollback_with_executor, execute_tx_run_with_executor,
    load_mission_tx_contract_from_guard, load_mission_tx_contract_from_path,
    lock_mission_tx_contract, mission_now_ms, mission_tx_command_error,
    resolve_mission_tx_file_path, resolve_real_tx_runtime, resolve_tx_contract_capabilities,
    robot_tx_transition_info, tx_commit_outcome_label, tx_compensation_outcome_label,
    tx_outcome_label, tx_prepare_outcome_label, tx_rollback_has_compensation_candidate,
    tx_rollback_receipt_hint, tx_rollback_requires_terminal_backend,
    tx_run_probes_terminal_backend, with_persisted_kill_switch,
};

#[derive(Subcommand)]
pub(crate) enum TxCommands {
    /// Validate and summarize a mission transaction contract
    Plan {
        /// Tx contract JSON file (default: .ft/mission/tx-active.json)
        #[arg(long)]
        contract_file: Option<PathBuf>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Execute deterministic prepare+commit (and compensation on partial failure)
    Run {
        /// Tx contract JSON file (default: .ft/mission/tx-active.json)
        #[arg(long)]
        contract_file: Option<PathBuf>,

        /// Inject a deterministic commit failure at this step ID
        #[arg(long)]
        fail_step: Option<String>,

        /// Treat mission as paused (commit is suspended)
        #[arg(long)]
        paused: bool,

        /// Kill-switch level for prepare/commit gates
        #[arg(long, value_enum, default_value = "off")]
        kill_switch: RobotMissionKillSwitchLevelArg,

        /// Preview prepare-phase results without executing commit/compensation
        #[arg(long)]
        dry_run: bool,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Execute compensation phase (rollback) for committed steps
    Rollback {
        /// Tx contract JSON file (default: .ft/mission/tx-active.json)
        #[arg(long)]
        contract_file: Option<PathBuf>,

        /// Inject a deterministic compensation failure for this step ID
        #[arg(long)]
        fail_compensation_for_step: Option<String>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Inspect tx contract lifecycle, receipts, and legal transitions
    Show {
        /// Tx contract JSON file (default: .ft/mission/tx-active.json)
        #[arg(long)]
        contract_file: Option<PathBuf>,

        /// Include full contract payload in response
        #[arg(long)]
        include_contract: bool,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },

    /// Settle a step a crash left Pending, from proof of what it did
    ///
    /// Dispatches nothing. The first run prints an allow-once code for this
    /// exact claim; run the same command again with --approval-code to settle
    /// the record. `ft tx run` and `ft tx rollback` then read the outcome.
    Reconcile {
        /// Step whose Pending record to settle
        #[arg(long)]
        step: String,

        /// What the evidence shows the effect did. A commit is success or
        /// failed; failed lets it be dispatched again once an hour has passed
        /// since its dispatch, and also covers an effect undone by hand. An
        /// undo is compensated or failed.
        #[arg(long, value_parser = ["success", "failed", "compensated"])]
        outcome: String,

        /// What shows it. Stored redacted in the ledger, with a digest
        #[arg(long)]
        evidence: String,

        /// Execution holding the record, when several do
        #[arg(long)]
        execution: Option<String>,

        /// Allow-once code printed by the first run
        #[arg(long)]
        approval_code: Option<String>,

        /// Tx contract JSON file (default: .ft/mission/tx-active.json)
        #[arg(long)]
        contract_file: Option<PathBuf>,

        /// Output format: plain or json
        #[arg(long, short = 'f', default_value = "plain", value_parser = ["plain", "json"])]
        format: String,
    },
}

pub(crate) async fn handle_tx_command(
    command: TxCommands,
    layout: &frankenterm_core::config::WorkspaceLayout,
    config: &frankenterm_core::config::Config,
) -> anyhow::Result<()> {
    match command {
        TxCommands::Plan {
            contract_file,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let contract_path = resolve_mission_tx_file_path(layout, contract_file);
            let contract = match load_mission_tx_contract_from_path(&contract_path) {
                Ok(contract) => contract,
                Err(err) => emit_mission_error(output_format, err),
            };

            let transitions = robot_tx_transition_info(contract.lifecycle_state);
            let data = RobotTxPlanData {
                contract_file: contract_path.display().to_string(),
                tx_id: contract.intent.tx_id.0.clone(),
                plan_id: contract.plan.plan_id.0.clone(),
                lifecycle_state: contract.lifecycle_state,
                step_count: contract.plan.steps.len(),
                precondition_count: contract.plan.preconditions.len(),
                compensation_count: contract.plan.compensations.len(),
                legal_transitions: transitions.clone(),
            };
            let legal_transitions = if transitions.is_empty() {
                "none".to_string()
            } else {
                transitions
                    .iter()
                    .map(|transition| format!("{} -> {}", transition.kind, transition.to))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let plain_lines = vec![
                format!("Tx plan summary for {}", data.tx_id),
                format!("  File: {}", data.contract_file),
                format!("  Plan: {}", data.plan_id),
                format!("  Lifecycle: {}", data.lifecycle_state),
                format!("  Steps: {}", data.step_count),
                format!("  Preconditions: {}", data.precondition_count),
                format!("  Compensations: {}", data.compensation_count),
                format!("  Legal transitions: {legal_transitions}"),
            ];
            emit_mission_success(output_format, serde_json::to_value(&data)?, &plain_lines)?;
        }
        TxCommands::Run {
            contract_file,
            fail_step,
            paused,
            kill_switch,
            dry_run,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let contract_path = resolve_mission_tx_file_path(layout, contract_file);
            let contract_lock = if dry_run {
                None
            } else {
                Some(
                    lock_mission_tx_contract(&layout.root, &contract_path)
                        .unwrap_or_else(|err| emit_mission_error(output_format, err)),
                )
            };
            let contract_result = match contract_lock.as_ref() {
                Some(contract_lock) => load_mission_tx_contract_from_guard(contract_lock),
                None => load_mission_tx_contract_from_path(&contract_path),
            };
            let mut contract = match contract_result {
                Ok(contract) => contract,
                Err(err) => emit_mission_error(output_format, err),
            };
            let execution_contract_path = contract_lock
                .as_ref()
                .map_or(contract_path.as_path(), |contract_lock| {
                    contract_lock.authoritative_path()
                });

            if let Some(fail_step_id) = fail_step.as_deref()
                && !contract
                    .plan
                    .steps
                    .iter()
                    .any(|step| step.step_id.0 == fail_step_id)
            {
                emit_mission_error(
                    output_format,
                    MissionCommandError {
                        exit_code: MISSION_EXIT_INVALID_INPUT,
                        error_code: "mission.tx.unknown_fail_step",
                        message: format!("Unknown --fail-step: {fail_step_id}"),
                        hint: Some(
                            "Use `ft tx show --include-contract` to inspect valid step IDs."
                                .to_string(),
                        ),
                    },
                );
            }

            let started = Instant::now();
            let now_ms = mission_now_ms();
            let kill_switch = kill_switch.into();
            let (real_runtime, fallback_reason) = resolve_real_tx_runtime(
                config,
                layout,
                tx_run_probes_terminal_backend(&contract, kill_switch, paused),
            )
            .await;
            let executor_label = if real_runtime.is_some() {
                "pane_executor"
            } else {
                "synthetic_fallback"
            };
            tracing::info!(
                command = "tx.run",
                tx_id = %contract.intent.tx_id.0,
                plan_id = %contract.plan.plan_id.0,
                contract_file = %execution_contract_path.display(),
                executor_type = executor_label,
                dry_run,
                paused,
                fail_step = fail_step.as_deref().unwrap_or(""),
                "tx run starting"
            );
            let data = if let Some((storage, wezterm, tx_storage)) = real_runtime {
                let policy_engine = std::cell::RefCell::new(
                    with_persisted_kill_switch(
                        frankenterm_core::policy::PolicyEngine::new(
                            config.safety.rate_limit_per_pane,
                            config.safety.rate_limit_global,
                            config.safety.require_prompt_active,
                        )
                        .with_tuning(&config.tuning)
                        .with_command_gate_config(config.safety.command_gate.clone())
                        .with_policy_rules(config.safety.rules.clone())
                        .with_redaction_config(&config.safety.redaction),
                        &storage,
                        "tx",
                    )
                    .await,
                );
                let approvals = frankenterm_core::plan::StorageBackedPrepareApprovalChecker::new(
                    Some(&storage),
                );
                let resolved_capabilities = resolve_tx_contract_capabilities(
                    &frankenterm_core::cx::Cx::current()
                        .unwrap_or_else(frankenterm_core::cx::for_request),
                    &contract,
                    &storage,
                    Some(layout.ipc_socket_path.as_path()),
                )
                .await;
                let targets = frankenterm_core::plan::StorageBackedPrepareTargetLookup::new(
                    None,
                    Some(&storage),
                )
                .with_resolved_capabilities(resolved_capabilities);
                let prepare_context = frankenterm_core::plan::TxPrepareEvaluationContext::new(
                    layout.root.to_string_lossy().to_string(),
                )
                .with_actor(frankenterm_core::policy::ActorKind::Human);
                let executor = frankenterm_core::tx_execution::PaneStepExecutor::new(
                    wezterm,
                    policy_engine,
                    approvals,
                    targets,
                    prepare_context,
                )
                .with_storage_adapter(tx_storage);
                execute_tx_run_with_executor(
                    executor,
                    execution_contract_path,
                    contract_lock.as_ref(),
                    &mut contract,
                    kill_switch,
                    paused,
                    fail_step.clone(),
                    dry_run,
                    now_ms,
                )
            } else if !dry_run {
                // ft-pmbe1 FAIL-CLOSED: real tx runtime unavailable -> refuse to commit
                // through the synthetic allow-all executor (policy + approval bypass +
                // durable ledger poisoning). Surfaced via the .map_err handler below.
                Err(TxCommandExecutionError::refused_synthetic_commit(
                    fallback_reason.as_ref(),
                ))
            } else {
                if let Some(reason) = fallback_reason.as_ref().map(TxRuntimeUnavailable::reason) {
                    tracing::warn!(%reason, "synthetic dry-run preview (real tx runtime unavailable)");
                }
                execute_tx_run_with_executor(
                    frankenterm_core::tx_execution::SyntheticStepExecutor,
                    execution_contract_path,
                    contract_lock.as_ref(),
                    &mut contract,
                    kill_switch,
                    paused,
                    fail_step.clone(),
                    dry_run,
                    now_ms,
                )
            }
            .map_err(mission_tx_command_error)
            .unwrap_or_else(|err| emit_mission_error(output_format, err));

            tracing::info!(
                command = "tx.run",
                tx_id = %data.tx_id,
                plan_id = %data.plan_id,
                contract_file = %data.contract_file,
                executor_type = executor_label,
                dry_run,
                final_state = %data.final_state,
                prepare_outcome = tx_prepare_outcome_label(&data.prepare_report.outcome),
                elapsed_ms = started.elapsed().as_millis(),
                "tx run completed"
            );

            let mut plain_lines = vec![
                format!("Tx run summary for {}", data.tx_id),
                format!("  File: {}", data.contract_file),
                format!("  Plan: {}", data.plan_id),
                format!("  Mode: {}", if dry_run { "dry_run" } else { "execute" }),
                format!("  Executor: {executor_label}"),
                format!(
                    "  Prepare outcome: {}",
                    tx_prepare_outcome_label(&data.prepare_report.outcome)
                ),
            ];
            if let Some(reason) = fallback_reason.as_ref().map(TxRuntimeUnavailable::reason) {
                plain_lines.push(format!("  Fallback reason: {reason}"));
            }
            if let Some(commit_report) = data.commit_report.as_ref() {
                plain_lines.push(format!(
                    "  Commit outcome: {}",
                    tx_commit_outcome_label(&commit_report.outcome)
                ));
                plain_lines.push(format!(
                    "  Commit counts: committed={} failed={} skipped={}",
                    commit_report.committed_count,
                    commit_report.failed_count,
                    commit_report.skipped_count
                ));
            } else {
                plain_lines.push("  Commit outcome: not_started".to_string());
            }
            if let Some(compensation_report) = data.compensation_report.as_ref() {
                plain_lines.push(format!(
                    "  Compensation outcome: {}",
                    tx_compensation_outcome_label(&compensation_report.outcome)
                ));
                plain_lines.push(format!(
                    "  Compensation counts: compensated={} failed={} skipped={}",
                    compensation_report.compensated_count,
                    compensation_report.failed_count,
                    compensation_report.skipped_count
                ));
            } else {
                plain_lines.push("  Compensation outcome: not_needed".to_string());
            }
            plain_lines.push(format!("  Final state: {}", data.final_state));
            emit_mission_success(output_format, serde_json::to_value(&data)?, &plain_lines)?;
        }
        TxCommands::Rollback {
            contract_file,
            fail_compensation_for_step,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let contract_path = resolve_mission_tx_file_path(layout, contract_file);
            let contract_lock = lock_mission_tx_contract(&layout.root, &contract_path)
                .unwrap_or_else(|err| emit_mission_error(output_format, err));
            let mut contract = match load_mission_tx_contract_from_guard(&contract_lock) {
                Ok(contract) => contract,
                Err(err) => emit_mission_error(output_format, err),
            };
            let execution_contract_path = contract_lock.authoritative_path();

            let now_ms = mission_now_ms();
            let commit_report = match tx_rollback_receipt_hint(&contract, now_ms) {
                Ok(report) => report,
                Err(err) => emit_mission_error(
                    output_format,
                    MissionCommandError {
                        exit_code: MISSION_EXIT_INVALID_INPUT,
                        error_code: "mission.tx.rollback_receipts_required",
                        message: err,
                        hint: Some(
                            "Run `ft tx show --include-contract` to inspect persisted commit receipts. Do not rerun the commit or rollback solely to repair missing receipts: durable state may represent an external effect that was already dispatched. Reconcile the contract with the workspace `.ft/tx_ledgers` records; do not fabricate receipts."
                                .to_string(),
                        ),
                    },
                ),
            };
            if let Some(step_id) = fail_compensation_for_step.as_deref()
                && !tx_rollback_has_compensation_candidate(
                    &contract,
                    commit_report.as_ref(),
                    step_id,
                )
            {
                emit_mission_error(
                    output_format,
                    MissionCommandError {
                        exit_code: MISSION_EXIT_INVALID_INPUT,
                        error_code: "mission.tx.unknown_compensation_step",
                        message: format!("Unknown --fail-compensation-for-step: {step_id}"),
                        hint: Some(
                            "Use a committed step ID from `ft tx show --include-contract`."
                                .to_string(),
                        ),
                    },
                );
            }
            let started = Instant::now();
            let (real_runtime, fallback_reason) = resolve_real_tx_runtime(
                config,
                layout,
                tx_rollback_requires_terminal_backend(&contract, commit_report.as_ref()),
            )
            .await;
            let executor_label = if real_runtime.is_some() {
                "pane_executor"
            } else {
                "synthetic_fallback"
            };
            tracing::info!(
                command = "tx.rollback",
                tx_id = %contract.intent.tx_id.0,
                plan_id = %contract.plan.plan_id.0,
                contract_file = %execution_contract_path.display(),
                executor_type = executor_label,
                fail_compensation_for_step = fail_compensation_for_step.as_deref().unwrap_or(""),
                "tx rollback starting"
            );
            let data = if let Some((storage, wezterm, tx_storage)) = real_runtime {
                let policy_engine = std::cell::RefCell::new(
                    with_persisted_kill_switch(
                        frankenterm_core::policy::PolicyEngine::new(
                            config.safety.rate_limit_per_pane,
                            config.safety.rate_limit_global,
                            config.safety.require_prompt_active,
                        )
                        .with_tuning(&config.tuning)
                        .with_command_gate_config(config.safety.command_gate.clone())
                        .with_policy_rules(config.safety.rules.clone())
                        .with_redaction_config(&config.safety.redaction),
                        &storage,
                        "tx",
                    )
                    .await,
                );
                let approvals = frankenterm_core::plan::StorageBackedPrepareApprovalChecker::new(
                    Some(&storage),
                );
                let resolved_capabilities = resolve_tx_contract_capabilities(
                    &frankenterm_core::cx::Cx::current()
                        .unwrap_or_else(frankenterm_core::cx::for_request),
                    &contract,
                    &storage,
                    Some(layout.ipc_socket_path.as_path()),
                )
                .await;
                let targets = frankenterm_core::plan::StorageBackedPrepareTargetLookup::new(
                    None,
                    Some(&storage),
                )
                .with_resolved_capabilities(resolved_capabilities);
                let prepare_context = frankenterm_core::plan::TxPrepareEvaluationContext::new(
                    layout.root.to_string_lossy().to_string(),
                )
                .with_actor(frankenterm_core::policy::ActorKind::Human);
                let executor = frankenterm_core::tx_execution::PaneStepExecutor::new(
                    wezterm,
                    policy_engine,
                    approvals,
                    targets,
                    prepare_context,
                )
                .with_storage_adapter(tx_storage);
                execute_tx_rollback_with_executor(
                    executor,
                    execution_contract_path,
                    &contract_lock,
                    &mut contract,
                    fail_compensation_for_step.as_deref(),
                    now_ms,
                )
            } else {
                // ft-4s5vj FAIL-CLOSED: `ft tx rollback` has no dry-run mode, so the
                // synthetic allow-all executor here would ALWAYS fabricate rollback
                // success — no real pane compensation runs, yet the report claims the
                // rollback SUCCEEDED. When the real tx runtime (storage + terminal
                // backend) is unavailable, refuse instead so a real commit's effects
                // cannot silently persist behind a fabricated "rolled back" report.
                // (Mirrors ft-pmbe1's run-path guard.)
                if let Some(reason) = fallback_reason.as_ref().map(TxRuntimeUnavailable::reason) {
                    tracing::warn!(
                        %reason,
                        "refusing tx rollback: real tx runtime unavailable (synthetic executor would fabricate rollback success)"
                    );
                }
                emit_mission_error(
                    output_format,
                    MissionCommandError {
                        exit_code: if fallback_reason.is_some() {
                            MISSION_EXIT_IO
                        } else {
                            MISSION_EXIT_VALIDATION
                        },
                        error_code: fallback_reason.as_ref().map_or(
                            "mission.tx.real_runtime_unavailable",
                            TxRuntimeUnavailable::mission_error_code,
                        ),
                        message: format!(
                            "real tx runtime unavailable{}; refusing to report rollback success through the synthetic executor — no real compensation would run, so the prior commit's effects would persist while the report claims they were undone. Restore the storage and terminal backend, then re-run the rollback.",
                            fallback_reason
                                .as_ref()
                                .map(|cause| format!(" ({})", cause.reason()))
                                .unwrap_or_default()
                        ),
                        hint: Some(
                            "The transaction was NOT rolled back; its committed effects are unchanged. Restore the storage/terminal backend and re-run `ft tx rollback`."
                                .to_string(),
                        ),
                    },
                )
            }
            .map_err(mission_tx_command_error)
            .unwrap_or_else(|err| emit_mission_error(output_format, err));

            tracing::info!(
                command = "tx.rollback",
                tx_id = %data.tx_id,
                plan_id = %data.plan_id,
                contract_file = %data.contract_file,
                executor_type = executor_label,
                final_state = %data.final_state,
                compensation_outcome = tx_compensation_outcome_label(&data.compensation_report.outcome),
                elapsed_ms = started.elapsed().as_millis(),
                "tx rollback completed"
            );
            let mut plain_lines = vec![
                format!("Tx rollback summary for {}", data.tx_id),
                format!("  File: {}", data.contract_file),
                format!("  Plan: {}", data.plan_id),
                format!("  Executor: {executor_label}"),
                format!(
                    "  Compensation outcome: {}",
                    tx_compensation_outcome_label(&data.compensation_report.outcome)
                ),
                format!(
                    "  Compensation counts: compensated={} failed={} skipped={}",
                    data.compensation_report.compensated_count,
                    data.compensation_report.failed_count,
                    data.compensation_report.skipped_count
                ),
                format!("  Final state: {}", data.final_state),
            ];
            if !data.compensation_report.unresolved_step_ids.is_empty() {
                plain_lines.push(format!(
                    "  Reconciliation required for steps: {}",
                    data.compensation_report.unresolved_step_ids.join(", ")
                ));
            }
            let plain_lines =
                if let Some(reason) = fallback_reason.as_ref().map(TxRuntimeUnavailable::reason) {
                    let mut lines = plain_lines;
                    lines.push(format!("  Fallback reason: {reason}"));
                    lines
                } else {
                    plain_lines
                };
            emit_mission_success(output_format, serde_json::to_value(&data)?, &plain_lines)?;
        }
        TxCommands::Show {
            contract_file,
            include_contract,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let contract_path = resolve_mission_tx_file_path(layout, contract_file);
            let contract = match load_mission_tx_contract_from_path(&contract_path) {
                Ok(contract) => contract,
                Err(err) => emit_mission_error(output_format, err),
            };

            let transitions = robot_tx_transition_info(contract.lifecycle_state);
            let data = RobotTxShowData {
                contract_file: contract_path.display().to_string(),
                tx_id: contract.intent.tx_id.0.clone(),
                plan_id: contract.plan.plan_id.0.clone(),
                lifecycle_state: contract.lifecycle_state,
                outcome: contract.outcome.clone(),
                step_count: contract.plan.steps.len(),
                precondition_count: contract.plan.preconditions.len(),
                compensation_count: contract.plan.compensations.len(),
                receipt_count: contract.receipts.len(),
                legal_transitions: transitions.clone(),
                contract: include_contract.then_some(contract),
            };
            let legal_transitions = if transitions.is_empty() {
                "none".to_string()
            } else {
                transitions
                    .iter()
                    .map(|transition| format!("{} -> {}", transition.kind, transition.to))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let plain_lines = vec![
                format!("Tx status for {}", data.tx_id),
                format!("  File: {}", data.contract_file),
                format!("  Plan: {}", data.plan_id),
                format!("  Lifecycle: {}", data.lifecycle_state),
                format!("  Outcome: {}", tx_outcome_label(&data.outcome)),
                format!("  Steps: {}", data.step_count),
                format!("  Preconditions: {}", data.precondition_count),
                format!("  Compensations: {}", data.compensation_count),
                format!("  Receipts: {}", data.receipt_count),
                format!("  Legal transitions: {legal_transitions}"),
                format!(
                    "  Contract payload: {}",
                    if include_contract {
                        "included"
                    } else {
                        "omitted"
                    }
                ),
            ];
            emit_mission_success(output_format, serde_json::to_value(&data)?, &plain_lines)?;
        }
        TxCommands::Reconcile {
            step,
            outcome,
            evidence,
            execution,
            approval_code,
            contract_file,
            format,
        } => {
            let output_format = MissionCommandOutputFormat::from_flag(&format);
            let contract_path = resolve_mission_tx_file_path(layout, contract_file);
            match run_tx_reconcile(
                layout,
                config,
                &contract_path,
                TxReconcileClaim {
                    step: &step,
                    outcome: &outcome,
                    evidence: &evidence,
                    execution: execution.as_deref(),
                },
                approval_code.as_deref(),
            )
            .await
            {
                Ok((data, plain_lines)) => {
                    emit_mission_success(output_format, data, &plain_lines)?;
                }
                Err(err) => emit_mission_error(output_format, err),
            }
        }
    }

    Ok(())
}

/// What `ft tx reconcile` says about one step.
struct TxReconcileClaim<'a> {
    step: &'a str,
    outcome: &'a str,
    evidence: &'a str,
    execution: Option<&'a str>,
}

/// The first run issues an allow-once code for exactly this claim about exactly
/// this record; the run holding the code consumes it and settles the record.
async fn run_tx_reconcile(
    layout: &frankenterm_core::config::WorkspaceLayout,
    config: &frankenterm_core::config::Config,
    contract_path: &Path,
    claim: TxReconcileClaim<'_>,
    approval_code: Option<&str>,
) -> Result<(serde_json::Value, Vec<String>), MissionCommandError> {
    use frankenterm_core::tx_execution::{
        PendingEffectResolution, TxExecutionError, begin_pending_reconciliation,
    };

    let failed = |error_code: &'static str, message: String| MissionCommandError {
        exit_code: MISSION_EXIT_IO,
        error_code,
        message,
        hint: None,
    };
    let TxReconcileClaim {
        step,
        outcome,
        evidence,
        execution,
    } = claim;
    let resolution = match outcome {
        "success" => PendingEffectResolution::Success,
        "failed" => PendingEffectResolution::Failed,
        _ => PendingEffectResolution::Compensated,
    };
    let contract_lock = lock_mission_tx_contract(&layout.root, contract_path)?;
    let contract = load_mission_tx_contract_from_guard(&contract_lock)?;
    let policy = frankenterm_core::tx_idempotency::IdempotencyPolicy::default();
    let retry_after_minutes = policy.dedup_ttl_ms / 60_000;
    let mut store = contract_lock
        .open_idempotency_store(policy)
        .map_err(|err| {
            failed(
                "mission.tx.store_open_failed",
                format!("tx idempotency store open failed: {err}"),
            )
        })?;
    let now_ms = u64::try_from(mission_now_ms()).unwrap_or(0);
    let pending = begin_pending_reconciliation(
        &contract, &mut store, execution, step, resolution, evidence, now_ms,
    )
    .map_err(|err| match err {
        TxExecutionError::InvalidContract(message) => MissionCommandError {
            exit_code: MISSION_EXIT_INVALID_INPUT,
            error_code: "mission.tx.reconcile_invalid",
            message,
            hint: Some(
                "Run `ft tx show --include-contract` for the step IDs of this contract."
                    .to_string(),
            ),
        },
        other => failed("mission.tx.reconcile_failed", other.to_string()),
    })?;
    let execution_id = pending.execution_id().to_string();

    let storage_cx =
        frankenterm_core::cx::Cx::current().unwrap_or_else(frankenterm_core::cx::for_request);
    let storage = frankenterm_core::storage::StorageHandle::new_with_cx(
        &storage_cx,
        &layout.db_path.to_string_lossy(),
    )
    .await
    .map_err(|err| {
        failed(
            "mission.tx.reconcile_failed",
            format!("failed to open the approval database: {err}"),
        )
    })?;
    let approvals = frankenterm_core::approval::ApprovalStore::new(
        &storage,
        config.safety.approval.clone(),
        layout.root.to_string_lossy().to_string(),
    );

    let Some(code) = approval_code else {
        let issued = pending.issue_approval(&storage_cx, &approvals).await;
        storage.shutdown().await.ok();
        let request = issued.map_err(|err| {
            failed(
                "mission.tx.reconcile_failed",
                format!("failed to issue an approval code: {err}"),
            )
        })?;
        let data = serde_json::json!({
            "status": "approval_required",
            "step_id": step,
            "execution_id": execution_id,
            "outcome": outcome,
            "allow_once_code": request.allow_once_code,
            "expires_at": request.expires_at,
        });
        let plain_lines = vec![
            format!("Proof required to settle step {step} of {execution_id} as {outcome}."),
            "  Nothing has changed. To settle it, run the same command with the same evidence and:"
                .to_string(),
            format!("  --approval-code {}", request.allow_once_code),
        ];
        return Ok((data, plain_lines));
    };

    let proven = pending
        .prove_with_approval(&storage_cx, &approvals, code)
        .await;
    storage.shutdown().await.ok();
    let proof = proven.map_err(|err| MissionCommandError {
        exit_code: MISSION_EXIT_VALIDATION,
        error_code: "mission.tx.reconcile_not_proven",
        message: err.to_string(),
        hint: Some(
            "A code proves one claim, once: rerun without --approval-code for a new one."
                .to_string(),
        ),
    })?;
    let reconciled_by = std::env::var("USER").unwrap_or_else(|_| "operator".to_string());
    let receipt = store
        .reconcile_pending(pending, proof, &reconciled_by, now_ms)
        .map_err(|err| failed("mission.tx.reconcile_failed", err.to_string()))?;
    let mut plain_lines = vec![
        format!("Settled step {step} of {execution_id} as {outcome}. Nothing was dispatched."),
        format!("  Pending record: {}", receipt.pending_record_hash),
        format!("  Evidence digest: {}", receipt.evidence_digest),
        "  `ft tx run` and `ft tx rollback` now read this outcome.".to_string(),
    ];
    if outcome == "failed" {
        plain_lines.push(format!(
            "  `ft tx run` refuses a commit settled as failed until {retry_after_minutes} minutes after its dispatch."
        ));
    }
    let data = serde_json::json!({
        "status": "reconciled",
        "step_id": step,
        "execution_id": execution_id,
        "outcome": outcome,
        "receipt": receipt,
    });
    Ok((data, plain_lines))
}
