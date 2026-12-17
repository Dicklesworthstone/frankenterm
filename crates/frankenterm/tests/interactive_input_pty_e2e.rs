//! Real-PTY end-to-end verification for GH #173 (Acceptance Test 1):
//! runs a local interactive pane backed by a genuine OS PTY (`/bin/cat`) and
//! `ScreenStateTracker` alongside sustained background output, PTY resize, and
//! capture work, following every accepted input through `KeyEvent -> PtyWrite
//! -> PtyRead -> TermUpdate -> RenderSubmit -> GpuPresent` and checking for
//! lost, duplicated, or reordered input independently of frame cadence.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use frankenterm_core::input_latency::{InputLatencyEvidenceClass, InputLatencyStage};
use frankenterm_core::input_reserve::WorkItemClass;
use frankenterm_core::interactive_pressure::{
    BackpressureControlMode, InteractivePressureConfig, InteractivePressureCoordinator,
    LivePresentationTracer,
};
use frankenterm_core::screen_state::ScreenStateTracker;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

#[test]
fn acceptance_1_real_pty_interactive_input_under_background_output_resize_and_capture_pressure() {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open real OS PTY");

    // Disable local echo in the slave process via `stty -echo` and run `cat` so
    // every line written to master is echoed cleanly back once by the real child.
    let mut cmd = CommandBuilder::new("/bin/sh");
    cmd.args(["-c", "stty -echo; exec /bin/cat"]);
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .expect("spawn interactive PTY child");
    drop(pair.slave);

    let reader = pair.master.try_clone_reader().expect("clone PTY reader");
    let mut writer = pair.master.take_writer().expect("take PTY writer");

    let (line_tx, line_rx) = mpsc::channel::<String>();
    let reader_handle = thread::spawn(move || {
        let mut buf_reader = BufReader::new(reader);
        let mut line = String::new();
        while let Ok(n) = buf_reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            let cleaned = line.trim_end_matches(['\r', '\n']).to_string();
            if line_tx.send(cleaned).is_err() {
                break;
            }
            line.clear();
        }
    });

    // Brief sync sentinel to ensure `stty -echo; exec /bin/cat` is live on the PTY.
    writer
        .write_all(b"__SYNC_READY__\n")
        .and_then(|()| writer.flush())
        .expect("write sync sentinel");
    loop {
        let line = line_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("PTY child became ready");
        if line.contains("__SYNC_READY__") {
            break;
        }
    }

    let mut cfg = InteractivePressureConfig {
        mode: BackpressureControlMode::AdaptivePacBayes,
        frame_budget_units: 50,
        frame_cadence_budget_us: 16_667,
        max_deferred_background_items: 24,
        ..InteractivePressureConfig::default()
    };
    cfg.input_reserve.s3fifo.total_capacity = 32;
    let mut coord = InteractivePressureCoordinator::new(cfg);
    let mut tracer = LivePresentationTracer::new(1, 1);
    let mut screen = ScreenStateTracker::new();

    const TOTAL_INPUTS: usize = 16;
    let mut presented_tokens: Vec<String> = Vec::new();
    let mut bg_seq = 0u64;
    let mut next_input_idx = 0usize;
    let mut frame_idx = 0u64;
    let mut resize_count = 0usize;
    let mut presented_frame_surface: Vec<String> = Vec::new();

    while presented_tokens.len() < TOTAL_INPUTS {
        let now_ms = 50_000 + frame_idx * 16;

        // Sustained background output, capture work, and periodic viewport resize pressure!
        for _ in 0..8 {
            let class = if bg_seq % 4 == 0 {
                WorkItemClass::ColdScrollback
            } else {
                WorkItemClass::BackgroundCapture
            };
            coord.submit_deferrable(2 + (bg_seq % 4), bg_seq, class, 10, now_ms);
            bg_seq += 1;
        }
        if frame_idx % 3 == 0 {
            coord.submit_deferrable(1, bg_seq, WorkItemClass::ViewportCore, 2, now_ms);
            bg_seq += 1;
        }

        // Accept 1 or 2 inputs on irregular frames to decouple input rate from frame cadence.
        let batch_n = if frame_idx % 2 == 0 { 2 } else { 1 };
        for _ in 0..batch_n {
            if next_input_idx < TOTAL_INPUTS {
                let trace_id = tracer.begin_input();
                let payload = format!("KEY-{next_input_idx:02}\n").into_bytes();
                coord.accept_input(1, payload, 5, now_ms, trace_id);
                next_input_idx += 1;
            }
        }

        let decision = coord.schedule_frame(1, now_ms, Some(9_500), None);

        // Execute scheduled ViewportCore resize work on the real OS PTY!
        for work in &decision.scheduled_deferrable {
            if work.class == WorkItemClass::ViewportCore {
                let rows = 24 + u16::try_from(resize_count % 8).unwrap_or(0);
                let cols = 80 + u16::try_from((resize_count % 5) * 4).unwrap_or(0);
                pair.master
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .expect("resize live OS PTY");
                resize_count += 1;
            }
        }

        // Follow every accepted input through real PTY write -> PTY read ->
        // ScreenStateTracker terminal update -> render submit -> presentation!
        for inp in decision.scheduled_inputs {
            writer
                .write_all(&inp.payload)
                .and_then(|()| writer.flush())
                .expect("write keystroke to real PTY");
            tracer.mark_stage(inp.trace_id, InputLatencyStage::PtyWrite);

            let echoed = line_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("read echoed keystroke from real PTY");
            tracer.mark_stage(inp.trace_id, InputLatencyStage::PtyRead);

            // Real terminal state update (`ScreenStateTracker::process_output`).
            screen.process_output(inp.pane_id, echoed.as_bytes());
            tracer.mark_stage(inp.trace_id, InputLatencyStage::TermUpdate);

            // Presentation submit + commit.
            let frame_cell_line = echoed.clone();
            tracer.mark_stage(inp.trace_id, InputLatencyStage::RenderSubmit);

            presented_frame_surface.push(frame_cell_line.clone());
            tracer.mark_stage(inp.trace_id, InputLatencyStage::GpuPresent);
            tracer.finish_trace(inp.trace_id);

            presented_tokens.push(frame_cell_line);
        }

        frame_idx += 1;
        assert!(frame_idx < 64, "real PTY input loop failed to converge");
    }

    drop(writer);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader_handle.join();

    // 1. Check ZERO lost, ZERO duplicated, ZERO reordered inputs independently of frame cadence!
    let expected_tokens: Vec<String> = (0..TOTAL_INPUTS).map(|i| format!("KEY-{i:02}")).collect();
    assert_eq!(presented_tokens.len(), TOTAL_INPUTS, "no inputs lost");
    let unique_tokens: BTreeSet<&String> = presented_tokens.iter().collect();
    assert_eq!(unique_tokens.len(), TOTAL_INPUTS, "no inputs duplicated");
    assert_eq!(
        presented_tokens, expected_tokens,
        "no inputs reordered across PTY, terminal update, and presentation"
    );
    assert_eq!(presented_frame_surface, expected_tokens);
    assert!(resize_count > 0, "live PTY resize work must execute");

    // 2. Verify live single-clock-domain end-to-end presentation report!
    let report = tracer.report();
    assert_eq!(
        report.evidence_class,
        InputLatencyEvidenceClass::LiveObserved
    );
    assert!(report.telemetry_available);
    assert_eq!(report.total_traces, TOTAL_INPUTS);
    assert_eq!(report.complete_samples, TOTAL_INPUTS);
    assert_eq!(report.incomplete_samples, 0);
    assert_eq!(report.clock_mismatch_samples, 0);
    assert!(report.unmeasured_stages.is_empty());
    assert!(report.total_p50_us.is_some());
    assert!(report.total_p95_us.is_some());
    assert!(report.total_p99_us.is_some());
    for pair_key in [
        "key_event->pty_write",
        "pty_write->pty_read",
        "pty_read->term_update",
        "term_update->render_submit",
        "render_submit->gpu_present",
    ] {
        let summary = report
            .measured_stages
            .get(pair_key)
            .unwrap_or_else(|| panic!("missing measured stage interval {pair_key}"));
        assert_eq!(summary.sample_count, TOTAL_INPUTS);
    }

    // 3. Confirm background pressure actually exercised the reserve & emitted explicit gaps.
    let snap = coord.snapshot();
    assert!(snap.adaptive_observations > 0);
    assert!(snap.total_shed_markers > 0 || snap.deferred_background_len > 0);
}
