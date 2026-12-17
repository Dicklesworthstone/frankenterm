//! Reproducible portable VT differential fixture consumer (`#166`).
//!
//! Compiles and runs with ZERO host windowing, native text/font libraries,
//! Lua, SSH, bundled SQLite, image decoding, or `frankenterm-term` dependencies.
//!
//! Usage:
//!   cargo run --locked -p frankenterm-vt-fixtures --example vt_fixture_consumer
//!   cargo run --locked -p frankenterm-vt-fixtures --example vt_fixture_consumer -- --failing-control

use frankenterm_vt_fixtures::{
    BundleVerificationReport, VtFixtureBundle, verify_bundle, verify_bundle_json,
};
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Serialize)]
struct ConsumerSummary {
    contract: &'static str,
    mode: &'static str,
    bundles_checked: usize,
    passed_cases: usize,
    failed_cases: usize,
    documented_divergences: usize,
    unsupported_cases: usize,
    unrun_cases: usize,
    pinned_public_total: usize,
    pinned_public_pass: usize,
    pinned_public_xfail: usize,
    reports: Vec<BundleVerificationReport>,
}

fn fixture_paths() -> Vec<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    vec![
        dir.join("vt_real_sessions_core_v1.json"),
        dir.join("vt_vttest_pinned_corpus_v1.json"),
    ]
}

fn main() -> ExitCode {
    let failing_control = std::env::args().any(|arg| arg == "--failing-control");
    let mut reports = Vec::new();
    let mut passed_cases = 0_usize;
    let mut failed_cases = 0_usize;
    let mut documented_divergences = 0_usize;
    let mut unsupported_cases = 0_usize;
    let unrun_cases = 0_usize;
    let mut pinned_public_total = 0_usize;
    let mut pinned_public_pass = 0_usize;
    let mut pinned_public_xfail = 0_usize;

    for (idx, path) in fixture_paths().into_iter().enumerate() {
        let raw = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("failed to read {}: {err}", path.display());
                return ExitCode::FAILURE;
            }
        };
        let report = if failing_control && idx == 0 {
            let mut decoded: VtFixtureBundle = match serde_json::from_slice(&raw) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("failed to parse {}: {err}", path.display());
                    return ExitCode::FAILURE;
                }
            };
            // Intentional negative control: tamper with expected cursor without
            // resealing the canonical SHA-256 digest so the portable consumer
            // must detect and report the exact first divergence.
            decoded.cases[0].expected.cursor.x =
                decoded.cases[0].expected.cursor.x.saturating_add(5);
            match verify_bundle(&decoded, &raw) {
                Ok(rep) => rep,
                Err(err) => {
                    eprintln!("negative control error on {}: {err}", path.display());
                    return ExitCode::FAILURE;
                }
            }
        } else {
            match verify_bundle_json(&raw) {
                Ok(rep) => rep,
                Err(err) => {
                    eprintln!("portable verification error on {}: {err}", path.display());
                    return ExitCode::FAILURE;
                }
            }
        };

        passed_cases += report.passed;
        failed_cases += report.failed;
        documented_divergences += report.documented_divergences;
        unsupported_cases += report.unsupported;
        pinned_public_total = report.pinned_public_total;
        pinned_public_pass = report.pinned_public_pass;
        pinned_public_xfail = report.pinned_public_xfail;
        reports.push(report);
    }

    let summary = ConsumerSummary {
        contract: "FrankenOS #166 Portable VT Differential Consumer (frankenterm-vt-fixtures)",
        mode: if failing_control {
            "failing_control"
        } else {
            "acceptance"
        },
        bundles_checked: reports.len(),
        passed_cases,
        failed_cases,
        documented_divergences,
        unsupported_cases,
        unrun_cases,
        pinned_public_total,
        pinned_public_pass,
        pinned_public_xfail,
        reports,
    };

    match serde_json::to_string_pretty(&summary) {
        Ok(json) => println!("{json}"),
        Err(err) => {
            eprintln!("failed to serialize summary: {err}");
            return ExitCode::FAILURE;
        }
    }

    if failed_cases == 0 && unrun_cases == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
