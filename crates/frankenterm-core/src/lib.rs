//! frankenterm-core: Core library for FrankenTerm
//!
//! This crate provides the core functionality for `ft`, a swarm-native terminal
//! platform for AI agent fleets.
//!
//! # Architecture
//!
//! ```text
//! Backend Adapters → Ingest Pipeline → Storage (SQLite/FTS5)
//!                    ↓
//!            Pattern Engine → Event Bus → Workflows
//!                                   ↓
//!                            Robot Mode / MCP
//! ```
//!
//! # Modules
//!
//! - `wezterm`: WezTerm CLI client wrapper
//! - `storage`: SQLite storage with FTS5 search
//! - `ingest`: Pane output capture and delta extraction
//! - `patterns`: Pattern detection engine
//! - `events`: Event bus for detections and signals
//! - `event_templates`: Human-readable event summary templates
//! - `explanations`: Reusable explanation templates for ft why and errors
//! - `redactor`: Secret redaction for read, export, and audit surfaces
//! - `suggestions`: Context-aware suggestion system for actionable errors
//! - `workflows`: Durable workflow execution
//! - `config`: Configuration management
//! - `cx`: Asupersync capability context adapters (feature-gated: `asupersync-runtime`)
//! - `environment`: Environment detection (WezTerm, shell, agents, system)
//! - `approval`: Allow-once approvals for RequireApproval decisions
//! - `policy`: Safety and rate limiting
//! - `wait`: Wait-for utilities (no fixed sleeps)
//! - `accounts`: Account management and selection policy
//! - `plan`: Action plan types for unified workflow representation
//! - `browser`: Browser automation scaffolding (feature-gated: `browser`)
//! - `sync`: Optional sync scaffolding (feature-gated: `sync`)
//! - `web`: Optional HTTP server scaffolding (feature-gated: `web`)
//! - `search`: 2-tier semantic search (embedding + lexical + fusion)
//!
//! # Safety
//!
//! This crate forbids unsafe code.

#![forbid(unsafe_code)]
#![recursion_limit = "256"]
#![feature(stmt_expr_attributes)]
#![allow(clippy::future_not_send)]
// windows_by_handle: volume_serial_number()/file_index() power the
// tx-contract-store filesystem-identity checks on Windows
// (tx_execution::std_object_identity). Still unstable on the pinned
// nightly; the workspace is nightly-only so the gate is safe, and the
// stable alternative (GetFileInformationByHandle) needs unsafe, which
// this crate forbids.
#![cfg_attr(windows, feature(windows_by_handle))]

/// Decode finite numeric fields even when Serde's tagged/untagged enum
/// buffering receives serde_json's arbitrary-precision number representation.
pub fn deserialize_finite_f64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<f64, D::Error> {
    let number = <serde_json::Number as serde::Deserialize>::deserialize(deserializer)?;
    number
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| serde::de::Error::custom("expected a finite f64"))
}

/// Decode an optional finite number through buffered Serde representations.
/// Fields using this helper must also use `serde(default)` for absent values.
pub(crate) fn deserialize_optional_finite_f64<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<f64>, D::Error> {
    let number = <Option<serde_json::Number> as serde::Deserialize>::deserialize(deserializer)?;
    number
        .map(|number| {
            number
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| serde::de::Error::custom("expected a finite f64"))
        })
        .transpose()
}

/// Explicit checked-CAS update shared by counters with fail-closed semantics.
///
/// The workspace now admits `AtomicU64::try_update`, but this helper retains
/// the already-proven compare-exchange loop so callers share one explicit
/// overflow and memory-ordering contract without churning a campaign hot path
/// solely because the compiler floor changed.
#[inline]
pub(crate) fn try_update_atomic_u64(
    counter: &std::sync::atomic::AtomicU64,
    set_order: std::sync::atomic::Ordering,
    fetch_order: std::sync::atomic::Ordering,
    mut update: impl FnMut(u64) -> Option<u64>,
) -> std::result::Result<u64, u64> {
    let mut current = counter.load(fetch_order);
    loop {
        let Some(next) = update(current) else {
            return Err(current);
        };
        match counter.compare_exchange_weak(current, next, set_order, fetch_order) {
            Ok(previous) => return Ok(previous),
            Err(observed) => current = observed,
        }
    }
}

/// Reserve one process-local `u64` identity without ever wrapping back into
/// an already-issued value. `u64::MAX` is retained as the exhausted sentinel.
#[must_use]
pub(crate) fn try_next_unique_atomic_u64(counter: &std::sync::atomic::AtomicU64) -> Option<u64> {
    use std::sync::atomic::Ordering;

    try_update_atomic_u64(counter, Ordering::AcqRel, Ordering::Acquire, |current| {
        current.checked_add(1)
    })
    .ok()
}

#[cfg(test)]
mod atomic_identity_tests {
    use super::try_next_unique_atomic_u64;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn unique_atomic_u64_uses_the_last_unreserved_identity_once() {
        let counter = AtomicU64::new(u64::MAX - 1);

        assert_eq!(try_next_unique_atomic_u64(&counter), Some(u64::MAX - 1));
        assert_eq!(counter.load(Ordering::Acquire), u64::MAX);
        assert_eq!(try_next_unique_atomic_u64(&counter), None);
        assert_eq!(counter.load(Ordering::Acquire), u64::MAX);
    }
}

pub mod a11y_tree;
pub mod accessibility_preferences;
pub mod accounts;
pub mod adaptive_fps;
pub mod adaptive_radix_tree;
// `atlas_stability` lives near the top of the alphabet so the
// `ft-mpc9b.1.1` foundation surface is easy to find next to
// `a11y_tree` / `color_management` / `ime_caret`.
pub mod aegis_backpressure;
pub mod aegis_diagnostics;
pub mod aegis_entropy_anomaly;
pub mod agent_config_templates;
pub mod agent_correlator;
#[cfg(feature = "agent-detection")]
pub mod agent_detection;
#[cfg(feature = "agent-mail")]
pub mod agent_mail_bridge;
pub mod agent_mail_outbox;
pub mod agent_pane_state;
pub mod agent_profiles;
pub mod agent_provider;
pub mod alerts;
pub mod api_schema;
pub mod approval;
pub mod approval_impact_simulator;
pub mod approval_impact_simulator_doctor;
pub mod attention_live;
pub mod attention_router;
// `atlas_bin_packing` extracted to `frankenterm-core-atlas-pack-types`
// (ft-kxopr second half) so the vendored `frankenterm/window/`
// crate can depend on it directly without inverting the layering.
// Re-exported here so existing `crate::atlas_bin_packing::*` and
// `frankenterm_core::atlas_bin_packing::*` paths keep resolving
// unchanged. Mirror of the x11_resize_coalesce extraction sibling
// shipped at the same time.
pub use frankenterm_core_atlas_pack_types as atlas_bin_packing;
pub mod atlas_doctor;
pub mod atlas_packing_telemetry;
pub mod atlas_stability;
pub mod atlas_staging_blit_plan;
pub mod atlas_tier_doctor;
pub mod atlas_tiered_swap;
pub mod audit_erasure_spec;
// ft-y0loj.2 / ft-mr35k: ars_* modules (15 total — ars_blast_radius,
// ars_compile, ars_drift, ars_evidence, ars_evolve, ars_explain,
// ars_federation, ars_fst, ars_generalize, ars_intercept, ars_replay,
// ars_secret_scan, ars_serialize, ars_symbolic_exec, ars_timeout) were
// extracted into the `frankenterm-core-ars` sub-crate. Consumers depend
// on that crate directly. No re-export here (the new sub-crate depends
// on frankenterm-core for `mdl_extraction` / `token_bucket` /
// `workflows::*` types — re-exporting would create a regular dep
// cycle). Tests in this crate's tests/ dir resolve via a dev-dep
// cycle, which Cargo allows.
pub mod asupersync_observability;
pub mod auto_tune;
// `backpressure` + `backpressure_severity` extracted to
// `frankenterm-core-resource-types` (ft-usvnt / ft-y0loj.3.1) so that
// `frankenterm-core-fleet` can read `BackpressureTier` without a `core → fleet`
// edge. Re-export here so existing `crate::backpressure::*` and
// `frankenterm_core::backpressure::*` paths keep resolving unchanged.
pub use frankenterm_core_resource_types::{
    backpressure, backpressure_severity, resource_admission,
};
// ft-yf2am / ft-y0loj.3.2: 5 leaf-clean telemetry primitives
// (context_snapshot, count_min_sketch, ewma, exp_histogram, hyperloglog)
// extracted to `frankenterm-core-telemetry-types`. Re-exported so existing
// `crate::ewma::*`, `crate::context_snapshot::*`, etc. paths keep resolving.
pub use frankenterm_core_telemetry_types::{
    context_snapshot, count_min_sketch, ewma, exp_histogram, hyperloglog,
};
pub mod backup;
pub mod bayesian_ledger;
#[cfg(feature = "subprocess-bridge")]
pub mod beads_bridge;
#[cfg(feature = "subprocess-bridge")]
pub mod beads_types;
pub mod bench_stats;
pub mod beta_feedback_loop;
pub mod bidi_correctness;
pub mod bimap;
pub mod binomial_heap;
pub mod block_mode_terminal;
pub mod blocker_radar;
pub mod bloom_filter;
pub mod bocpd;
pub mod bounded_edit_distance;
pub mod bsu_publish_router;
pub mod bsu_watchdog_driver;
pub mod build_coord;
pub mod byte_compression;
// `canary_rehearsal` extracted to `frankenterm-core-audit-types`
// (ft-mq7fl / ft-8nqx0 Phase 3). Leaf-clean per the boundary scan.
pub use frankenterm_core_audit_types::canary_rehearsal;
#[cfg(feature = "subprocess-bridge")]
pub mod canary_rollout_controller;
pub mod cancellation;
pub mod cancellation_safe_channel;
pub mod capability_passport;
pub mod capability_passport_doctor;
pub mod capability_passport_durable_store;
pub mod capability_passport_store;
pub mod capability_preflight;
pub mod capability_probe;
pub mod capacity_governor;
pub mod capture_authority;
#[cfg(feature = "session-resume")]
pub mod casr_types;
pub mod cass;
pub mod causal_dag;
pub mod causal_graph_console;
pub mod caut;
pub mod cell_consistency_crc;
pub mod chaos;
pub mod chaos_scale_harness;
mod checkpoint_witness;
pub mod circuit_breaker;
pub mod cleanup;
pub mod clock_anomaly;
#[cfg(feature = "subprocess-bridge")]
pub mod code_scanner;
pub mod codel_queue;
pub mod cold_tier_pipeline;
pub mod cold_tier_pipeline_driver;
pub mod color_management;
pub mod command_guard;
pub mod command_transport;
pub mod compact_bitset;
pub mod competitor_delta;
pub mod completion_token;
pub mod concurrent_map;
pub mod config;
pub mod config_profiles;
pub mod conformal;
pub mod connector_bundles;
pub mod connector_credential_broker;
pub mod connector_data_classification;
pub mod connector_event_model;
pub mod connector_governor;
pub mod connector_host_runtime;
pub mod connector_inbound_bridge;
pub mod connector_lifecycle;
pub mod connector_mesh;
pub mod connector_outbound_bridge;
pub mod connector_registry;
pub mod connector_reliability;
pub mod connector_sdk;
pub mod connector_testbed;
pub mod consistent_hash;
pub mod content_dedup;
pub mod context_budget;
pub mod context_horizon;
// `context_snapshot` extracted to `frankenterm-core-telemetry-types` (ft-yf2am / ft-y0loj.3.2).
pub mod continuous_backpressure;
pub mod cooldown_tracker;
pub mod cost_tracker;
// `count_min_sketch` extracted to `frankenterm-core-telemetry-types`.
pub mod cpu_pressure;
pub mod crash;
pub mod crash_persistence_gate;
pub mod crc32_table;
pub mod crdt;
pub mod cross_crate_integration;
pub mod cross_pane_correlation;
pub mod cuckoo_filter;
// `cutover_evidence` extracted to `frankenterm-core-audit-types`
// (ft-mq7fl / ft-8nqx0 Phase 3). Leaf-clean per the boundary scan.
pub use frankenterm_core_audit_types::cutover_evidence;
pub mod cutover_playbook;
pub mod cx;
pub mod dancing_links;
pub mod dashboard;
pub mod dataflow;
pub mod dec_2026_presentation_hold;
pub mod deferred_proof_replay;
pub mod degradation;
pub mod degraded_mode;
pub mod demo_scenarios;
pub mod dependency_eradication;
pub mod desktop_notify;
pub mod diagnostic;
pub mod diagnostic_redaction;
pub mod diagram_render;
pub mod differential_snapshot;
pub mod dirty_line_telemetry;
pub mod disaster_recovery_drills;
pub mod disjoint_intervals;
#[cfg(feature = "disk-pressure")]
pub mod disk_ballast;
#[cfg(feature = "disk-pressure")]
pub mod disk_guard;
#[cfg(feature = "disk-pressure")]
pub mod disk_pressure;
#[cfg(feature = "disk-pressure")]
pub mod disk_scoring;
pub mod display_pipeline;
pub mod display_pipeline_ci_matrix;
pub mod display_platform_probe;
pub mod docs_gen;
pub mod drift;
pub mod dry_run;
pub mod dual_run_shadow_comparator;
pub mod durable_state;
pub mod edit_distance;
pub mod elastic_buffer_gpu_telemetry;
pub mod email_notify;
pub mod entropy_accounting;
pub mod entropy_scheduler;
pub mod environment;
pub mod error;
pub mod error_clustering;
// `error_codes` extracted to `frankenterm-core-error-types` (ft-g6sa8 / ft-t2d70.1).
// Re-export so `crate::error_codes::*` and `frankenterm_core::error_codes::*` paths
// keep resolving unchanged. Leaf-clean: zero `crate::*` deps.
pub use frankenterm_core_error_types::error_codes;
pub mod event_id;
pub mod event_stream;
pub mod event_templates;
pub mod events;
pub mod events_dedup_cuckoo;
// `ewma` extracted to `frankenterm-core-telemetry-types`.
// `exp_histogram` extracted to `frankenterm-core-telemetry-types`.
pub mod explainability_console;
pub mod explanations;
pub mod export;
pub mod extensions;
#[cfg(any(unix, windows))]
pub mod fd_budget;
pub mod fenwick_tree;
pub mod fibonacci_heap;
pub mod floating_panes;
pub mod frame_budget_a11y_gate;
pub mod frame_budget_signal_coupling;
// ft-y0loj.3: PARTIAL extraction. `fleet_dashboard` (the only fleet
// module with zero in-tree importers) moved to the new
// `frankenterm-core-fleet` sub-crate. The other three (`fleet_launcher`,
// `fleet_memory_controller`, `fleet_scrollback_coordinator`) stay in
// frankenterm-core because six production importers (runtime,
// unified_telemetry, tx_execution, mission_agent_mail,
// chaos_scale_harness, ntm_decommission) consume their types
// substantively, and the new sub-crate's reverse dep on backpressure /
// memory_budget / memory_pressure / etc. would create a cargo cycle if
// core depended back on it. Full extraction blocks on
// frankenterm-core-memory landing first (filed as ft-usvnt under
// ft-y0loj parent).
pub mod fleet_launcher;
pub mod fleet_memory_controller;
pub mod fleet_mutation;
pub mod fleet_scrollback_coordinator;
pub mod font_features;
pub mod forbidden_dep_guards;
pub mod governor_advisory;
// `forensic_export` extracted to `frankenterm-core-audit-types` (ft-rqu5e /
// ft-8nqx0 Phase 1). Leaf-clean per the boundary scan (zero `crate::*` deps,
// only `std` + `serde`). Re-exported so `crate::forensic_export::*` and
// `frankenterm_core::forensic_export::*` paths continue to resolve unchanged.
pub use frankenterm_core_audit_types::forensic_export;
// `proof_lane` extracted to `frankenterm-core-audit-types` (ft-tn6cw.3).
// Leaf-clean proof attempt DTOs and operator report summaries.
pub use frankenterm_core_audit_types::proof_doctor;
pub use frankenterm_core_audit_types::proof_handoff;
pub use frankenterm_core_audit_types::proof_lane;
pub mod gc;
pub mod gpu_pipeline_cache;
pub mod gpu_regression_fuzz_report;
pub mod graph_scoring;
pub mod grid_reflow;
pub mod handoff_capsule;
pub mod handoff_capsule_encryption;
pub mod handoff_capsule_inspect;
pub mod hardware_profile;
pub mod headless_mux_server;
// `hyperloglog` extracted to `frankenterm-core-telemetry-types`.
pub mod hot_path_metrics;
pub mod identity_graph;
pub mod ime_caret;
pub mod incident_autopsy;
pub mod incident_bundle;
pub mod ingest;
pub mod input_latency;
pub mod input_priority;
pub mod input_reserve;
pub mod interactive_pressure;
pub mod instanced_cell;
pub mod interval_tree;
pub mod intervention_console;
#[cfg(any(unix, windows))]
pub mod ipc;
pub mod iterm2_osc1337;
pub mod iterm2_osc_1337;
pub mod kalman_watchdog;
pub mod kd_tree;
pub mod kitty_graphics;
pub mod kitty_graphics_alt_text;
pub mod kitty_graphics_compositor;
pub mod kitty_graphics_session_telemetry;
pub mod kitty_image_decode_pipeline;
pub mod kitty_keyboard;
pub mod large_swarm_replay;
pub mod latency_envelope;
pub mod latency_model;
pub mod latency_stages;
pub mod learn;
pub mod lfu_cache;
pub mod limit_forecast;
pub mod live_resize;
pub mod lock;
pub mod lock_orchestration;
pub mod logging;
pub mod lru_cache;
pub mod macos_backend_select;
pub mod manifest_dep_eradication;
#[cfg(feature = "mcp")]
pub mod mcp;
#[cfg(feature = "mcp-client")]
pub mod mcp_client;
#[cfg(feature = "mcp")]
pub mod mcp_error;
#[cfg(any(feature = "mcp", feature = "mcp-client"))]
#[doc(hidden)]
pub mod mcp_framework;
// `mdl_extraction` extracted to `frankenterm-core-audit-types`
// (ft-nsoxc / ft-8nqx0 Phase 5). Leaf-clean. Re-exported so
// `crate::mdl_extraction::*` and `frankenterm_core::mdl_extraction::*`
// paths continue resolving for non-ARS consumers (workflows,
// proptests, etc.).
pub use frankenterm_core_audit_types::mdl_extraction;
pub mod memory_budget;
pub mod memory_pressure;
pub mod merkle_tree;
#[cfg(feature = "metrics")]
pub mod metrics;
pub mod migration_artifact_contracts;
pub mod misra_gries_top_k;
// `migration_rehearsal` extracted to `frankenterm-core-audit-types`
// (ft-mq7fl / ft-8nqx0 Phase 3). Leaf-clean per the boundary scan.
pub use frankenterm_core_audit_types::migration_rehearsal;
#[cfg(feature = "subprocess-bridge")]
pub mod mission_agent_mail;
#[cfg(feature = "subprocess-bridge")]
pub mod mission_dispatch;
#[cfg(feature = "subprocess-bridge")]
pub mod mission_events;
pub mod mission_load_shed_planner;
#[cfg(feature = "subprocess-bridge")]
pub mod mission_loop;
pub mod mission_objective_plan;
pub mod mission_twin_replay;
pub mod mission_twin_snapshot;
pub mod mux_client;
pub mod mux_delivery;
pub mod mux_recovery_image;
pub mod namespace_isolation;
pub mod network_calculus_bound;
// `NetworkObserver` delegates child lifecycle and bounded capture to the
// canonical subprocess bridge, so the public module follows that feature.
#[cfg(feature = "subprocess-bridge")]
pub mod network_observer;
pub mod network_reliability;
pub mod notifications;
pub mod ntm_decommission;
pub mod ntm_importer;
pub mod ntm_parity;
pub mod onboarding_stress_capsule;
pub mod onboarding_stress_capsule_doctor;
pub mod operating_envelope;
pub mod operator_runbooks;
pub mod orphan_reaper;
pub mod osc_2x_cluster;
pub mod osc_protocol_integration;
pub mod osc_protocol_omnibus;
pub mod outcome;
pub mod output;
pub mod output_compression;
pub mod p_squared_quantile;
pub mod pairing_heap;
pub mod pane_capability_resolution;
pub mod verified_pane_state;
pub mod pane_groups;
pub mod pane_lifecycle;
pub mod pane_tiers;
pub mod pane_typestate;
pub mod pareto_frontier_planner;
pub mod pareto_frontier_planner_doctor;
pub mod passive_watch_invariant;
pub mod pattern_trigger;
pub mod patterns;
pub mod per_row_quad_cache_telemetry;
pub mod persistent_ds;
pub mod persistent_rope_grid;
pub mod phi_accrual_failure_detector;
pub mod plan;
#[cfg(feature = "subprocess-bridge")]
pub mod planner_features;
pub mod plugin_capabilities;
pub mod policy;
pub mod prompt_drift_canary;
// `policy_audit_chain`, `policy_compliance`, `policy_metrics`, `policy_quarantine`
// extracted to `frankenterm-core-policy-types` (ft-0pykm / ft-t2d70.3). All four
// are leaf-clean (zero `crate::*` deps). Re-export so existing
// `crate::policy_*::*` and `frankenterm_core::policy_*::*` paths keep resolving.
// `policy_decision_log`, `policy_diagnostics`, `policy_dsl` stay in core
// (cross-cluster deps to runtime + connector telemetry).
pub use frankenterm_core_policy_types::{
    policy_audit_chain, policy_compliance, policy_metrics, policy_quarantine,
};
pub mod policy_decision_log;
pub mod policy_diagnostics;
pub mod policy_dsl;
pub mod policy_kill_switch_state;
pub mod pool;
pub mod priority;
pub mod process_tree;
pub mod process_triage;
pub mod proof_intent;
pub mod proof_quality;
pub mod protocol_recovery;
pub mod quantile_sketch;
pub mod query_contract;
pub mod r_tree;
pub mod rate_distortion;
pub mod rate_limit_tracker;
pub mod rch_admission;
pub mod rch_admission_surface;
pub mod recorder_audit;
pub mod recorder_export;
pub mod recorder_invariants;
pub mod recorder_migration;
pub mod recorder_query;
pub mod recorder_replay;
pub mod recorder_retention;
pub mod recorder_storage;
pub mod recording;
pub mod redact_backfill;
pub mod redactor;
pub mod redactor_coverage_matrix;
pub mod redraw_predicate_telemetry;
pub mod reduce_motion_probe;
pub mod rehearsal_score;
pub mod release_readiness_gates;
pub mod resource_pressure_chaos;
pub mod resource_pressure_chaos_runner;
pub mod resource_pressure_clock_timer_chaos;
pub mod resource_pressure_storage_io_search_chaos;
// ft-y0loj.4 / ft-j1qjt: replay extraction ATTEMPTED but REVERTED — the
// replay cluster is not a tier-1 leaf. policy.rs / runtime.rs /
// workflows/runner.rs / workflows/mod.rs hold ~16 inline references to
// `crate::replay_capture::{SharedCaptureAdapter, DecisionEvent,
// DecisionType, CollectingCaptureSink, CaptureAdapter, CaptureConfig}`
// and recorder_replay.rs holds 1 ref to
// `crate::replay_fixture_harvest::FtreplayArtifact`. Extracting replay
// into its own crate creates a regular dep cycle (core needs the capture
// types; replay needs core for event_id/policy/etc.). Filed as
// follow-up: extract `replay_capture` types (and FtreplayArtifact) into
// a smaller shared leaf crate first, similar to the
// frankenterm-core-resource-types pattern (ft-usvnt). See
// docs/proposals/ft-j1qjt-replay-tier1-blocker.md for the audit.
// ft-j1qjt.2: 24 of 28 replay_* modules extracted to
// `frankenterm-core-replay`. Only the 3 bridge modules with non-replay
// core importers stay here:
//   - `replay`                 (Recording type, used by recording.rs:1490)
//   - `replay_capture`         (used by policy/runtime/workflows; needs
//                               event_id / ingest / recording leafified
//                               first — filed as ft-j1qjt.2.x)
//   - `replay_fixture_harvest` (used by recorder_replay.rs; same blocker)
// Plus the two already in `frankenterm-core-replay-types`:
//   - `replay_decision_graph`  (ft-j1qjt.1)
//   - `recorder_metadata`      (ft-j1qjt.3 — referenced as a `recording.rs` re-export)
//
// Tests in `crates/frankenterm-core/tests/proptest_replay*.rs` resolve
// the moved modules via a dev-dep cycle to `frankenterm-core-replay`,
// which Cargo allows.
pub mod render_quality;
pub mod replay;
pub mod replay_capture;
pub use frankenterm_core_replay_types::replay_decision_graph;
pub mod render_audit_driver;
pub mod render_call_graph_audit;
pub mod render_call_graph_populator;
pub mod render_snapshot_audit;
pub mod render_snapshot_guard;
pub mod render_snapshot_jsonl;
pub mod replay_fixture_harvest;
pub mod reports;
#[cfg(test)]
mod repro_dedup_bug;
pub mod reservoir_sampler;
pub mod resize_crash_forensics;
pub mod resize_invariants;
pub mod resize_memory_controls;
pub mod resize_scheduler;
pub mod restart_scheduler;
pub mod restore_layout;
pub mod restore_process;
pub mod restore_scrollback;
pub mod retry;
pub mod ring_buffer;
pub mod robot_api_contracts;
pub mod robot_checkpoint_state_machine;
pub mod robot_connector_handler;
pub mod robot_context_state_machine;
pub mod robot_dom;
#[cfg(feature = "vc-export")]
pub mod robot_envelope;
pub mod robot_family_contract;
pub mod robot_fleet_state_machine;
pub mod robot_idempotency;
pub mod robot_ntm_differential;
pub mod robot_ntm_surface;
pub mod robot_profile_apply_rpc;
pub mod robot_profile_handler;
pub mod robot_profile_state_machine;
pub mod robot_sdk_contracts;
pub mod robot_types;
pub mod robot_work_state_machine;
pub mod rollout_strategy;
pub mod rope;
pub mod rope_triple_buffer_composition;
pub mod rulesets;
pub mod runbook_compiler;
pub mod runtime;
pub mod runtime_async;
pub mod runtime_async_surface_guard;
pub mod runtime_diagnostics_ux;
pub mod runtime_health;
pub mod runtime_performance_contract;
pub mod runtime_proof;
pub mod runtime_slo_gates;
pub mod runtime_telemetry;
pub mod safe_channel;
pub mod scope_tree;
pub mod scope_watchdog;
pub mod screen_state;
pub mod scrollback_cold_tier;
pub mod scrollback_cold_tier_pipeline;
pub mod scrollback_eviction;
pub mod scrollback_mmap_format;
pub mod scrollback_mmap_recovery;
pub mod scrollback_mmap_writer;
pub mod scrollback_tiers;
pub mod search;
#[cfg(feature = "frankensearch")]
pub mod search_bridge;
pub mod search_explain;
pub mod search_prefetch_advisor;
pub mod secrets;
pub mod segment_tree;
pub mod self_stabilize;
pub mod semantic_anomaly;
pub mod semantic_anomaly_watchdog;
pub mod semantic_quality;
pub mod semantic_shock_response;
pub mod sequence_model;
pub mod session_correlation;
pub mod session_dna;
pub mod session_pane_state;
pub mod session_profiles;
pub mod session_restore;
#[cfg(feature = "session-resume")]
pub mod session_resume;
#[cfg(feature = "session-resume")]
pub mod session_resume_with_handoff;
pub mod session_retention;
#[cfg(feature = "redis-session")]
pub mod session_store;
pub mod session_topology;
pub mod session_workflow_explorer;
pub mod setup;
pub mod shadow_experiment_harness;
#[cfg(feature = "subprocess-bridge")]
pub mod shadow_mode_evaluator;
pub mod sharded_counter;
pub mod sharding;
pub mod shortest_path;
pub mod simd_scan;
pub mod skip_list;
pub mod sliding_window;
pub mod slo_conformance;
pub mod smart_selection;
pub mod smart_selection_a11y_recorder;
pub mod smart_selection_patterns;
pub mod snap_back_fuzz;
pub mod snapshot_divergence;
pub mod snapshot_engine;
pub mod snapshot_publication;
pub mod snapshot_repair;
pub mod snapshot_representation;
pub mod soak_confidence_gate;
pub mod sparse_table;
pub mod sparse_texture_atlas;
pub mod spectral;
pub mod splay_tree;
pub mod spsc_ring_buffer;
pub mod status_bar;
pub mod steer_plan;
pub mod steer_receipt_store;
pub mod steer_run;
pub mod steering;
pub mod storage;
pub mod storage_backend_cells;
pub mod submit_idempotency_store;
pub mod verified_submit;
// br-ft-kcdqp: stub StorageBackend implementation under the
// `frankensqlite-backend` feature. Compile-time scaffold awaiting the
// one-runtime dependency-cohort and transaction-ownership prerequisites;
// upstream release readiness is tracked by
// scripts/check_frankensqlite_readiness.py.
#[cfg(feature = "frankensqlite-backend")]
pub mod storage_backend_frankensqlite_stub;
#[cfg(feature = "frankensqlite-recorder")]
pub mod recorder_storage_frankensqlite;
pub mod storage_backend_trait;
// br-ft-l1jgo substrate-pass: typed row-mapper helpers over
// storage_backend_trait's string-column substrate (ft-qgj81). The
// wired-pass call-site migration in storage.rs imports from here
// per-cluster as it migrates query patterns onto the trait.
pub mod storage_backend_row_helpers;
// br-ft-s03ox substrate-pass: backend-to-backend .db converter
// over the StorageBackend trait. CLI `ft storage convert` is
// wired-pass.
pub mod storage_backend_converter;
// br-ft-l1jgo slice 2: convenience helpers (count_table /
// table_exists / pragma_value / max_column / list_user_tables /
// execute_typed) over the StorageBackend trait that storage.rs's
// wired-pass call-site migration imports per-cluster.
pub mod storage_backend_helpers;
pub mod storage_cardinality_sketch;
pub mod storage_pane_id_set;
pub mod storage_range_filter;
pub mod storage_targets;
pub mod storage_telemetry;
pub mod storage_workload_advisor;
pub mod storage_workload_advisor_doctor;
pub mod storage_workload_trend;
pub mod stream_hash;
pub mod subpixel_positioning;
#[cfg(feature = "subprocess-bridge")]
pub mod subprocess_bridge;
pub mod suffix_array;
pub mod suggestions;
pub mod survival;
pub mod swarm_command_center;
pub mod swarm_failure_conformance;
pub mod swarm_pipeline;
pub mod swarm_scheduler;
pub mod swarm_tail_risk_conformal;
pub mod swarm_work_queue;
mod system_symlinks;
pub mod tailer;
// ft-y0loj.1: tantivy_* + recorder_lexical_* modules extracted into the
// `frankenterm-core-tantivy` sub-crate. The `recorder-lexical` feature
// gate that used to live here is now encoded by crate membership —
// consumers that need lexical search depend on the new sub-crate
// directly. No re-export here (would create a cargo cycle since the
// new sub-crate depends on frankenterm-core for `recorder_storage` /
// `recording` types).
pub mod telemetry;
pub mod test_artifacts;
pub mod time_series;
// `token_bucket` extracted to `frankenterm-core-audit-types`
// (ft-nsoxc / ft-8nqx0 Phase 5). Leaf-clean. Re-exported so
// `crate::token_bucket::*` paths continue resolving for non-ARS
// consumers.
pub use frankenterm_core_audit_types::token_bucket;
pub mod test_fixtures;
pub mod tmux_control_protocol;
pub mod topological_sort;
pub mod topology_orchestration;
// `traceability_verification` extracted to `frankenterm-core-audit-types`
// (ft-rqu5e / ft-8nqx0 Phase 1). Leaf-clean per the boundary scan.
// Re-exported so `crate::traceability_verification::*` and
// `frankenterm_core::traceability_verification::*` paths continue to resolve.
pub use frankenterm_core_audit_types::traceability_verification;
// Product personas, exact fleet qualification points, field journeys, and
// fail-closed support/evidence verdict validation live with the other
// portable audit contracts.
pub use frankenterm_core_audit_types::product_journey_catalog;
// Contract-only native resize/zoom scenario vocabulary and semantic validator.
pub use frankenterm_core_audit_types::renderer_scenario_catalog;
// Content-free, fail-closed K0-K13 / R0-R25 interaction trace contract.
pub use frankenterm_core_audit_types::interaction_trace_v2;
pub mod trauma_guard;
pub mod treap;
pub mod trie;
pub mod triple_buffer;
pub mod triple_buffer_config_reload;
pub mod triple_buffer_fleet_health;
pub mod triple_buffer_watchdog;
pub mod tui_parity_oracle;
// `tuning_config` extracted to `frankenterm-core-config-types` (ft-otfxs / ft-t2d70.2).
// Re-export so `crate::tuning_config::*` and `frankenterm_core::tuning_config::*` paths
// keep resolving unchanged. Leaf-clean: zero `crate::*` deps.
pub use frankenterm_core_config_types::tuning_config;
pub mod tx_execution;
pub mod tx_idempotency;
pub mod tx_killswitch_model;
pub mod tx_observability;
pub mod tx_plan_compiler;
pub mod ucb1_bandit;
pub mod undo;
pub mod unified_telemetry;
pub mod union_find;
pub mod user_preferences;
pub mod utf8_chunked;
pub mod ux_scenario_validation;
pub mod van_emde_boas;
#[cfg(feature = "vc-export")]
pub mod vc_export;
pub mod viewport_reflow_planner;
pub mod virtual_pane;
pub mod voi;
pub mod vrr_negotiation;
pub mod wait;
pub mod wal_engine;
pub mod watchdog;
pub mod watchdoged_triple_buffer;
pub mod watcher_client;
pub mod wavelet_tree;
pub mod wayland_compositor_matrix;
pub mod wayland_direct_scanout;
pub mod wayland_frame_pacing;
pub mod webhook;
pub mod wezterm;
pub mod work_stealing_deque;
pub mod workflows;
// br-ft-kxopr: x11_resize_coalesce extracted to leaf sub-crate
// `frankenterm-core-x11-resize-types`. Re-exported so existing
// `frankenterm_core::x11_resize_coalesce::*` paths keep resolving.
pub use frankenterm_core_x11_resize_types as x11_resize_coalesce;
pub mod xor_filter;

#[cfg(feature = "vendored")]
pub mod vendored;
pub mod vendored_async_contracts;
#[cfg(feature = "vendored")]
pub mod vendored_migration_map;

#[cfg(feature = "vendored")]
pub mod wezterm_native;

#[cfg(feature = "native-wezterm")]
pub mod native_events;

#[cfg(feature = "browser")]
pub mod browser;

// ft-y0loj.1: recorder_lexical_* modules moved to frankenterm-core-tantivy
// (they live with the rest of the lexical-search cluster).

// tui and ftui are mutually exclusive feature flags (unless `rollout` is active).
// The legacy `tui` feature uses ratatui/crossterm; the new `ftui` feature uses FrankenTUI.
// Both compile the `tui` module but with different rendering backends.
// The `rollout` feature compiles both backends and enables runtime selection via
// the FT_TUI_BACKEND environment variable (see docs/ftui-rollout-strategy.md).
// `tui-oracle` is additive test coverage and can compile beside default `ftui`.
// See docs/adr/0004-phased-rollout-and-rollback.md for migration details.
#[cfg(all(
    feature = "tui",
    feature = "ftui",
    not(feature = "tui-oracle"),
    not(feature = "rollout")
))]
compile_error!(
    "Features `tui` and `ftui` are mutually exclusive. \
     Use `--features tui` for the legacy ratatui backend or \
     Use `--features ftui` for the FrankenTUI backend, not both. \
     Use `--features rollout` for runtime backend selection during migration."
);

#[cfg(any(feature = "tui", feature = "ftui"))]
pub mod tui;

#[cfg(feature = "web")]
pub mod web;
#[cfg(feature = "web")]
pub mod web_framework;

pub mod ui_query;

pub mod distributed;
pub mod simulation;
pub mod wire_dedup_model;
pub mod wire_protocol;

#[cfg(feature = "sync")]
pub mod sync;

pub mod sync_output_buffer_orchestrator;
pub mod sync_output_buffer_ring;
pub mod sync_output_override_dispatcher;
pub mod sync_output_telemetry_bridge;
pub mod sync_output_watchdog;

pub use error::{Error, Result, StorageError};

/// Library version
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_set() {
        assert_ne!(VERSION, "");
    }
}
