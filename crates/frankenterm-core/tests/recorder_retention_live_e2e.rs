//! Live end-to-end verification for GH #172 (ft-y7x56):
//! authoritative recorder retention windows with recoverable, policy-bound
//! segment transitions over real `AppendLogRecorderStorage` + `AppendLogEventReader`.
//!
//! Covers all three issue acceptance criteria directly against real on-disk
//! rotated `AppendLog` segments:
//! 1. Controlled-clock boundary evaluation on BOTH sides of `hot_hours`,
//!    `warm_days`, `cold_days`, `t1_extended_days`, and `t3_max_hours`, plus a
//!    pinned segment and an active writer holding the real `AppendLog` writer
//!    lock, verifying `preview_sweep` IDs match the actual eligible set.
//! 2. Mid-flight hold, live reader lease, and real `AppendLog` consumer
//!    checkpoint introduced strictly between selection and application, plus
//!    restart at every single transition boundary and simulated crash-after-
//!    unlink recovery with zero duplicate work and intact `AppendLogEventReader`.
//! 3. Non-destructive disabled default, unsupported `Rusqlite`/`FrankenSqlite`
//!    backends, invalid policies, and unauthorized execution refusal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use frankenterm_core::config::StorageConfig;
use frankenterm_core::recorder_retention::{
    ActiveReaderLease, PlannedSegmentTransition, RecorderRetentionEngine,
    RecorderRetentionEngineConfig, RetentionConfig, RetentionDecisionOutcome, RetentionEngineError,
    RetentionSweepOptions, SegmentPhase, SensitivityTier,
};
use frankenterm_core::recorder_storage::{
    AppendLogEventReader, AppendLogReadLimits, AppendLogRecorderStorage, AppendLogRetention,
    AppendLogStorageConfig, AppendRequest, CheckpointConsumerId, DurabilityLevel,
    RecorderBackendKind, RecorderCheckpoint, RecorderEventReader, RecorderOffset, RecorderStorage,
};
use frankenterm_core::recording::{
    RECORDER_EVENT_SCHEMA_VERSION_V1, RecorderEvent, RecorderEventCausality, RecorderEventPayload,
    RecorderEventSource, RecorderRedactionLevel, RecorderSegmentKind, RecorderTextEncoding,
};
use frankenterm_core::runtime_async::{CompatRuntime, RuntimeBuilder};
use tempfile::TempDir;

const HOUR_MS: u64 = 3_600 * 1_000;
const DAY_MS: u64 = 24 * HOUR_MS;
const BASE_T0_MS: u64 = 1_700_000_000_000;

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
        session_id: Some("sess-retention-172".to_string()),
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

fn append_log_config(recorder_dir: &Path) -> AppendLogStorageConfig {
    AppendLogStorageConfig {
        data_path: recorder_dir.join("events.log"),
        state_path: recorder_dir.join("state.json"),
        queue_capacity: 64,
        ..Default::default()
    }
}

/// Seed `sealed_batches` as real production-rotated sealed `AppendLog` segments
/// (`events.log.<seg:020>.<first:020>-<end:020>`), then append `active_events`
/// into the live active `events.log` and return the open `AppendLogRecorderStorage`
/// handle so callers can test live active-writer detection or drop it cleanly.
fn seed_multi_segment_store(
    recorder_dir: &Path,
    sealed_batches: Vec<Vec<RecorderEvent>>,
    active_events: Vec<RecorderEvent>,
) -> AppendLogRecorderStorage {
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build current-thread runtime");

    {
        let rolling_storage = AppendLogRecorderStorage::open(append_log_config(recorder_dir))
            .expect("open rolling AppendLogRecorderStorage")
            .with_retention(AppendLogRetention {
                roll_at_bytes: 1,
                max_total_bytes: u64::MAX,
                max_age_ms: None,
                roll_after_ms: None,
            });
        rt.block_on(async {
            for (idx, events) in sealed_batches.into_iter().enumerate() {
                rolling_storage
                    .append_batch(AppendRequest {
                        batch_id: format!("sealed-batch-{idx}"),
                        events,
                        required_durability: DurabilityLevel::Appended,
                        producer_ts_ms: BASE_T0_MS + idx as u64,
                    })
                    .await
                    .expect("append sealed segment batch");
            }
        });
    }

    let active_storage = AppendLogRecorderStorage::open(append_log_config(recorder_dir))
        .expect("reopen AppendLogRecorderStorage for active segment");
    if !active_events.is_empty() {
        rt.block_on(async {
            active_storage
                .append_batch(AppendRequest {
                    batch_id: "active-batch".to_string(),
                    events: active_events,
                    required_durability: DurabilityLevel::Appended,
                    producer_ts_ms: BASE_T0_MS + 999,
                })
                .await
                .expect("append active segment batch");
        });
    }
    active_storage
}

/// Read every surviving `(ordinal, event_id, text)` tuple through the real
/// `AppendLogEventReader` snapshot cursor.
fn read_all_via_real_reader(recorder_dir: &Path) -> (u64, Vec<(u64, String, String)>) {
    let reader = AppendLogEventReader::open(
        &recorder_dir.join("events.log"),
        AppendLogReadLimits::default(),
    )
    .expect("open real AppendLogEventReader");
    let first_ord = reader.first_offset().ordinal;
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
    (first_ord, out)
}

fn test_policy() -> RetentionConfig {
    RetentionConfig {
        hot_hours: 24,
        warm_days: 7,
        cold_days: 14,
        t3_max_hours: 12,
        t1_extended_days: 30,
        ..RetentionConfig::default()
    }
}

fn enabled_engine(ft_dir: &Path) -> RecorderRetentionEngine {
    let mut cfg =
        RecorderRetentionEngineConfig::disabled_from_ft_dir(ft_dir, RecorderBackendKind::AppendLog);
    cfg.enabled = true;
    cfg.policy = test_policy();
    RecorderRetentionEngine::new(cfg)
}

#[test]
fn controlled_clock_boundaries_pinned_segment_active_writer_and_preview_match_actual() {
    let temp = TempDir::new().expect("tempdir");
    let ft_dir = temp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    let t_archive = BASE_T0_MS + 40 * DAY_MS;

    // 6 real rotated sealed segments covering BOTH sides of every boundary:
    //   seg-000: T3, 24h old  (>= t3_max_hours 12h) -> Sealed->Archived + Archived->Purged
    //   seg-001: T3, 20h old  (>= t3_max_hours 12h) + PINNED HOLD -> Sealed->Archived, purge HELD
    //   seg-002: T2, 10d old  (>= warm_days 7d)     -> Sealed->Archived (later purges at cold_days 14d)
    //   seg-003: T1, 10d old  (>= warm_days 7d)     -> Sealed->Archived (survives 20d, purges at t1_extended_days 30d)
    //   seg-004: T3,  6h old  (<  t3_max_hours 12h) -> stays Sealed at t_archive
    //   seg-005: T1,  2d old  (<  warm_days 7d)     -> stays Sealed & serves as newest recovery anchor
    //   active:  T1, 36h old  (>= hot_hours 24h)    -> held by live active writer lock
    let sealed_batches = vec![
        vec![make_event(
            "evt-seg0-t3-old",
            1,
            0,
            t_archive - 24 * HOUR_MS,
            "seg0 t3 expired",
            RecorderRedactionLevel::Full,
        )],
        vec![make_event(
            "evt-seg1-t3-pinned",
            1,
            1,
            t_archive - 20 * HOUR_MS,
            "seg1 t3 pinned",
            RecorderRedactionLevel::Full,
        )],
        vec![make_event(
            "evt-seg2-t2-warm",
            1,
            2,
            t_archive - 10 * DAY_MS,
            "seg2 t2 warm boundary",
            RecorderRedactionLevel::Partial,
        )],
        vec![make_event(
            "evt-seg3-t1-warm",
            1,
            3,
            t_archive - 10 * DAY_MS,
            "seg3 t1 warm boundary",
            RecorderRedactionLevel::None,
        )],
        vec![make_event(
            "evt-seg4-t3-fresh",
            1,
            4,
            t_archive - 6 * HOUR_MS,
            "seg4 t3 below 12h boundary",
            RecorderRedactionLevel::Full,
        )],
        vec![make_event(
            "evt-seg5-t1-anchor",
            1,
            5,
            t_archive - 2 * DAY_MS,
            "seg5 t1 below 7d boundary + recovery anchor",
            RecorderRedactionLevel::None,
        )],
    ];
    let active_events = vec![make_event(
        "evt-active-old",
        1,
        6,
        t_archive - 36 * HOUR_MS,
        "active segment past hot_hours while writer is live",
        RecorderRedactionLevel::None,
    )];

    // Keep `_live_writer` alive to hold the real AppendLog exclusive flock!
    let _live_writer = seed_multi_segment_store(&recorder_dir, sealed_batches, active_events);
    let engine = enabled_engine(&ft_dir);

    let seg0 = "seg-00000000000000000000";
    let seg1 = "seg-00000000000000000001";
    let seg2 = "seg-00000000000000000002";
    let seg3 = "seg-00000000000000000003";
    let seg4 = "seg-00000000000000000004";
    let seg5 = "seg-00000000000000000005";

    engine
        .add_hold(seg1, "incident-42", "preserve pinned t3 segment", t_archive)
        .expect("pin hold on seg1");

    // 1a. Verify read-only preview detects active writer, pinned segment, and exact boundaries.
    let preview_phase1 = engine
        .preview_sweep(t_archive)
        .expect("preview sweep at t_archive");
    assert!(
        preview_phase1.active_writer_detected,
        "real open AppendLogRecorderStorage lock must be detected"
    );
    assert!(
        preview_phase1
            .held_segments
            .iter()
            .any(|h| h.segment_id == "active" && h.reason == "active_writer"),
        "active log past hot_hours must be reported held by active_writer: {:?}",
        preview_phase1.held_segments
    );
    assert!(
        preview_phase1
            .held_segments
            .iter()
            .any(|h| h.segment_id == seg1 && h.reason == "pinned_hold"),
        "pinned seg1 must be reported held by pinned_hold: {:?}",
        preview_phase1.held_segments
    );

    let preview_pairs: Vec<(String, SegmentPhase, SegmentPhase)> = preview_phase1
        .eligible_transitions
        .iter()
        .map(|t| (t.segment_id.clone(), t.from_phase, t.to_phase))
        .collect();
    let expected_phase1 = vec![
        (
            seg0.to_string(),
            SegmentPhase::Sealed,
            SegmentPhase::Archived,
        ),
        (
            seg1.to_string(),
            SegmentPhase::Sealed,
            SegmentPhase::Archived,
        ),
        (
            seg2.to_string(),
            SegmentPhase::Sealed,
            SegmentPhase::Archived,
        ),
        (
            seg3.to_string(),
            SegmentPhase::Sealed,
            SegmentPhase::Archived,
        ),
        (
            seg0.to_string(),
            SegmentPhase::Archived,
            SegmentPhase::Purged,
        ),
    ];
    assert_eq!(
        preview_pairs, expected_phase1,
        "preview eligible set must match exact age boundaries and pin/writer barriers"
    );
    // Verify seg4 (< t3_max_hours) and seg5 (< warm_days) are NOT in preview.
    assert!(
        !preview_phase1
            .eligible_transitions
            .iter()
            .any(|t| t.segment_id == seg4 || t.segment_id == seg5 || t.segment_id == "active")
    );

    // Preview must not mutate disk: all 7 events remain readable.
    let (first_before, records_before) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(first_before, 0);
    assert_eq!(records_before.len(), 7);

    // 1b. Execute phase 1 and compare applied transitions against preview IDs 1-to-1.
    let exec_phase1 = engine
        .execute_sweep(RetentionSweepOptions::authorized_at(t_archive))
        .expect("execute phase 1 sweep");
    assert!(!exec_phase1.interrupted);
    assert_eq!(exec_phase1.remaining_steps, 0);
    assert_eq!(
        exec_phase1.applied_transitions, preview_phase1.eligible_transitions,
        "applied transitions must match preview transitions exactly"
    );

    // seg0 purged; seg1 (pinned), seg2..seg5, active all survive cleanly!
    let (first_after_p1, records_after_p1) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(first_after_p1, 1);
    let ids_after_p1: Vec<&str> = records_after_p1.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(
        ids_after_p1,
        vec![
            "evt-seg1-t3-pinned",
            "evt-seg2-t2-warm",
            "evt-seg3-t1-warm",
            "evt-seg4-t3-fresh",
            "evt-seg5-t1-anchor",
            "evt-active-old",
        ]
    );

    // 1c. Release pin on seg1 and purge it so seg2 (T2) becomes the oldest sealed segment.
    assert!(
        engine
            .release_hold(seg1, "incident-42")
            .expect("release seg1 hold")
    );
    let exec_seg1 = engine
        .execute_sweep(RetentionSweepOptions::authorized_at(t_archive + HOUR_MS))
        .expect("purge unpinned seg1");
    assert_eq!(exec_seg1.applied_transitions.len(), 1);
    assert_eq!(exec_seg1.applied_transitions[0].segment_id, seg1);
    assert_eq!(
        exec_seg1.applied_transitions[0].to_phase,
        SegmentPhase::Purged
    );

    // 1d. Advance controlled clock to t_archive + 20 days:
    //   - seg2 (T2, archived_at = t_archive): age 20d >= cold_days (14d) -> ELIGIBLE to purge!
    //   - seg3 (T1, archived_at = t_archive): age 20d < t1_extended_days (30d) -> BELOW boundary, MUST survive!
    //   - seg4 (T3) & seg5 (T1): age >= warm_days -> Sealed->Archived, purge blocked by seg3 contiguity barrier!
    let t_cold = t_archive + 20 * DAY_MS;
    let preview_cold = engine
        .preview_sweep(t_cold)
        .expect("preview at cold_days boundary");
    let cold_purges: Vec<&str> = preview_cold
        .eligible_transitions
        .iter()
        .filter(|t| t.to_phase == SegmentPhase::Purged)
        .map(|t| t.segment_id.as_str())
        .collect();
    assert_eq!(
        cold_purges,
        vec![seg2],
        "only T2 seg2 crosses cold_days (14d); T1 seg3 is still below t1_extended_days (30d)"
    );
    let exec_cold = engine
        .execute_sweep(RetentionSweepOptions::authorized_at(t_cold))
        .expect("execute cold_days sweep");
    assert_eq!(
        exec_cold.applied_transitions,
        preview_cold.eligible_transitions
    );

    // 1e. Advance controlled clock to t_archive + 31 days:
    //   - seg3 (T1, archived_at = t_archive): age 31d >= t1_extended_days (30d) -> ELIGIBLE to purge!
    //   - seg4 (T3): past t3_max_hours & now unblocked -> ELIGIBLE to purge!
    //   - seg5 (T1, archived_at = t_cold): age 11d < t1_extended_days (30d) -> not yet purge-eligible!
    let t_t1_ext = t_archive + 31 * DAY_MS;
    let preview_t1 = engine
        .preview_sweep(t_t1_ext)
        .expect("preview at t1_extended_days boundary");
    let t1_purges: Vec<&str> = preview_t1
        .eligible_transitions
        .iter()
        .filter(|t| t.to_phase == SegmentPhase::Purged)
        .map(|t| t.segment_id.as_str())
        .collect();
    assert_eq!(t1_purges, vec![seg3, seg4]);

    let exec_t1 = engine
        .execute_sweep(RetentionSweepOptions::authorized_at(t_t1_ext))
        .expect("execute t1_extended_days sweep");
    assert_eq!(exec_t1.applied_transitions, preview_t1.eligible_transitions);

    // 1e-ii. Advance past seg5's own t1_extended_days (t_cold + 31d = t_archive + 51d):
    //   - seg5 is now purge-eligible by age, so it MUST be held as recovery_anchor!
    let t_anchor = t_cold + 31 * DAY_MS;
    let preview_anchor = engine
        .preview_sweep(t_anchor)
        .expect("preview at recovery_anchor boundary");
    assert!(
        preview_anchor.eligible_transitions.is_empty(),
        "recovery anchor seg5 must not be purged: {:?}",
        preview_anchor.eligible_transitions
    );
    assert!(
        preview_anchor
            .held_segments
            .iter()
            .any(|h| h.segment_id == seg5 && h.reason == "recovery_anchor"),
        "newest sealed segment seg5 must be held as recovery_anchor: {:?}",
        preview_anchor.held_segments
    );

    let (first_final, records_final) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(first_final, 5);
    let final_ids: Vec<&str> = records_final.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(final_ids, vec!["evt-seg5-t1-anchor", "evt-active-old"]);

    // 1f. Confirm below-hot_hours active segment is NOT flagged to seal at all.
    let temp_fresh = TempDir::new().expect("tempdir fresh");
    let ft_fresh = temp_fresh.path().join(".ft");
    let rec_fresh = ft_fresh.join("recorder-log");
    let _fresh_writer = seed_multi_segment_store(
        &rec_fresh,
        vec![vec![make_event(
            "fresh-sealed",
            2,
            0,
            t_archive - 2 * DAY_MS,
            "fresh sealed",
            RecorderRedactionLevel::None,
        )]],
        vec![make_event(
            "fresh-active",
            2,
            1,
            t_archive - 2 * HOUR_MS,
            "active below 24h hot_hours boundary",
            RecorderRedactionLevel::None,
        )],
    );
    let fresh_engine = enabled_engine(&ft_fresh);
    let fresh_preview = fresh_engine
        .preview_sweep(t_archive)
        .expect("preview fresh store");
    assert!(fresh_preview.active_writer_detected);
    assert!(fresh_preview.eligible_transitions.is_empty());
    assert!(
        !fresh_preview
            .held_segments
            .iter()
            .any(|h| h.segment_id == "active"),
        "active segment below hot_hours should not even attempt sealing"
    );
}

#[test]
fn mid_flight_hold_reader_and_consumer_checkpoint_survive_and_record_decisions() {
    let temp = TempDir::new().expect("tempdir");
    let ft_dir = temp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    let now_ms = BASE_T0_MS + 40 * DAY_MS;

    // 4 sealed T3 segments (seg-000..seg-003) past t3_max_hours + active segment.
    let sealed_batches = (0..4u64)
        .map(|i| {
            vec![make_event(
                &format!("evt-midflight-{i}"),
                3,
                i,
                now_ms - 48 * HOUR_MS,
                &format!("midflight segment {i}"),
                RecorderRedactionLevel::Full,
            )]
        })
        .collect();
    let active_events = vec![make_event(
        "evt-midflight-active",
        3,
        4,
        now_ms - HOUR_MS,
        "midflight active",
        RecorderRedactionLevel::None,
    )];
    let writer = seed_multi_segment_store(&recorder_dir, sealed_batches, active_events);
    drop(writer);

    let seg0 = "seg-00000000000000000000";
    let seg1 = "seg-00000000000000000001";
    let seg2 = "seg-00000000000000000002";

    let engine = enabled_engine(&ft_dir);
    // Plan & persist sweep BEFORE applying step 0 (selection committed, 0 steps applied).
    let mut select_only = RetentionSweepOptions::authorized_at(now_ms);
    select_only.interrupt_after_steps = Some(0);
    let selected = engine
        .execute_sweep(select_only)
        .expect("plan and checkpoint before step 0");
    assert!(selected.interrupted);
    assert!(selected.applied_transitions.is_empty());
    assert_eq!(selected.total_planned_steps, 7); // 4 Sealed->Archived + 3 Archived->Purged

    // Strictly between selection and application, introduce:
    //  - pinned hold on seg0
    //  - active reader lease on seg1
    engine
        .add_hold(seg0, "legal-hold-99", "introduced after selection", now_ms)
        .expect("add post-selection hold on seg0");
    engine
        .register_reader(ActiveReaderLease {
            reader_id: "export-reader-7".to_string(),
            segment_id: Some(seg1.to_string()),
            min_ordinal: None,
            registered_at_ms: now_ms,
            expires_at_ms: Some(now_ms + HOUR_MS),
        })
        .expect("register post-selection reader on seg1");

    // Restart with a fresh engine instance and resume the selected sweep.
    let resumed_engine = enabled_engine(&ft_dir);
    let mut resume_opts = RetentionSweepOptions::authorized_at(now_ms);
    resume_opts.resume = true;
    let resumed = resumed_engine
        .execute_sweep(resume_opts)
        .expect("resume sweep with post-selection holds");
    assert!(resumed.resumed);
    assert!(!resumed.interrupted);
    assert_eq!(resumed.remaining_steps, 0);

    // All 4 Sealed->Archived succeeded; all 3 Archived->Purged were deferred at application time.
    assert_eq!(resumed.applied_transitions.len(), 4);
    assert_eq!(resumed.deferred_at_application.len(), 3);
    let deferred_reasons: BTreeMap<String, String> = resumed
        .deferred_at_application
        .iter()
        .map(|h| (h.segment_id.clone(), h.reason.clone()))
        .collect();
    assert_eq!(
        deferred_reasons.get(seg0).map(String::as_str),
        Some("pinned_hold")
    );
    assert_eq!(
        deferred_reasons.get(seg1).map(String::as_str),
        Some("active_reader")
    );
    assert_eq!(
        deferred_reasons.get(seg2).map(String::as_str),
        Some("contiguity_barrier")
    );

    // All 5 events survive completely intact through the real AppendLogEventReader!
    let (first_ord, surviving) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(first_ord, 0);
    assert_eq!(surviving.len(), 5);

    // Durable decisions.jsonl must contain explicit DeferredAtApplicationTime records.
    let decisions = resumed_engine
        .read_decisions()
        .expect("read decisions.jsonl");
    for (seg_id, expected_reason) in [
        (seg0, "pinned_hold"),
        (seg1, "active_reader"),
        (seg2, "contiguity_barrier"),
    ] {
        assert!(
            decisions.iter().any(|d| {
                d.segment_id.as_deref() == Some(seg_id)
                    && d.outcome == RetentionDecisionOutcome::DeferredAtApplicationTime
                    && d.reason == expected_reason
            }),
            "missing durable DeferredAtApplicationTime decision for {seg_id} ({expected_reason}): {decisions:?}"
        );
    }

    // Now test a REAL AppendLogRecorderStorage consumer checkpoint introduced between
    // selection and application after releasing the explicit hold & reader lease!
    resumed_engine
        .release_hold(seg0, "legal-hold-99")
        .expect("release hold");
    resumed_engine
        .release_reader("export-reader-7")
        .expect("release reader");

    let mut select_again = RetentionSweepOptions::authorized_at(now_ms + 1_000);
    select_again.interrupt_after_steps = Some(0);
    let selected2 = resumed_engine
        .execute_sweep(select_again)
        .expect("select purge sweep before consumer checkpoint");
    assert!(selected2.interrupted);
    assert_eq!(selected2.total_planned_steps, 3); // seg0, seg1, seg2 Archived->Purged

    // Commit a real AppendLog consumer checkpoint at ordinal 0 (so every segment end_ordinal > 0 is needed).
    let rt = RuntimeBuilder::current_thread()
        .build()
        .expect("build runtime");
    {
        let storage = AppendLogRecorderStorage::open(append_log_config(&recorder_dir))
            .expect("open AppendLog for checkpoint commit");
        rt.block_on(async {
            storage
                .commit_checkpoint(RecorderCheckpoint {
                    consumer: CheckpointConsumerId("live-indexer-consumer".to_string()),
                    upto_offset: RecorderOffset {
                        segment_id: 0,
                        byte_offset: 0,
                        ordinal: 0,
                    },
                    schema_version: RECORDER_EVENT_SCHEMA_VERSION_V1.to_string(),
                    committed_at_ms: now_ms + 1_500,
                })
                .await
                .expect("commit consumer checkpoint");
        });
    }

    let mut resume_opts2 = RetentionSweepOptions::authorized_at(now_ms + 2_000);
    resume_opts2.resume = true;
    let resumed2 = enabled_engine(&ft_dir)
        .execute_sweep(resume_opts2)
        .expect("resume sweep with live storage checkpoint");
    assert_eq!(resumed2.applied_transitions.len(), 0);
    assert_eq!(resumed2.deferred_at_application.len(), 3);
    assert!(
        resumed2
            .deferred_at_application
            .iter()
            .all(|h| h.reason == "consumer_checkpoint"),
        "storage consumer checkpoint must defer purge of protected segments: {:?}",
        resumed2.deferred_at_application
    );
    let (_, still_intact) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(still_intact.len(), 5);
}

#[test]
fn restart_at_every_transition_and_crash_after_unlink_preserve_reader_without_duplicate_work() {
    let temp = TempDir::new().expect("tempdir");
    let ft_dir = temp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    let now_ms = BASE_T0_MS + 40 * DAY_MS;

    // 4 sealed T3 segments (seg-000..seg-003) + active => 7 planned steps:
    //   0..=3: Sealed -> Archived (seg-000..seg-003)
    //   4..=6: Archived -> Purged (seg-000, seg-001, seg-002; seg-003 is recovery anchor)
    let sealed_batches = (0..4u64)
        .map(|i| {
            vec![make_event(
                &format!("evt-restart-{i}"),
                5,
                i,
                now_ms - 48 * HOUR_MS,
                &format!("restart payload {i}"),
                RecorderRedactionLevel::Full,
            )]
        })
        .collect();
    let active_events = vec![make_event(
        "evt-restart-active",
        5,
        4,
        now_ms - HOUR_MS,
        "restart active payload",
        RecorderRedactionLevel::None,
    )];
    let writer = seed_multi_segment_store(&recorder_dir, sealed_batches, active_events);
    drop(writer);

    let (_, initial_records) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(initial_records.len(), 5);

    let mut completed_steps: Vec<PlannedSegmentTransition> = Vec::new();
    let mut step_num = 0usize;

    loop {
        // Brand-new engine instance on every single step simulates hard process restart.
        let engine = enabled_engine(&ft_dir);
        let mut opts = RetentionSweepOptions::authorized_at(now_ms + step_num as u64);
        opts.resume = step_num > 0;
        opts.interrupt_after_steps = Some(1);

        let report = engine.execute_sweep(opts).expect("bounded step execution");
        assert_eq!(report.resumed, step_num > 0);
        completed_steps.extend(report.applied_transitions.clone());

        // Real AppendLogEventReader must open cleanly at EVERY single restart boundary
        // and return the exact surviving suffix of the original records.
        let purged_count = completed_steps
            .iter()
            .filter(|s| s.to_phase == SegmentPhase::Purged)
            .count();
        let (first_ord, current_records) = read_all_via_real_reader(&recorder_dir);
        assert_eq!(first_ord, purged_count as u64);
        assert_eq!(
            current_records,
            initial_records[purged_count..],
            "surviving records must match original suffix identically after step {step_num}"
        );

        if report.remaining_steps == 0 && !report.interrupted {
            break;
        }

        // While interrupted, a non-resume sweep MUST fail closed with InterruptedSweepPending.
        let non_resume_err = enabled_engine(&ft_dir)
            .execute_sweep(RetentionSweepOptions::authorized_at(now_ms + 999))
            .expect_err("non-resume sweep must refuse while interrupted sweep is pending");
        assert!(
            matches!(
                non_resume_err,
                RetentionEngineError::InterruptedSweepPending { .. }
            ),
            "expected InterruptedSweepPending, got {non_resume_err:?}"
        );

        // Simulate a hard crash right after `unlink` before `state.json` rename on the
        // middle purge step (seg-001): remove seg-001's file on disk while checkpoint
        // still points to seg-001's Archived->Purged step!
        if report.total_completed_steps == 5 {
            let status = enabled_engine(&ft_dir)
                .status(now_ms)
                .expect("status before crash-after-unlink simulation");
            let next_step = status
                .interrupted_sweep
                .expect("interrupted sweep present")
                .planned_steps[5]
                .clone();
            assert_eq!(next_step.to_phase, SegmentPhase::Purged);
            std::fs::remove_file(recorder_dir.join(&next_step.file_name))
                .expect("simulate crash immediately after segment unlink");
            // Remember this step was physically unlinked on disk for suffix expectation.
            completed_steps.push(next_step);
        }

        step_num += 1;
        assert!(step_num <= 12, "sweep recovery loop did not converge");
    }

    // Verify durable decisions.jsonl has ZERO duplicate Applied entries and explicitly
    // recorded the crash-after-unlink idempotent recovery!
    let decisions = enabled_engine(&ft_dir)
        .read_decisions()
        .expect("read decisions after full restart loop");
    let mut seen_applied = BTreeSet::new();
    for rec in &decisions {
        if rec.outcome == RetentionDecisionOutcome::Applied {
            let key = (
                rec.segment_id.clone().expect("applied segment_id"),
                rec.from_phase.expect("applied from_phase"),
                rec.to_phase.expect("applied to_phase"),
            );
            assert!(
                seen_applied.insert(key.clone()),
                "duplicate Applied transition detected for {key:?}"
            );
        }
    }
    assert_eq!(
        seen_applied.len(),
        6,
        "6 steps applied normally + 1 step recovered idempotently after simulated crash-after-unlink"
    );
    assert!(
        decisions.iter().any(|d| {
            d.outcome == RetentionDecisionOutcome::Recovered
                && d.reason == "segment_already_purged_on_disk"
        }),
        "expected durable crash-after-unlink recovery decision: {decisions:?}"
    );

    // Final reader verification: anchor seg-003 and active remain intact and identical.
    let (final_first, final_records) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(final_first, 3);
    assert_eq!(final_records, initial_records[3..]);
}

#[test]
fn disabled_default_unsupported_backends_invalid_policy_and_unauthorized_sweep_refuse_safely() {
    let temp = TempDir::new().expect("tempdir");
    let ft_dir = temp.path().join(".ft");
    let recorder_dir = ft_dir.join("recorder-log");
    let now_ms = BASE_T0_MS + 40 * DAY_MS;

    let writer = seed_multi_segment_store(
        &recorder_dir,
        vec![
            vec![make_event(
                "evt-safe-0",
                9,
                0,
                now_ms - 48 * HOUR_MS,
                "must survive disabled policy",
                RecorderRedactionLevel::Full,
            )],
            vec![make_event(
                "evt-safe-1",
                9,
                1,
                now_ms - 48 * HOUR_MS,
                "anchor",
                RecorderRedactionLevel::Full,
            )],
        ],
        vec![make_event(
            "evt-safe-active",
            9,
            2,
            now_ms - HOUR_MS,
            "active",
            RecorderRedactionLevel::None,
        )],
    );
    drop(writer);

    // 1. Non-destructive default during migration (StorageConfig default has recorder_max_age_hours == 0).
    let default_storage = StorageConfig::default();
    assert_eq!(default_storage.recorder_max_age_hours, 0);
    let default_cfg = RecorderRetentionEngineConfig::from_storage_config(&ft_dir, &default_storage);
    assert!(
        !default_cfg.enabled,
        "default StorageConfig must keep segment retention disabled during migration"
    );
    let disabled_engine = RecorderRetentionEngine::new(default_cfg);
    let disabled_status = disabled_engine.status(now_ms).expect("disabled status");
    assert!(!disabled_status.policy_enabled);
    assert_eq!(
        disabled_status.status_reason.as_deref(),
        Some("policy_disabled")
    );
    assert!(matches!(
        disabled_engine.preview_sweep(now_ms),
        Err(RetentionEngineError::PolicyDisabled { .. })
    ));
    assert!(matches!(
        disabled_engine.execute_sweep(RetentionSweepOptions::authorized_at(now_ms)),
        Err(RetentionEngineError::PolicyDisabled { .. })
    ));

    // 2. Unsupported backends (Rusqlite & FrankenSqlite) explicitly reported & refused.
    for backend in [
        RecorderBackendKind::Rusqlite,
        RecorderBackendKind::FrankenSqlite,
    ] {
        let mut cfg = RecorderRetentionEngineConfig::disabled_from_ft_dir(&ft_dir, backend);
        cfg.enabled = true;
        let engine = RecorderRetentionEngine::new(cfg);
        let status = engine.status(now_ms).expect("unsupported backend status");
        assert!(!status.backend_supported);
        assert!(status.status_reason.is_some());
        assert!(matches!(
            engine.preview_sweep(now_ms),
            Err(RetentionEngineError::UnsupportedBackend { .. })
        ));
        assert!(matches!(
            engine.execute_sweep(RetentionSweepOptions::authorized_at(now_ms)),
            Err(RetentionEngineError::UnsupportedBackend { .. })
        ));
    }

    // 3. Invalid policy combination refused before touching storage.
    let mut invalid_cfg = RecorderRetentionEngineConfig::disabled_from_ft_dir(
        &ft_dir,
        RecorderBackendKind::AppendLog,
    );
    invalid_cfg.enabled = true;
    invalid_cfg.policy.hot_hours = 0;
    let invalid_engine = RecorderRetentionEngine::new(invalid_cfg);
    assert!(matches!(
        invalid_engine.preview_sweep(now_ms),
        Err(RetentionEngineError::InvalidPolicy { .. })
    ));

    // 4. Unauthorized execution (authorized == false) refused safely.
    let auth_engine = enabled_engine(&ft_dir);
    let mut unauth_opts = RetentionSweepOptions::authorized_at(now_ms);
    unauth_opts.authorized = false;
    assert!(matches!(
        auth_engine.execute_sweep(unauth_opts),
        Err(RetentionEngineError::ExecutionNotAuthorized { .. })
    ));

    // Confirm zero records were harmed by any refused call!
    let (first_ord, surviving) = read_all_via_real_reader(&recorder_dir);
    assert_eq!(first_ord, 0);
    assert_eq!(surviving.len(), 3);
    assert_eq!(auth_engine.config().policy.t3_max_hours, 12);
    let _ = SensitivityTier::T3Restricted;
}
