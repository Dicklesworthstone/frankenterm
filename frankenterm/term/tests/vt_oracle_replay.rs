//! Host-only legacy terminal oracle verification & fixture emission test
//! (`Dicklesworthstone/frankenterm#166`).
//!
//! Runs the real `frankenterm-term` engine (kept strictly on the host side,
//! separate from the portable `frankenterm-vt-fixtures` consumer) to:
//! 1. Replay every committed portable VT differential fixture across multiple
//!    chunk boundaries (`whole`, `single_byte`, `fixed_*`, `split_offsets_*`)
//!    and across real mid-stream `TerminalCheckpointV3` -> `InertTerminal` ->
//!    live recovery, requiring bit-identical canonical states.
//! 2. Verify `GridEngine::Page` matches `GridEngine::Legacy` across the real
//!    session suite.
//! 3. Verify documented legacy divergences carry valid `ddmin`-minimized
//!    discrepancies.
//! 4. Verify a negative control (tampered fixture expectation) fails with a
//!    concrete `expected_match_diff`.
//!
//! To regenerate the committed JSON fixture bundles from the live legacy oracle:
//! `FT_EMIT_VT_FIXTURES=1 cargo test -p frankenterm-term --features use_serde --test vt_oracle_replay`

use frankenterm_term::config::GridEngine;
use frankenterm_term::oracle_replay::HostOracleReplayAdapter;
use frankenterm_vt_fixtures::{
    diff_canonical_states, verify_bundle_json, CaseDisposition, VtFixtureBundle,
};
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("frankenterm/term parent")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn portable_fixtures_dir() -> PathBuf {
    repo_root().join("crates/frankenterm-vt-fixtures/fixtures")
}

fn conformance_dir() -> PathBuf {
    repo_root().join("fixtures/conformance")
}

fn emit_or_compare_bundle(filename: &str, generated: &VtFixtureBundle) {
    let dir = portable_fixtures_dir();
    let path = dir.join(filename);
    let encoded =
        serde_json::to_string_pretty(generated).expect("serialize generated VT fixture bundle");
    let encoded_with_nl = format!("{}\n", encoded);

    if std::env::var_os("FT_EMIT_VT_FIXTURES").is_some() {
        std::fs::create_dir_all(&dir).expect("create portable fixtures dir");
        std::fs::write(&path, encoded_with_nl.as_bytes()).expect("write portable fixture JSON");
    }

    let raw = std::fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "committed portable fixture {} missing ({}); run with FT_EMIT_VT_FIXTURES=1 to emit: {}",
            path.display(),
            filename,
            err
        )
    });

    // Portable verifier check (zero host logic).
    let report = verify_bundle_json(&raw)
        .unwrap_or_else(|err| panic!("portable verifier rejected {}: {}", filename, err));
    assert_eq!(
        report.failed, 0,
        "portable verifier reported failures in {}: {:?}",
        filename, report.first_divergence
    );
    assert_eq!(report.unrun, 0);

    let committed: VtFixtureBundle =
        serde_json::from_slice(&raw).expect("parse committed VT fixture bundle");
    assert_eq!(
        committed.cases.len(),
        generated.cases.len(),
        "case count drift in {}",
        filename
    );

    // Verify every committed case against the live legacy oracle across ALL
    // chunk plans and checkpoint recovery.
    let oracle = HostOracleReplayAdapter::new_legacy();
    for committed_case in &committed.cases {
        let audit = oracle.verify_case(committed_case).unwrap_or_else(|err| {
            panic!(
                "live legacy oracle failed case '{}' in {}: {}",
                committed_case.case_id, filename, err
            )
        });
        assert!(
            audit.expected_match_diff.is_none(),
            "committed fixture '{}' in {} drifted from live legacy oracle:\n{}",
            committed_case.case_id,
            filename,
            audit.expected_match_diff.unwrap_or_default()
        );
        if committed_case.disposition == CaseDisposition::DocumentedDivergence {
            let disc = committed_case
                .minimized_discrepancy
                .as_ref()
                .expect("documented divergence must retain minimized_discrepancy");
            assert!(
                disc.minimized_input_bytes < disc.original_input_bytes,
                "ddmin must strictly shrink documented divergence '{}' ({} -> {})",
                committed_case.case_id,
                disc.original_input_bytes,
                disc.minimized_input_bytes
            );
        }
    }

    // Confirm exact structural equality with freshly generated bundle.
    assert_eq!(
        &committed, generated,
        "committed {} differs from freshly emitted legacy oracle bundle",
        filename
    );
}

#[test]
fn host_legacy_oracle_matches_committed_real_sessions_across_chunks_and_checkpoints() {
    let oracle = HostOracleReplayAdapter::new_legacy();
    let generated = oracle
        .build_real_sessions_bundle()
        .expect("build real sessions bundle from legacy oracle");
    assert!(
        generated.cases.len() >= 8,
        "expected real sessions + documented divergences"
    );
    emit_or_compare_bundle("vt_real_sessions_core_v1.json", &generated);

    // Also prove GridEngine::Page agrees with GridEngine::Legacy across all
    // real session cases (defined matches AND documented divergences).
    let page_oracle = HostOracleReplayAdapter::with_grid_engine(GridEngine::Page);
    for case in &generated.cases {
        let audit = page_oracle.verify_case(case).unwrap_or_else(|err| {
            panic!("GridEngine::Page failed case '{}': {}", case.case_id, err)
        });
        assert!(
            audit.expected_match_diff.is_none(),
            "GridEngine::Page diverged from Legacy on '{}':\n{}",
            case.case_id,
            audit.expected_match_diff.unwrap_or_default()
        );
    }
}

#[test]
fn host_legacy_oracle_matches_committed_vttest_pinned_corpus_across_chunks() {
    let oracle = HostOracleReplayAdapter::new_legacy();
    let generated = oracle
        .build_vttest_pinned_bundle(&conformance_dir())
        .expect("build pinned vttest corpus bundle");
    assert_eq!(generated.cases.len(), 5);
    assert_eq!(generated.denominator.pinned_public_total, 410);
    assert_eq!(generated.denominator.pinned_public_pass, 397);
    assert_eq!(generated.denominator.pinned_public_xfail, 13);
    emit_or_compare_bundle("vt_vttest_pinned_corpus_v1.json", &generated);
}

#[test]
fn host_oracle_negative_control_catches_tampered_expected_state() {
    let oracle = HostOracleReplayAdapter::new_legacy();
    let mut bundle = oracle
        .build_real_sessions_bundle()
        .expect("build real sessions bundle");
    let first_case = &mut bundle.cases[0];
    first_case.expected.cursor.x = first_case.expected.cursor.x.saturating_add(7);
    let audit = oracle
        .verify_case(first_case)
        .expect("tampered expected state should still run oracle and return diff");
    let diff = audit
        .expected_match_diff
        .expect("tampered cursor MUST produce an expected_match_diff");
    assert!(
        diff.contains("cursor mismatch"),
        "expected cursor mismatch in diff, got: {}",
        diff
    );
    // Double-check diff_canonical_states directly as well.
    let direct = diff_canonical_states(&first_case.expected, &audit.observed_state)
        .expect("direct diff must be Some");
    assert!(direct.contains("cursor mismatch"));
}
