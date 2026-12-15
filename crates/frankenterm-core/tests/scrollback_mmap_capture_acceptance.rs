//! End-to-end acceptance tests for per-pane scrollback cap enforcement on live
//! capture and unambiguous zero/disable semantics (`frankenterm#177`).

#![recursion_limit = "256"]

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use frankenterm_core::config::{Config, RedactionConfig, ScrollbackMmapPolicyState};
use frankenterm_core::ingest::{CapturedSegment, CapturedSegmentKind, persist_captured_segment};
use frankenterm_core::scrollback_mmap_format::HEADER_SIZE;
use frankenterm_core::scrollback_mmap_writer::{
    DEFAULT_CAP_BYTES, LinearRecordCompleteness, LinearRecordReadLimits,
    LinearRecordTerminalReason, MmapScrollback, MmapScrollbackConfig, MmapScrollbackError,
    ScrollbackLossReason, read_linear_records,
};
use frankenterm_core::storage::{
    PaneRecord, ScrollbackMmapBackendState, StorageConfig, StorageHandle,
};
use tempfile::TempDir;

const MAX_PERSIST_SEGMENT_BYTES: usize =
    frankenterm_core::tuning_config::IngestTuning::DEFAULT_MAX_PERSIST_SEGMENT_BYTES;

fn run_async_test<F>(future: F)
where
    F: std::future::Future<Output = ()>,
{
    use frankenterm_core::runtime_async::CompatRuntime;
    let runtime = frankenterm_core::runtime_async::RuntimeBuilder::current_thread()
        .enable_all()
        .build()
        .expect("failed to build test runtime");
    runtime.block_on(future);
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn make_pane(pane_id: u64, uuid: Option<&str>) -> PaneRecord {
    let now = now_ms();
    PaneRecord {
        pane_id,
        pane_uuid: uuid.map(ToOwned::to_owned),
        domain: "local".to_string(),
        window_id: Some(1),
        tab_id: Some(1),
        title: Some(format!("pane-{pane_id}")),
        cwd: Some("/tmp".to_string()),
        tty_name: None,
        first_seen_at: now,
        last_seen_at: now,
        observed: true,
        ignore_reason: None,
        last_decision_at: None,
    }
}

fn make_delta(pane_id: u64, seq: u64, content: &str) -> CapturedSegment {
    CapturedSegment {
        pane_id,
        seq,
        seq_correction: 0,
        content: content.to_string(),
        kind: CapturedSegmentKind::Delta,
        captured_at: now_ms(),
    }
}

fn read_limits_for(path: &Path) -> LinearRecordReadLimits {
    let len = fs::metadata(path).expect("scrollback file metadata").len();
    LinearRecordReadLimits {
        max_file_bytes: len.max(HEADER_SIZE as u64),
        max_records: 65_536,
        max_payload_bytes: len.max(1024),
    }
}

#[test]
fn capture_wraps_past_small_cap_bounds_growth_and_reports_loss_markers_live_and_after_restart() {
    run_async_test(async {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("ft.db");
        let db_path_str = db_path.to_string_lossy().to_string();
        let cap_bytes = 260u64;

        let storage = StorageHandle::with_config(
            &db_path_str,
            StorageConfig::default().with_scrollback_mmap_cap_bytes(cap_bytes),
        )
        .await
        .expect("open storage handle");

        // Before capture begins, report effective backend, directory, and cap.
        let before = storage.scrollback_mmap_status();
        assert_eq!(before.backend, "v2_per_pane_ring");
        assert_eq!(before.state, ScrollbackMmapBackendState::Active);
        assert_eq!(before.effective_cap_bytes, Some(cap_bytes));
        assert_eq!(before.base_dir, Some(dir.path().join("scrollback")));
        assert_eq!(before.active_panes, 0);
        assert_eq!(before.unavailable_panes, 0);
        assert!(before.reason.is_none());

        storage
            .upsert_pane(make_pane(1, Some("pane-1-uuid")))
            .await
            .expect("upsert pane 1");

        for seq in 0..15u64 {
            let line = format!("line-{seq:04}\n");
            let captured = make_delta(1, seq, &line);
            persist_captured_segment(&storage, &captured, MAX_PERSIST_SEGMENT_BYTES)
                .await
                .expect("persist captured line");
        }

        // During capture (before shutdown), check bounded storage growth,
        // oldest retained sequence/offset, and explicit loss marker.
        let during_backend = storage.scrollback_mmap_status();
        assert_eq!(during_backend.state, ScrollbackMmapBackendState::Active);
        assert_eq!(during_backend.active_panes, 1);
        assert_eq!(during_backend.unavailable_panes, 0);
        assert_eq!(during_backend.total_appended_records, 15);
        assert!(during_backend.total_evicted_records > 0);

        let pane_status = storage
            .scrollback_mmap_pane_status(1)
            .expect("pane 1 status during capture");
        assert_eq!(pane_status.state, ScrollbackMmapBackendState::Active);
        let bin_path = pane_status.bin_path.expect("pane 1 bin path");
        assert_eq!(
            fs::metadata(&bin_path).expect("bin metadata").len(),
            HEADER_SIZE as u64 + cap_bytes,
            "physical scrollback file must stay strictly bounded at HEADER_SIZE + cap_bytes"
        );
        let live_ret = pane_status.retention.expect("pane 1 retention state");
        assert_eq!(live_ret.capacity_bytes, cap_bytes);
        assert_eq!(live_ret.next_sequence, 15);
        assert!(live_ret.evicted_records > 0);
        assert!(live_ret.wrap_generation > 0);
        let oldest_seq = live_ret
            .oldest_retained_sequence
            .expect("surviving records must have oldest_retained_sequence");
        assert_eq!(oldest_seq, live_ret.evicted_records);
        let live_loss = live_ret
            .loss_marker
            .expect("eviction must expose an explicit loss marker during capture");
        assert_eq!(live_loss.reason, ScrollbackLossReason::RingWrapEviction);
        assert_eq!(live_loss.dropped_records, live_ret.evicted_records);
        assert_eq!(live_loss.oldest_retained_sequence, Some(oldest_seq));
        assert_eq!(
            live_loss.oldest_retained_offset_bytes,
            live_ret.oldest_retained_offset_bytes
        );

        storage.shutdown().await.expect("clean shutdown");

        // After restart, cold read must preserve the exact surviving suffix and loss marker.
        let snapshot = read_linear_records(&bin_path, read_limits_for(&bin_path))
            .expect("read scrollback after restart");
        assert_eq!(snapshot.completeness, LinearRecordCompleteness::Complete);
        let cold_ret = snapshot
            .retention
            .expect("restarted v2 snapshot must include retention state");
        assert_eq!(cold_ret.next_sequence, 15);
        assert_eq!(cold_ret.evicted_records, live_ret.evicted_records);
        assert_eq!(cold_ret.oldest_retained_sequence, Some(oldest_seq));
        assert_eq!(
            cold_ret.oldest_retained_offset_bytes,
            live_ret.oldest_retained_offset_bytes
        );
        let cold_loss = cold_ret
            .loss_marker
            .expect("restarted read must retain explicit loss marker");
        assert_eq!(cold_loss.reason, ScrollbackLossReason::RingWrapEviction);
        assert_eq!(cold_loss.dropped_records, live_ret.evicted_records);

        let expected: Vec<String> = (oldest_seq..15).map(|i| format!("line-{i:04}\n")).collect();
        let actual: Vec<String> = snapshot
            .records
            .iter()
            .map(|(_, bytes)| String::from_utf8(bytes.clone()).unwrap())
            .collect();
        assert_eq!(actual, expected);

        // Reopen StorageHandle and capture one more line; sequence advances monotonically.
        let reopened = StorageHandle::with_config(
            &db_path_str,
            StorageConfig::default().with_scrollback_mmap_cap_bytes(cap_bytes),
        )
        .await
        .expect("reopen storage handle");
        persist_captured_segment(
            &reopened,
            &make_delta(1, 15, "line-0015\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist post-restart line");
        let after_restart_pane = reopened
            .scrollback_mmap_pane_status(1)
            .expect("pane 1 status after restart");
        assert_eq!(after_restart_pane.retention.unwrap().next_sequence, 16);
        assert!(after_restart_pane.resized_on_open.is_none());
        reopened.shutdown().await.expect("shutdown reopened handle");

        let final_snap = read_linear_records(&bin_path, read_limits_for(&bin_path))
            .expect("read final snapshot");
        assert_eq!(final_snap.retention.unwrap().next_sequence, 16);
        assert_eq!(
            String::from_utf8(final_snap.records.last().unwrap().1.clone()).unwrap(),
            "line-0015\n"
        );
    });
}

#[test]
fn omitted_zero_and_explicit_limits_across_two_panes_plus_lower_cap_reopen_isolates_history() {
    run_async_test(async {
        // 1. Omitted `scrollback_mmap_cap_mb` defaults to 50 MiB across both panes.
        let omitted_dir = TempDir::new().expect("omitted tempdir");
        let omitted_db = omitted_dir.path().join("ft.db");
        let omitted_cfg: Config = toml::from_str("").expect("default config");
        assert_eq!(
            omitted_cfg.storage.effective_scrollback_mmap_policy().state,
            ScrollbackMmapPolicyState::Active
        );
        let omitted_storage = StorageHandle::with_config(
            &omitted_db.to_string_lossy(),
            StorageConfig::from(&omitted_cfg),
        )
        .await
        .expect("open omitted-cap storage");
        let omitted_status = omitted_storage.scrollback_mmap_status();
        assert_eq!(omitted_status.state, ScrollbackMmapBackendState::Active);
        assert_eq!(omitted_status.configured_cap_mb, Some(50));
        assert_eq!(omitted_status.effective_cap_bytes, Some(DEFAULT_CAP_BYTES));

        for pane_id in [1u64, 2u64] {
            omitted_storage
                .upsert_pane(make_pane(pane_id, None))
                .await
                .expect("upsert pane");
            persist_captured_segment(
                &omitted_storage,
                &make_delta(pane_id, 0, &format!("omitted-pane-{pane_id}\n")),
                MAX_PERSIST_SEGMENT_BYTES,
            )
            .await
            .expect("persist omitted segment");
        }
        let p1_bin = omitted_storage
            .scrollback_mmap_pane_status(1)
            .unwrap()
            .bin_path
            .unwrap();
        let p2_bin = omitted_storage
            .scrollback_mmap_pane_status(2)
            .unwrap()
            .bin_path
            .unwrap();
        assert_ne!(p1_bin, p2_bin);
        assert_eq!(
            fs::metadata(&p1_bin).unwrap().len(),
            HEADER_SIZE as u64 + DEFAULT_CAP_BYTES
        );
        assert_eq!(
            fs::metadata(&p2_bin).unwrap().len(),
            HEADER_SIZE as u64 + DEFAULT_CAP_BYTES
        );
        omitted_storage.shutdown().await.expect("shutdown omitted");

        // 2. Zero (`scrollback_mmap_cap_mb = 0`) explicitly disables ring persistence
        //    and NEVER substitutes the 50 MiB default.
        let zero_dir = TempDir::new().expect("zero tempdir");
        let zero_db = zero_dir.path().join("ft.db");
        let zero_cfg: Config =
            toml::from_str("[storage]\nscrollback_mmap_cap_mb = 0\n").expect("zero config");
        assert_eq!(
            zero_cfg.storage.effective_scrollback_mmap_policy().state,
            ScrollbackMmapPolicyState::Disabled
        );
        let zero_storage =
            StorageHandle::with_config(&zero_db.to_string_lossy(), StorageConfig::from(&zero_cfg))
                .await
                .expect("open zero-cap storage");
        let zero_status = zero_storage.scrollback_mmap_status();
        assert_eq!(zero_status.state, ScrollbackMmapBackendState::Disabled);
        assert_eq!(zero_status.configured_cap_mb, Some(0));
        assert_eq!(zero_status.effective_cap_bytes, None);
        assert!(zero_status.base_dir.is_none());
        assert!(zero_status.reason.is_some());

        for pane_id in [1u64, 2u64] {
            zero_storage
                .upsert_pane(make_pane(pane_id, None))
                .await
                .expect("upsert zero pane");
            persist_captured_segment(
                &zero_storage,
                &make_delta(pane_id, 0, &format!("zero-pane-{pane_id}\n")),
                MAX_PERSIST_SEGMENT_BYTES,
            )
            .await
            .expect("persist under zero cap");
            assert!(
                zero_storage.scrollback_mmap_pane_status(pane_id).is_none(),
                "disabled backend must not open per-pane writers"
            );
        }
        assert!(
            !zero_dir.path().join("scrollback").exists(),
            "scrollback_mmap_cap_mb = 0 must create zero scrollback directories or .bin files"
        );
        zero_storage.shutdown().await.expect("shutdown zero");

        // Direct builder check for zero unambiguity as well.
        let direct_zero = MmapScrollbackConfig::new(zero_dir.path(), "direct-zero").with_cap_mb(0);
        assert_eq!(direct_zero.cap_bytes, 0);
        assert!(matches!(
            MmapScrollback::open(direct_zero),
            Err(MmapScrollbackError::Disabled)
        ));

        // 3. Explicit limit across two panes, then lower the active limit and reopen.
        let resize_dir = TempDir::new().expect("resize tempdir");
        let resize_db = resize_dir.path().join("ft.db");
        let resize_db_str = resize_db.to_string_lossy().to_string();

        let high_storage = StorageHandle::with_config(
            &resize_db_str,
            StorageConfig::default().with_scrollback_mmap_cap_bytes(1024),
        )
        .await
        .expect("open high-cap storage");
        for pane_id in [10u64, 20u64] {
            high_storage
                .upsert_pane(make_pane(pane_id, None))
                .await
                .expect("upsert resize pane");
        }
        for seq in 0..8u64 {
            persist_captured_segment(
                &high_storage,
                &make_delta(10, seq, &format!("p10-{seq:02}\n")),
                MAX_PERSIST_SEGMENT_BYTES,
            )
            .await
            .expect("persist pane 10");
        }
        for seq in 0..3u64 {
            persist_captured_segment(
                &high_storage,
                &make_delta(20, seq, &format!("p20-{seq:02}\n")),
                MAX_PERSIST_SEGMENT_BYTES,
            )
            .await
            .expect("persist pane 20");
        }
        let pane10_bin = high_storage
            .scrollback_mmap_pane_status(10)
            .unwrap()
            .bin_path
            .unwrap();
        let pane20_bin = high_storage
            .scrollback_mmap_pane_status(20)
            .unwrap()
            .bin_path
            .unwrap();
        assert_ne!(pane10_bin, pane20_bin);
        high_storage.shutdown().await.expect("shutdown high-cap");

        // Reopen with a lower cap (240 bytes) and continue capturing on both panes.
        let low_storage = StorageHandle::with_config(
            &resize_db_str,
            StorageConfig::default().with_scrollback_mmap_cap_bytes(240),
        )
        .await
        .expect("reopen low-cap storage");
        assert_eq!(
            low_storage.scrollback_mmap_status().effective_cap_bytes,
            Some(240)
        );
        persist_captured_segment(
            &low_storage,
            &make_delta(10, 8, "p10-08\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist pane 10 post-shrink");
        persist_captured_segment(
            &low_storage,
            &make_delta(20, 3, "p20-03\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist pane 20 post-shrink");

        let p10_status = low_storage.scrollback_mmap_pane_status(10).unwrap();
        let p10_resize = p10_status
            .resized_on_open
            .expect("pane 10 must record resize summary");
        assert_eq!(p10_resize.previous_capacity_bytes, 1024);
        assert_eq!(p10_resize.new_capacity_bytes, 240);
        assert!(p10_resize.dropped_records > 0);
        assert!(p10_resize.preserved_records > 0);
        assert_eq!(p10_resize.preserved_records + p10_resize.dropped_records, 8);

        let p20_status = low_storage.scrollback_mmap_pane_status(20).unwrap();
        let p20_resize = p20_status
            .resized_on_open
            .expect("pane 20 must record resize summary");
        assert_eq!(p20_resize.previous_capacity_bytes, 1024);
        assert_eq!(p20_resize.new_capacity_bytes, 240);
        low_storage.shutdown().await.expect("shutdown low-cap");

        // Verify both files shrunk to HEADER_SIZE + 240 and stayed strictly isolated.
        assert_eq!(
            fs::metadata(&pane10_bin).unwrap().len(),
            HEADER_SIZE as u64 + 240
        );
        assert_eq!(
            fs::metadata(&pane20_bin).unwrap().len(),
            HEADER_SIZE as u64 + 240
        );

        let snap10 = read_linear_records(&pane10_bin, read_limits_for(&pane10_bin)).unwrap();
        let ret10 = snap10.retention.unwrap();
        assert_eq!(ret10.next_sequence, 9);
        let texts10: Vec<String> = snap10
            .records
            .iter()
            .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
            .collect();
        assert!(texts10.iter().all(|s| s.starts_with("p10-")));
        assert_eq!(texts10.last().map(String::as_str), Some("p10-08\n"));

        let snap20 = read_linear_records(&pane20_bin, read_limits_for(&pane20_bin)).unwrap();
        let ret20 = snap20.retention.unwrap();
        assert_eq!(ret20.next_sequence, 4);
        let texts20: Vec<String> = snap20
            .records
            .iter()
            .map(|(_, b)| String::from_utf8(b.clone()).unwrap())
            .collect();
        assert!(texts20.iter().all(|s| s.starts_with("p20-")));
        assert_eq!(texts20.last().map(String::as_str), Some("p20-03\n"));
    });
}

#[test]
fn redaction_runs_ahead_of_scrollback_ring_persistence_and_split_secret_fails_closed() {
    run_async_test(async {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("ft.db");

        let mut storage_cfg = StorageConfig::default().with_scrollback_mmap_cap_bytes(4096);
        storage_cfg.redaction_config = RedactionConfig {
            patterns: vec![r"CUSTOM_TOKEN_[0-9]{6}".to_string()],
            ..RedactionConfig::default()
        };
        let storage = StorageHandle::with_config(&db_path.to_string_lossy(), storage_cfg)
            .await
            .expect("open storage with custom redaction");

        for pane_id in [1u64, 2u64] {
            storage
                .upsert_pane(make_pane(pane_id, None))
                .await
                .expect("upsert pane");
        }

        // Built-in secret + custom operator secret must be masked BEFORE ring persistence.
        // Emit a gap boundary right after so `StreamingRedactor` flushes any tail
        // held past anchor substrings inside `[REDACTED]` (`AC`), also exercising
        // `RecordGap` -> `scrollback_rings.flush_pane`.
        let builtin_fixture = format!("{}{}", "sk-proj-", "abcdefghijklmnopqrstuvwxyz123456");
        let custom_fixture = format!("{}{}", "CUSTOM_TOKEN_", "987654");
        let custom_split_fixture = format!("{}{}", "CUSTOM_TOKEN_", "123456");
        let redaction_fixture_line =
            format!("output {builtin_fixture} and {custom_fixture} done\n");
        persist_captured_segment(
            &storage,
            &make_delta(1, 0, &redaction_fixture_line),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist redaction fixture line");
        storage
            .record_gap(1, "flush_redaction_boundary")
            .await
            .expect("record gap flush");

        let pane1_bin = storage
            .scrollback_mmap_pane_status(1)
            .expect("pane 1 status")
            .bin_path
            .expect("pane 1 bin path");

        // Confirm the redacted record is durable on disk with neither secret present.
        let snap_before_split =
            read_linear_records(&pane1_bin, read_limits_for(&pane1_bin)).expect("read pane 1");
        let text_before_split: String = snap_before_split
            .records
            .iter()
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert!(
            text_before_split.contains("[REDACTED]"),
            "expected [REDACTED] in {text_before_split:?}"
        );
        assert!(!text_before_split.contains(&builtin_fixture));
        assert!(!text_before_split.contains(&custom_fixture));

        // Trigger a split custom secret across two appends on pane 1 so `retained_tail_moved` fires.
        persist_captured_segment(
            &storage,
            &make_delta(1, 1, "split CUSTOM_TOKEN_"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist split prefix");
        persist_captured_segment(
            &storage,
            &make_delta(1, 2, "123456 end\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist split suffix");

        // Pane 1 must fail closed after retroactive split-secret scrub, while pane 2 stays active.
        let p1_after = storage.scrollback_mmap_pane_status(1).unwrap();
        assert_eq!(p1_after.state, ScrollbackMmapBackendState::Unavailable);
        assert!(p1_after.last_error.is_some());

        persist_captured_segment(
            &storage,
            &make_delta(2, 0, "pane-2-healthy\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("persist pane 2");
        assert_eq!(
            storage.scrollback_mmap_pane_status(2).unwrap().state,
            ScrollbackMmapBackendState::Active
        );

        storage.shutdown().await.expect("shutdown");

        // Verify raw bytes of pane 1's .bin file contain neither complete secret.
        let raw_bytes = fs::read(&pane1_bin).expect("read pane 1 raw bytes");
        let raw_lossy = String::from_utf8_lossy(&raw_bytes);
        assert!(!raw_lossy.contains(&builtin_fixture));
        assert!(!raw_lossy.contains(&custom_fixture));
        assert!(!raw_lossy.contains(&custom_split_fixture));
        assert!(raw_lossy.contains("[REDACTED]"));
    });
}

#[test]
fn unavailable_preflight_and_torn_wrap_file_fail_closed_without_inventing_continuity() {
    run_async_test(async {
        // 1. Oversized cap (> 1023 MiB) reports Unavailable BEFORE capture.
        let oversized_dir = TempDir::new().expect("oversized tempdir");
        let oversized_db = oversized_dir.path().join("ft.db");
        let oversized_storage = StorageHandle::with_config(
            &oversized_db.to_string_lossy(),
            StorageConfig::default().with_scrollback_mmap_cap_mb(2048),
        )
        .await
        .expect("open oversized-cap storage");
        let oversized_status = oversized_storage.scrollback_mmap_status();
        assert_eq!(
            oversized_status.state,
            ScrollbackMmapBackendState::Unavailable
        );
        assert_eq!(oversized_status.effective_cap_bytes, None);
        assert!(oversized_status.reason.is_some());
        oversized_storage
            .shutdown()
            .await
            .expect("shutdown oversized");

        // 2. Below-minimum cap (< MIN_CAP_BYTES) reports Unavailable BEFORE capture.
        let tiny_dir = TempDir::new().expect("tiny tempdir");
        let tiny_db = tiny_dir.path().join("ft.db");
        let tiny_storage = StorageHandle::with_config(
            &tiny_db.to_string_lossy(),
            StorageConfig::default().with_scrollback_mmap_cap_bytes(16),
        )
        .await
        .expect("open tiny-cap storage");
        let tiny_status = tiny_storage.scrollback_mmap_status();
        assert_eq!(tiny_status.state, ScrollbackMmapBackendState::Unavailable);
        assert_eq!(tiny_status.effective_cap_bytes, None);
        assert!(tiny_status.reason.is_some());
        tiny_storage.shutdown().await.expect("shutdown tiny");

        // 3. Unsafe scrollback directory (mode 0o777 and symlink on Unix) fails preflight BEFORE capture.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let unsafe_dir = TempDir::new().expect("unsafe tempdir");
            let unsafe_scrollback = unsafe_dir.path().join("scrollback");
            fs::create_dir(&unsafe_scrollback).expect("create scrollback dir");
            fs::set_permissions(&unsafe_scrollback, fs::Permissions::from_mode(0o777))
                .expect("set unsafe 0o777 mode");
            let unsafe_db = unsafe_dir.path().join("ft.db");
            let unsafe_storage = StorageHandle::with_config(
                &unsafe_db.to_string_lossy(),
                StorageConfig::default().with_scrollback_mmap_cap_bytes(4096),
            )
            .await
            .expect("open storage with unsafe scrollback dir");
            let unsafe_status = unsafe_storage.scrollback_mmap_status();
            assert_eq!(unsafe_status.state, ScrollbackMmapBackendState::Unavailable);
            assert!(unsafe_status.reason.is_some());
            unsafe_storage.shutdown().await.expect("shutdown unsafe");

            let symlink_dir = TempDir::new().expect("symlink tempdir");
            let real_target = symlink_dir.path().join("real_target");
            fs::create_dir(&real_target).expect("create real target");
            fs::set_permissions(&real_target, fs::Permissions::from_mode(0o700))
                .expect("set real target mode");
            std::os::unix::fs::symlink(&real_target, symlink_dir.path().join("scrollback"))
                .expect("create symlink scrollback dir");
            let symlink_db = symlink_dir.path().join("ft.db");
            let symlink_storage = StorageHandle::with_config(
                &symlink_db.to_string_lossy(),
                StorageConfig::default().with_scrollback_mmap_cap_bytes(4096),
            )
            .await
            .expect("open storage with symlink scrollback dir");
            let symlink_status = symlink_storage.scrollback_mmap_status();
            assert_eq!(
                symlink_status.state,
                ScrollbackMmapBackendState::Unavailable
            );
            assert!(symlink_status.reason.is_some());
            symlink_storage.shutdown().await.expect("shutdown symlink");
        }

        // 4. Crash at wrap (torn newer v2 state slot): bounded recovery with
        //    no stale payload exposure or invented continuity, and reopen
        //    reports pane 1 Unavailable while keeping pane 2 isolated & active.
        let crash_dir = TempDir::new().expect("crash tempdir");
        let crash_db = crash_dir.path().join("ft.db");
        let crash_db_str = crash_db.to_string_lossy().to_string();
        let cap_bytes = 240u64;

        let initial = StorageHandle::with_config(
            &crash_db_str,
            StorageConfig::default().with_scrollback_mmap_cap_bytes(cap_bytes),
        )
        .await
        .expect("open crash test storage");
        for pane_id in [1u64, 2u64] {
            initial
                .upsert_pane(make_pane(pane_id, None))
                .await
                .expect("upsert crash pane");
        }
        for seq in 0..8u64 {
            persist_captured_segment(
                &initial,
                &make_delta(1, seq, &format!("wrap-p1-{seq:02}\n")),
                MAX_PERSIST_SEGMENT_BYTES,
            )
            .await
            .expect("persist wrapped pane 1");
            persist_captured_segment(
                &initial,
                &make_delta(2, seq, &format!("wrap-p2-{seq:02}\n")),
                MAX_PERSIST_SEGMENT_BYTES,
            )
            .await
            .expect("persist wrapped pane 2");
        }
        let pane1_bin = initial
            .scrollback_mmap_pane_status(1)
            .unwrap()
            .bin_path
            .unwrap();
        let pane2_bin = initial
            .scrollback_mmap_pane_status(2)
            .unwrap()
            .bin_path
            .unwrap();
        initial.shutdown().await.expect("shutdown initial");

        // Locate the higher-epoch v2 state slot (offsets 88..152 and 152..216)
        // and tear its checksum/body to simulate a crash mid-state-publication at wrap.
        let mut raw = fs::read(&pane1_bin).expect("read pane 1 bin");
        let epoch0 = u64::from_le_bytes(raw[88 + 8..88 + 16].try_into().unwrap());
        let epoch1 = u64::from_le_bytes(raw[152 + 8..152 + 16].try_into().unwrap());
        let newer_slot_offset = if epoch1 > epoch0 { 152 } else { 88 };
        raw[newer_slot_offset + 32..newer_slot_offset + 64].fill(0xAA);
        fs::write(&pane1_bin, &raw).expect("write torn wrap state slot");
        let torn_bytes = fs::read(&pane1_bin).expect("snapshot torn bytes");

        // Cold recovery must fall back cleanly to the older authenticated slot.
        let recovered = read_linear_records(&pane1_bin, read_limits_for(&pane1_bin))
            .expect("recover torn wrap file");
        assert!(matches!(
            recovered.completeness,
            LinearRecordCompleteness::Incomplete {
                reason: LinearRecordTerminalReason::V2NewerStateInvalid,
                ..
            }
        ));
        assert!(!recovered.records.is_empty());
        assert!(
            recovered
                .records
                .iter()
                .all(|(_, b)| b.starts_with(b"wrap-p1-")),
            "recovered records must contain only authentic pane 1 payloads"
        );
        assert_eq!(
            fs::metadata(&pane1_bin).unwrap().len(),
            HEADER_SIZE as u64 + cap_bytes
        );

        // Reopen StorageHandle and capture on both panes: pane 1 must refuse
        // silent overwrite and report Unavailable; pane 2 stays Active.
        let reopened = StorageHandle::with_config(
            &crash_db_str,
            StorageConfig::default().with_scrollback_mmap_cap_bytes(cap_bytes),
        )
        .await
        .expect("reopen after torn wrap");
        persist_captured_segment(
            &reopened,
            &make_delta(1, 8, "after-crash-p1-08\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("SQLite capture still succeeds when pane 1 ring fails closed");
        persist_captured_segment(
            &reopened,
            &make_delta(2, 8, "after-crash-p2-08\n"),
            MAX_PERSIST_SEGMENT_BYTES,
        )
        .await
        .expect("pane 2 capture succeeds");

        let p1_status = reopened
            .scrollback_mmap_pane_status(1)
            .expect("pane 1 status");
        assert_eq!(p1_status.state, ScrollbackMmapBackendState::Unavailable);
        assert!(p1_status.last_error.is_some());
        assert_eq!(
            fs::read(&pane1_bin).unwrap(),
            torn_bytes,
            "torn pane 1 evidence file must remain untouched"
        );

        let p2_status = reopened
            .scrollback_mmap_pane_status(2)
            .expect("pane 2 status");
        assert_eq!(p2_status.state, ScrollbackMmapBackendState::Active);
        assert_eq!(p2_status.retention.unwrap().next_sequence, 9);

        let summary = reopened.scrollback_mmap_status();
        assert_eq!(summary.active_panes, 1);
        assert_eq!(summary.unavailable_panes, 1);

        reopened.shutdown().await.expect("shutdown reopened");

        let snap2 = read_linear_records(&pane2_bin, read_limits_for(&pane2_bin)).unwrap();
        assert_eq!(
            String::from_utf8(snap2.records.last().unwrap().1.clone()).unwrap(),
            "after-crash-p2-08\n"
        );
    });
}
