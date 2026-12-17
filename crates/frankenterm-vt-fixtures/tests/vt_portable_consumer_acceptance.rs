//! Portable consumer acceptance tests for `Dicklesworthstone/frankenterm#166`.
//!
//! Runs completely independently of `frankenterm-term`, host windowing, native
//! text shapers, Lua, SSH, and bundled SQLite.

use frankenterm_vt_fixtures::{
    CaseDisposition, VtFixtureBundle, verify_bundle, verify_bundle_json,
};
use std::path::PathBuf;

fn load_fixture_bytes(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "portable VT fixture {} must be readable: {err}",
            path.display()
        )
    })
}

#[test]
fn portable_consumer_verifies_all_committed_vt_fixture_bundles_deterministically() {
    for name in [
        "vt_real_sessions_core_v1.json",
        "vt_vttest_pinned_corpus_v1.json",
    ] {
        let raw = load_fixture_bytes(name);
        let run1 = verify_bundle_json(&raw)
            .unwrap_or_else(|err| panic!("bundle {name} failed verification: {err}"));
        assert_eq!(
            run1.failed, 0,
            "bundle {name} reported failures: {:?}",
            run1.first_divergence
        );
        assert_eq!(run1.unrun, 0);
        assert!(run1.first_divergence.is_none());
        assert_eq!(run1.pinned_public_total, 410);
        assert_eq!(run1.pinned_public_pass, 397);
        assert_eq!(run1.pinned_public_xfail, 13);
        assert_eq!(run1.profile_audits_checked, 3);

        let run2 = verify_bundle_json(&raw).expect("second verification pass must succeed");
        assert_eq!(
            run1, run2,
            "bundle {name} verification must be deterministic"
        );
    }

    let real_raw = load_fixture_bytes("vt_real_sessions_core_v1.json");
    let real_bundle: VtFixtureBundle =
        serde_json::from_slice(&real_raw).expect("parse real bundle");
    let checkpoint_cases = real_bundle
        .cases
        .iter()
        .filter(|c| c.checkpoint_recovery_required)
        .count();
    assert!(
        checkpoint_cases >= 5,
        "expected >=5 real sessions exercising checkpoint recovery, found {checkpoint_cases}"
    );
    let documented_divs = real_bundle
        .cases
        .iter()
        .filter(|c| c.disposition == CaseDisposition::DocumentedDivergence)
        .count();
    assert!(
        documented_divs >= 3,
        "expected >=3 documented legacy divergences with ddmin reproducers, found {documented_divs}"
    );
    for case in &real_bundle.cases {
        if case.disposition == CaseDisposition::DocumentedDivergence {
            let disc = case
                .minimized_discrepancy
                .as_ref()
                .expect("documented divergence must retain minimized_discrepancy");
            assert!(
                disc.minimized_input_bytes <= disc.original_input_bytes,
                "minimized input must be <= original input for {}",
                case.case_id
            );
        }
    }
}

#[test]
fn portable_consumer_negative_control_detects_tampered_state_and_responses() {
    let raw = load_fixture_bytes("vt_real_sessions_core_v1.json");
    let mut bundle: VtFixtureBundle = serde_json::from_slice(&raw).expect("parse bundle");

    // Tamper with expected cursor without resealing canonical digest.
    bundle.cases[0].expected.cursor.x = bundle.cases[0].expected.cursor.x.saturating_add(3);
    let report = verify_bundle(&bundle, &raw).expect("verification must return structured report");
    assert_eq!(report.failed, 1);
    let div = report
        .first_divergence
        .as_deref()
        .expect("negative control must report first_divergence");
    assert!(
        div.contains("state_digest_hex mismatch"),
        "unexpected divergence: {div}"
    );
}

#[test]
fn portable_consumer_manifest_excludes_host_windowing_fonts_lua_ssh_sqlite_and_legacy_term() {
    let cargo_toml =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .expect("Cargo.toml must be readable");
    let allowed = ["hex", "serde", "serde_json", "sha2", "thiserror"];
    let mut in_deps = false;
    let mut declared = Vec::new();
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
        if in_deps && let Some((lhs, _)) = line.split_once('=') {
            let key = lhs.trim().split('.').next().unwrap_or("").trim();
            if !key.is_empty() {
                declared.push(key.to_owned());
            }
        }
    }
    assert!(!declared.is_empty());
    for dep in &declared {
        assert!(
            allowed.contains(&dep.as_str()),
            "forbidden dependency '{dep}' in portable frankenterm-vt-fixtures Cargo.toml (allowed: {allowed:?})"
        );
    }

    let lib_rs =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
            .expect("src/lib.rs must be readable");
    assert!(
        lib_rs.contains("#![forbid(unsafe_code)]"),
        "frankenterm-vt-fixtures must enforce #![forbid(unsafe_code)]"
    );
}
