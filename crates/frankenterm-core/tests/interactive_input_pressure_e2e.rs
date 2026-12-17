//! Live E2E verification for GH #173 (ft-3agml / ft-1memj.25):
//! interactive input reserve scheduling, PAC-Bayesian adaptive backpressure
//! with conservative fixed fallback and off switch, explicit lossy observation
//! gaps, stall retention, and live vs proxy presentation-path latency tracking.

use std::collections::BTreeSet;
use std::sync::Arc;

use frankenterm_core::input_latency::{
    InputLatencyClockDomainId, InputLatencyCollector, InputLatencyEvidenceClass,
    InputLatencyMeasurement, InputLatencyProducerId, InputLatencyStage, InputLatencyTimestamp,
    generate_report,
};
use frankenterm_core::input_reserve::WorkItemClass;
use frankenterm_core::interactive_pressure::{
    BackpressureControlMode, InteractivePressureConfig, InteractivePressureCoordinator,
    LivePresentationTracer, UnmeasuredStageReason, summarize_proxy_latency_collector,
};
use frankenterm_core::patterns::PatternEngine;
use frankenterm_core::runtime::{ObservationRuntime, RuntimeConfig};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder, RwLock};
use frankenterm_core::storage::StorageHandle;
use tempfile::TempDir;

#[derive(Debug)]
struct WorkloadOutcome {
    input_seqs: Vec<u64>,
    input_completion_frames: Vec<u64>,
    last_input_frame: u64,
    background_during_burst: usize,
    background_after_drain: usize,
    max_deferred_seen: usize,
    gaps_emitted: usize,
    shed_markers: usize,
    stalls_retained: usize,
    adaptive_observations: usize,
}

fn run_overload_workload(mode: BackpressureControlMode) -> WorkloadOutcome {
    let mut cfg = InteractivePressureConfig {
        mode,
        frame_budget_units: 40,
        frame_cadence_budget_us: 16_667,
        fixed_interactive_fraction: 0.65,
        fixed_background_max_units: 20,
        max_deferred_background_items: 12,
        min_background_progress_units: 10,
        ..InteractivePressureConfig::default()
    };
    cfg.input_reserve.s3fifo.total_capacity = 24;
    let mut coord = InteractivePressureCoordinator::new(cfg);

    let mut input_seqs = Vec::new();
    let mut input_completion_frames = Vec::new();
    let mut max_deferred_seen = 0usize;
    let mut bg_seq = 0u64;
    let mut background_during_burst = 0usize;
    let mut total_background = 0usize;

    // Phase 1 (frames 0..8): Heavy background flood submitted BEFORE interactive inputs
    // so unreserved FIFO (`Disabled`) delays interactive inputs behind the flood,
    // whereas reserved modes (`AdaptivePacBayes` / `FixedFallback`) protect inputs!
    for frame in 0..8u64 {
        let now_ms = 10_000 + frame * 16;
        for _ in 0..10 {
            let class = if bg_seq % 3 == 0 {
                WorkItemClass::ColdScrollback
            } else {
                WorkItemClass::BackgroundCapture
            };
            coord.submit_deferrable(99, bg_seq, class, 10, now_ms);
            bg_seq += 1;
        }
        // Submit 2 interactive inputs per frame during frames 0..6 (12 total).
        if frame < 6 {
            for k in 0..2u64 {
                let seq_hint = frame * 2 + k;
                coord.accept_input(1, vec![b'a' + (seq_hint as u8)], 5, now_ms, seq_hint + 1);
            }
        }
        // Inject 3 deterministic stalls (frames 2, 4, 6 > 16_667 us).
        let frame_dur_us = if frame % 2 == 0 && frame > 0 {
            24_000
        } else {
            9_000
        };
        let dec = coord.schedule_frame(1, now_ms, Some(frame_dur_us), None);
        max_deferred_seen = max_deferred_seen.max(dec.deferred_count);
        for inp in dec.scheduled_inputs {
            input_seqs.push(inp.seq);
            input_completion_frames.push(dec.frame_index);
        }
        let bg_now = dec
            .scheduled_deferrable
            .iter()
            .filter(|d| !d.class.is_interactive())
            .count();
        background_during_burst += bg_now;
        total_background += bg_now;
    }

    // Phase 2 (frames 8..32): Burst subsides -> verify all remaining inputs finish
    // and deferred background work makes eventual progress!
    for frame in 8..32u64 {
        let now_ms = 10_000 + frame * 16;
        // Inject 1 more stall at frame 10 to verify stalls remain tracked across phases.
        let frame_dur_us = if frame == 10 { 22_000 } else { 6_000 };
        let dec = coord.schedule_frame(1, now_ms, Some(frame_dur_us), None);
        max_deferred_seen = max_deferred_seen.max(dec.deferred_count);
        for inp in dec.scheduled_inputs {
            input_seqs.push(inp.seq);
            input_completion_frames.push(dec.frame_index);
        }
        total_background += dec
            .scheduled_deferrable
            .iter()
            .filter(|d| !d.class.is_interactive())
            .count();
    }

    let snap = coord.snapshot();
    WorkloadOutcome {
        last_input_frame: *input_completion_frames.last().unwrap_or(&u64::MAX),
        input_seqs,
        input_completion_frames,
        background_during_burst,
        background_after_drain: total_background,
        max_deferred_seen,
        gaps_emitted: snap.total_gaps_emitted,
        shed_markers: snap.total_shed_markers,
        stalls_retained: snap.total_stalls_retained,
        adaptive_observations: snap.adaptive_observations,
    }
}

#[test]
fn acceptance_2_overload_reserve_changes_scheduling_emits_gaps_keeps_stalls_and_drains_background()
{
    let adaptive = run_overload_workload(BackpressureControlMode::AdaptivePacBayes);
    let fixed = run_overload_workload(BackpressureControlMode::FixedFallback);
    let disabled = run_overload_workload(BackpressureControlMode::Disabled);

    let expected_seqs: Vec<u64> = (0..12).collect();

    // 1. Lossless, strictly ordered interactive inputs across every mode.
    assert_eq!(adaptive.input_seqs, expected_seqs);
    assert_eq!(fixed.input_seqs, expected_seqs);
    assert_eq!(disabled.input_seqs, expected_seqs);

    // 2. Bounded interactive reserve genuinely changes scheduling under overload:
    //    both AdaptivePacBayes and FixedFallback complete all 12 inputs strictly
    //    sooner than unreserved Disabled FIFO (which gets stuck behind background flood).
    assert!(
        adaptive.last_input_frame < disabled.last_input_frame,
        "adaptive reserve ({}) must complete interactive inputs earlier than disabled FIFO ({})",
        adaptive.last_input_frame,
        disabled.last_input_frame
    );
    assert!(
        fixed.last_input_frame < disabled.last_input_frame,
        "fixed reserve ({}) must complete interactive inputs earlier than disabled FIFO ({})",
        fixed.last_input_frame,
        disabled.last_input_frame
    );
    assert!(
        adaptive.input_completion_frames[0] < disabled.input_completion_frames[0],
        "first interactive input must bypass queued background flood under reserve"
    );

    // 3. Explicit gaps, shed markers, deferred items, and eventual background progress.
    assert!(
        adaptive.gaps_emitted > 0 && adaptive.shed_markers > 0,
        "overload must emit explicit ObservationGapMarker and ShedMarker records: {adaptive:?}"
    );
    assert!(
        adaptive.max_deferred_seen > 0,
        "overload must defer excess background work rather than dropping silently"
    );
    assert!(
        adaptive.background_after_drain > adaptive.background_during_burst,
        "deferred background work must make eventual progress after burst subsides: {adaptive:?}"
    );
    assert!(
        fixed.background_after_drain > fixed.background_during_burst,
        "fixed fallback must also make eventual background progress: {fixed:?}"
    );

    // 4. All 4 injected stalls are preserved verbatim in every mode (zero dropped stalls).
    assert_eq!(adaptive.stalls_retained, 4);
    assert_eq!(fixed.stalls_retained, 4);
    assert_eq!(disabled.stalls_retained, 4);

    // 5. Adaptive mode actually updates PAC-Bayes; fixed & disabled perform zero adaptive updates.
    assert_eq!(adaptive.adaptive_observations, 32);
    assert_eq!(fixed.adaptive_observations, 0);
    assert_eq!(disabled.adaptive_observations, 0);
}

#[test]
fn acceptance_3_missing_marker_clock_change_proxy_label_disabled_control_and_unavailable_telemetry()
{
    // 3a. Omitted presentation marker (`GpuPresent`) reports unmeasured stage explicitly
    //     while still reporting genuinely measured earlier stages and withholding total_p50_us.
    let mut tracer = LivePresentationTracer::new(7, 1);
    let t_missing = tracer.begin_input();
    tracer.mark_stage(t_missing, InputLatencyStage::PtyWrite);
    tracer.mark_stage(t_missing, InputLatencyStage::PtyRead);
    tracer.mark_stage(t_missing, InputLatencyStage::TermUpdate);
    tracer.mark_stage(t_missing, InputLatencyStage::RenderSubmit);
    // Intentionally omit `InputLatencyStage::GpuPresent`!
    tracer.finish_trace(t_missing);

    let missing_report = tracer.report();
    assert_eq!(
        missing_report.evidence_class,
        InputLatencyEvidenceClass::LiveObserved
    );
    assert_eq!(missing_report.complete_samples, 0);
    assert_eq!(missing_report.incomplete_samples, 1);
    assert_eq!(missing_report.total_p50_us, None);
    assert!(
        missing_report.unmeasured_stages.iter().any(|u| {
            u.trace_id == t_missing
                && u.stage == InputLatencyStage::GpuPresent
                && u.reason == UnmeasuredStageReason::MissingMarker
        }),
        "omitted GpuPresent marker must be reported explicitly: {:?}",
        missing_report.unmeasured_stages
    );
    assert!(
        missing_report
            .measured_stages
            .contains_key("key_event->pty_write"),
        "measured earlier stages must still be reported honestly"
    );
    assert!(
        !missing_report
            .measured_stages
            .contains_key("render_submit->gpu_present")
    );

    // 3b. Clock domain change between TermUpdate (domain 1) and RenderSubmit (domain 99):
    //     refuses cross-domain subtraction and reports ClockDomainChanged explicitly!
    let mut clock_tracer = LivePresentationTracer::new(7, 1);
    let t_clock = clock_tracer.begin_input();
    clock_tracer.mark_stage(t_clock, InputLatencyStage::PtyWrite);
    clock_tracer.mark_stage(t_clock, InputLatencyStage::PtyRead);
    clock_tracer.mark_stage(t_clock, InputLatencyStage::TermUpdate);
    let foreign_domain = InputLatencyClockDomainId::new(99).expect("non-zero");
    let prod = clock_tracer.producer_id();
    clock_tracer.mark_stage_with_clock_domain(
        t_clock,
        InputLatencyStage::RenderSubmit,
        5_000,
        prod,
        foreign_domain,
    );
    clock_tracer.mark_stage_with_clock_domain(
        t_clock,
        InputLatencyStage::GpuPresent,
        7_000,
        prod,
        foreign_domain,
    );
    clock_tracer.finish_trace(t_clock);

    let clock_report = clock_tracer.report();
    assert_eq!(clock_report.complete_samples, 0);
    assert_eq!(clock_report.clock_mismatch_samples, 1);
    assert_eq!(clock_report.total_p50_us, None);
    assert!(
        clock_report.unmeasured_stages.iter().any(|u| {
            u.trace_id == t_clock
                && u.stage == InputLatencyStage::RenderSubmit
                && matches!(
                    u.reason,
                    UnmeasuredStageReason::ClockDomainChanged {
                        from_stage: InputLatencyStage::TermUpdate,
                        to_stage: InputLatencyStage::RenderSubmit,
                        from_clock_domain_id: 1,
                        to_clock_domain_id: 99,
                    }
                )
        }),
        "clock domain switch must be reported explicitly: {:?}",
        clock_report.unmeasured_stages
    );
    assert!(
        !clock_report
            .measured_stages
            .contains_key("term_update->render_submit"),
        "cross-domain subtraction must never be fabricated"
    );

    // 3c. Legacy proxy collector stays permanently labeled ProxyOnly (never LiveObserved).
    let mut proxy_collector = InputLatencyCollector::new(16);
    let mut proxy_m = InputLatencyMeasurement::new(1);
    let p_id = InputLatencyProducerId::new(1).expect("non-zero");
    let c_id = InputLatencyClockDomainId::new(1).expect("non-zero");
    for (idx, &stage) in InputLatencyStage::ALL.iter().enumerate() {
        proxy_m
            .record_stage(
                stage,
                InputLatencyTimestamp::new((idx as u64) * 500, p_id, c_id),
            )
            .expect("record proxy stage");
    }
    proxy_collector.record(proxy_m);
    let legacy_report = generate_report(&proxy_collector, None);
    assert_eq!(
        legacy_report.evidence_class(),
        InputLatencyEvidenceClass::ProxyOnly
    );
    let proxy_summary = summarize_proxy_latency_collector(&proxy_collector);
    assert_eq!(
        proxy_summary.evidence_class,
        InputLatencyEvidenceClass::ProxyOnly
    );
    assert_eq!(proxy_summary.total_p50_us, Some(2_500));

    // 3d. Unavailable telemetry: tracer reports TelemetryUnavailable and coordinator
    //     falls back safely from AdaptivePacBayes -> FixedFallback without panic or fake metrics.
    let mut unavail_tracer = LivePresentationTracer::new(7, 1);
    unavail_tracer.set_telemetry_available(false);
    let t_unavail = unavail_tracer.begin_input();
    unavail_tracer.mark_stage(t_unavail, InputLatencyStage::GpuPresent);
    unavail_tracer.finish_trace(t_unavail);
    let unavail_report = unavail_tracer.report();
    assert!(!unavail_report.telemetry_available);
    assert_eq!(unavail_report.complete_samples, 0);
    assert_eq!(unavail_report.total_p50_us, None);
    assert!(
        unavail_report
            .unmeasured_stages
            .iter()
            .any(|u| u.reason == UnmeasuredStageReason::TelemetryUnavailable)
    );

    let mut coord = InteractivePressureCoordinator::with_defaults();
    coord.accept_input(1, b"k".to_vec(), 5, 1_000, 1);
    let dec_unavail = coord.schedule_frame(1, 1_016, None, None);
    assert_eq!(
        dec_unavail.effective_mode,
        BackpressureControlMode::FixedFallback
    );
    assert_eq!(
        dec_unavail.fallback_reason.as_deref(),
        Some("telemetry_unavailable")
    );
    assert_eq!(coord.pac_bayes().total_observations(), 0);

    // 3e. Disabled adaptive control off-switch disables both PAC-Bayes and reserve shedding.
    coord.set_mode(BackpressureControlMode::Disabled);
    coord.submit_deferrable(99, 0, WorkItemClass::BackgroundCapture, 10, 1_020);
    coord.accept_input(1, b"z".to_vec(), 5, 1_021, 2);
    let dec_disabled = coord.schedule_frame(1, 1_032, Some(25_000), None);
    assert_eq!(
        dec_disabled.effective_mode,
        BackpressureControlMode::Disabled
    );
    assert!(dec_disabled.pac_bayes_actions.is_none());
    assert!(dec_disabled.shed_markers.is_empty());
    assert!(dec_disabled.stall_recorded);
    let unique_disabled_seqs: BTreeSet<u64> = dec_disabled
        .scheduled_inputs
        .iter()
        .map(|i| i.seq)
        .collect();
    assert_eq!(unique_disabled_seqs, BTreeSet::from([1]));
}

#[test]
fn observation_runtime_wires_live_interactive_pressure_coordinator() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("runtime_pressure.db");
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    let storage = rt
        .block_on(StorageHandle::new(&db_path.to_string_lossy()))
        .expect("open storage");
    let runtime = ObservationRuntime::new(
        RuntimeConfig::default(),
        storage,
        Arc::new(RwLock::new(PatternEngine::new())),
    );
    let coord_arc = runtime.interactive_pressure();
    let mut coord = coord_arc.lock().expect("lock coordinator");
    let accepted = coord.accept_input(1, b"hello".to_vec(), 5, 1_000, 1);
    assert_eq!(accepted.seq, 0);
    let dec = coord.schedule_frame(1, 1_016, Some(7_000), None);
    assert_eq!(
        dec.effective_mode,
        BackpressureControlMode::AdaptivePacBayes
    );
    assert_eq!(dec.scheduled_inputs.len(), 1);
    assert_eq!(coord.pac_bayes().total_observations(), 1);
}
