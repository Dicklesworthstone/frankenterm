//! Reproducible consumer example exercising ONLY the public
//! `frankenterm_mux_core` interface (`FrankenOS UCR-41` / `#163`).
//!
//! Usage:
//!   cargo run --locked -p frankenterm-mux-core --example ucr41_consumer
//!   cargo run --locked -p frankenterm-mux-core --example ucr41_consumer -- --failing-control

use frankenterm_mux_core::{
    DifferentialRunReport, HostDeliveryTraceSummary, MuxCoreDifferentialFixture,
    replay_differential_fixture, validate_host_delivery_trace_v1,
};
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Serialize)]
struct ConsumerReport {
    contract: &'static str,
    mode: &'static str,
    passed: usize,
    failed: usize,
    unrun: usize,
    differential_fixtures: Vec<DifferentialRunReport>,
    host_delivery_trace_v1: Option<HostDeliveryTraceSummary>,
}

fn fixture_paths() -> Vec<PathBuf> {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    vec![
        base.join("ucr41_split_resize_close_v1.json"),
        base.join("ucr41_stale_topology_and_denied_input_v1.json"),
        base.join("ucr41_crash_between_delivery_and_ack_v1.json"),
        base.join("ucr41_stream_gap_and_slow_renderer_v1.json"),
    ]
}

fn main() -> ExitCode {
    let failing_control = std::env::args().any(|arg| arg == "--failing-control");
    let mut reports = Vec::new();
    let mut passed: usize = 0;
    let mut failed: usize = 0;
    let unrun: usize = 0;

    for (idx, path) in fixture_paths().into_iter().enumerate() {
        let raw = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("failed to read fixture {}: {err}", path.display());
                return ExitCode::FAILURE;
            }
        };
        let mut fixture: MuxCoreDifferentialFixture = match serde_json::from_slice(&raw) {
            Ok(decoded) => decoded,
            Err(err) => {
                eprintln!("failed to parse fixture {}: {err}", path.display());
                return ExitCode::FAILURE;
            }
        };
        if failing_control && idx == 0 {
            // Intentional negative control: perturb expected final topology revision
            // so the consumer must detect and report the exact first divergence.
            fixture.expected.expected_final_topology_revision = fixture
                .expected
                .expected_final_topology_revision
                .saturating_add(99);
        }
        match replay_differential_fixture(&fixture, &raw) {
            Ok(report) => {
                if report.passed {
                    passed += 1;
                } else {
                    failed += 1;
                }
                reports.push(report);
            }
            Err(err) => {
                eprintln!("fixture {} errored: {err}", fixture.fixture_id);
                failed += 1;
            }
        }
    }

    // Cross-validate the committed #165 host production trace fixture without
    // linking frankenterm-core or any host runtime.
    let host_trace_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "../frankenterm-core/tests/fixtures/mux_delivery/production_delivery_recovery_v1.json",
    );
    let host_trace_summary = match std::fs::read_to_string(&host_trace_path) {
        Ok(raw_json) => match validate_host_delivery_trace_v1(&raw_json) {
            Ok(summary) => {
                passed += 1;
                Some(summary)
            }
            Err(err) => {
                eprintln!("host delivery trace validation failed: {err}");
                failed += 1;
                None
            }
        },
        Err(err) => {
            eprintln!(
                "failed to read host trace fixture {}: {err}",
                host_trace_path.display()
            );
            failed += 1;
            None
        }
    };

    let summary = ConsumerReport {
        contract: "FrankenOS UCR-41 (frankenterm-mux-core)",
        mode: if failing_control {
            "failing_control"
        } else {
            "acceptance"
        },
        passed,
        failed,
        unrun,
        differential_fixtures: reports,
        host_delivery_trace_v1: host_trace_summary,
    };

    match serde_json::to_string_pretty(&summary) {
        Ok(json) => println!("{json}"),
        Err(err) => {
            eprintln!("failed to encode consumer report: {err}");
            return ExitCode::FAILURE;
        }
    }

    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
