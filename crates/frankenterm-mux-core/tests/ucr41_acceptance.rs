//! Acceptance test suite for `Dicklesworthstone/frankenterm#163` (`UCR-41`).
//!
//! Exercises ONLY the public `frankenterm_mux_core` boundary:
//! 1. All 4 versioned `ft.mux-core-differential-fixture.v1` scenarios (split,
//!    resize, close, stale topology writes, crash between delivery & ACK,
//!    guardian crash + recovery, repeated input sequences, stream gap resync,
//!    denied input, slow renderer bounded queue).
//! 2. Bit-exact determinism across repeated independent runs.
//! 3. Direct validation of `#165`'s committed `ft.mux-delivery-trace.v1` fixture.
//! 4. Failing negative control proving tampered expectations fail with exact
//!    first divergence.
//! 5. Dependency-isolation check verifying Cargo.toml declares zero host
//!    runtime and zero VT parser dependencies and `#![forbid(unsafe_code)]`.

use frankenterm_mux_core::{
    DeliveryStage, MuxCoreDifferentialFixture, replay_differential_fixture,
    validate_host_delivery_trace_v1,
};
use std::path::PathBuf;

fn load_fixture(name: &str) -> (MuxCoreDifferentialFixture, Vec<u8>) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let raw = std::fs::read(&path).expect("fixture file must be readable");
    let parsed: MuxCoreDifferentialFixture =
        serde_json::from_slice(&raw).expect("fixture JSON must parse");
    (parsed, raw)
}

#[test]
fn ucr41_all_versioned_differential_fixtures_pass_and_are_deterministic() {
    let fixture_names = [
        "ucr41_split_resize_close_v1.json",
        "ucr41_stale_topology_and_denied_input_v1.json",
        "ucr41_crash_between_delivery_and_ack_v1.json",
        "ucr41_stream_gap_and_slow_renderer_v1.json",
    ];

    for name in fixture_names {
        let (fixture, raw) = load_fixture(name);
        let run1 = replay_differential_fixture(&fixture, &raw)
            .unwrap_or_else(|err| panic!("fixture {name} failed with error: {err}"));
        assert!(
            run1.passed,
            "fixture {name} diverged: {:?}",
            run1.first_divergence
        );

        // Second independent replay MUST produce bit-identical transcript and wire digests!
        let run2 = replay_differential_fixture(&fixture, &raw)
            .unwrap_or_else(|err| panic!("second replay of {name} failed: {err}"));
        assert_eq!(run1, run2, "fixture {name} must replay deterministically");
        assert_eq!(
            run1.observed_transcript_digest_hex.len(),
            64,
            "transcript digest must be 64-char SHA-256 hex"
        );
        assert_eq!(
            run1.observed_wire_digest_hex.len(),
            64,
            "wire digest must be 64-char SHA-256 hex"
        );
    }
}

#[test]
fn ucr41_failing_negative_control_detects_first_divergence() {
    let (mut fixture, raw) = load_fixture("ucr41_crash_between_delivery_and_ack_v1.json");
    // Corrupt expected PTY input SHA-256 to simulate a duplicate-keystroke divergence.
    fixture.expected.expected_pty_input_sha256_by_pane[0].1 = "0".repeat(64);
    let report = replay_differential_fixture(&fixture, &raw)
        .expect("negative control should return a structured divergence report");
    assert!(
        !report.passed,
        "negative control with wrong expected PTY input SHA-256 MUST fail"
    );
    let div = report
        .first_divergence
        .as_deref()
        .expect("negative control must report first_divergence");
    assert!(
        div.contains("PTY input SHA-256 mismatch"),
        "unexpected divergence message: {div}"
    );
}

#[test]
fn ucr41_portable_core_consumes_host_165_delivery_trace_fixture_without_host_deps() {
    let trace_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
        "../frankenterm-core/tests/fixtures/mux_delivery/production_delivery_recovery_v1.json",
    );
    let raw = std::fs::read_to_string(&trace_path)
        .expect("committed #165 ft.mux-delivery-trace.v1 fixture must exist");
    let summary = validate_host_delivery_trace_v1(&raw)
        .expect("portable mux core must validate #165 production trace fixture");
    assert_eq!(summary.schema_version, "ft.mux-delivery-trace.v1");
    assert!(summary.event_count >= 5);
    assert!(summary.bounded_queue_respected);
    assert!(summary.no_duplicate_input_bytes);
    assert!(summary.no_blind_replay_of_unresolved);
    assert!(summary.no_false_live_state);
    assert!(summary.observed_stages.contains(&DeliveryStage::Queued));
    assert!(summary.observed_stages.contains(&DeliveryStage::Applied));
    assert!(summary.observed_stages.contains(&DeliveryStage::Durable));
    assert!(summary.observed_stages.contains(&DeliveryStage::Unresolved));
}

#[test]
fn ucr41_dependency_manifest_excludes_host_runtime_and_vt_parser() {
    let cargo_toml_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let cargo_toml =
        std::fs::read_to_string(&cargo_toml_path).expect("Cargo.toml must be readable");
    let forbidden = [
        "tokio",
        "asupersync",
        "smol",
        "mio",
        "async-io",
        "promise",
        "vtparse",
        "vte",
        "frankenterm-term",
        "termwiz",
        "frankenterm-escape-parser",
        "frankenterm-surface",
        "portable-pty",
        "rusqlite",
        "mlua",
        "frankenterm-ssh",
        "libc",
        "nix",
        "rustix",
        "openssl",
    ];
    let allowed_deps = [
        "frankenterm-terminal-wire",
        "hex",
        "serde",
        "serde_json",
        "sha2",
        "thiserror",
    ];
    let mut in_deps = false;
    let mut declared_deps = Vec::new();
    for raw_line in cargo_toml.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_deps = matches!(
                line,
                "[dependencies]" | "[dev-dependencies]" | "[build-dependencies]"
            );
            continue;
        }
        if in_deps && let Some((lhs, _rhs)) = line.split_once('=') {
            let dep_key = lhs.trim().split('.').next().unwrap_or("").trim();
            if !dep_key.is_empty() {
                declared_deps.push(dep_key.to_owned());
            }
        }
    }
    assert!(
        !declared_deps.is_empty(),
        "Cargo.toml dependency parser must find declared dependencies"
    );
    for dep in &declared_deps {
        assert!(
            allowed_deps.contains(&dep.as_str()),
            "unexpected dependency '{dep}' in portable frankenterm-mux-core Cargo.toml (allowed: {allowed_deps:?})"
        );
        assert!(
            !forbidden.contains(&dep.as_str()),
            "portable frankenterm-mux-core Cargo.toml must NOT depend on '{dep}'"
        );
    }

    let lib_rs_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
    let lib_rs = std::fs::read_to_string(&lib_rs_path).expect("src/lib.rs must be readable");
    assert!(
        lib_rs.contains("#![forbid(unsafe_code)]"),
        "frankenterm-mux-core must enforce #![forbid(unsafe_code)]"
    );
}
