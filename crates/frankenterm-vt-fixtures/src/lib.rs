//! Portable, dependency-isolated VT differential fixture contract, verifier,
//! `ddmin` minimizer, and build-profile unsafe/native dependency audit for
//! FrankenTerm (`Dicklesworthstone/frankenterm#166`).
//!
//! # Isolation Guarantee
//!
//! This crate enforces `#![forbid(unsafe_code)]` and depends ONLY on pure-Rust
//! serialization and hashing primitives (`hex`, `serde`, `serde_json`, `sha2`,
//! `thiserror`). It never links host windowing, native text/font libraries,
//! Lua, SSH, bundled SQLite, image decoders, or `frankenterm-term`.

#![forbid(unsafe_code)]

pub mod schema;
pub mod verifier;

pub use schema::{
    CaseDisposition, ChunkPlanSpec, CorpusDenominatorSummary, KnownDisagreement,
    MinimizedDiscrepancy, ProfileDependencyAudit, SelectionQuery, SelectionResult,
    UnsupportedCorpusItem, VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION, VT_PROFILE_AUDIT_SCHEMA_VERSION,
    VtCanonicalState, VtCaseCategory, VtCellAttrs, VtCellRun, VtCursorSnapshot, VtDifferentialCase,
    VtFixtureBundle, VtGeometry, VtInputEvent, VtModesSnapshot, VtResponseSnapshot, VtRowSnapshot,
    VtScrollbackSnapshot, sha256_hex,
};
pub use verifier::{
    BundleVerificationReport, CaseVerificationOutcome, VtFixtureError, diff_canonical_states,
    minimize_discrepancy_bytes, verify_bundle, verify_bundle_json,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_plan_splits_deterministically_and_reconstructs_exact_bytes() {
        let payload = b"\x1b[31mhello \xe6\x97\xa5\xe6\x9c\xac\x1b[0m";
        let plans = [
            ChunkPlanSpec::Whole,
            ChunkPlanSpec::SingleByte,
            ChunkPlanSpec::Fixed { size: 3 },
            ChunkPlanSpec::SplitAtOffsets {
                offsets: vec![1, 2, 7, 12, 13, 15, 999],
            },
        ];
        for plan in plans {
            let chunks = plan.split_bytes(payload);
            assert!(chunks.iter().all(|c| !c.is_empty()));
            let joined: Vec<u8> = chunks.into_iter().flatten().copied().collect();
            assert_eq!(
                joined,
                payload,
                "plan {} must preserve exact bytes",
                plan.label()
            );
        }
    }

    #[test]
    fn ddmin_reaches_exact_minimal_failing_subsequence() {
        let stream = b"prefix\x1b[?1049hmiddle-noise\x80suffix";
        let min = minimize_discrepancy_bytes(stream, |slice| slice.contains(&0x80));
        assert_eq!(min, vec![0x80]);

        let min_seq = minimize_discrepancy_bytes(stream, |slice| {
            slice.windows(8).any(|w| w == b"\x1b[?1049h")
        });
        assert_eq!(min_seq, b"\x1b[?1049h");
    }

    #[test]
    fn canonical_state_digest_detects_single_field_mutation() {
        let mut state = VtCanonicalState {
            geometry: VtGeometry {
                rows: 4,
                cols: 20,
                scrollback_limit: 16,
            },
            visible_rows: vec![VtRowSnapshot {
                wrapped: false,
                line_bits: "normal".to_owned(),
                text: "hello".to_owned(),
                runs: Vec::new(),
            }],
            cursor: VtCursorSnapshot {
                x: 5,
                y: 0,
                shape: "Default".to_owned(),
                visibility: "Visible".to_owned(),
            },
            scrollback: VtScrollbackSnapshot {
                retained_total_rows: 4,
                scrollback_only_rows: 0,
                window_rows: Vec::new(),
                all_scrollback_digest_hex: sha256_hex(b""),
            },
            selections: vec![SelectionResult {
                query_id: "q1".to_owned(),
                extracted_text: Some("hello".to_owned()),
                resolved_stable_row: None,
                resolved_col: None,
            }],
            responses: VtResponseSnapshot::from_bytes(b"\x1b[?65;4;18;22;52c"),
            modes: VtModesSnapshot {
                alt_screen_active: false,
                title: String::new(),
                entries: vec![("auto_wrap".to_owned(), "true".to_owned())],
            },
            state_digest_hex: String::new(),
        };
        let digest = state
            .seal_digest()
            .expect("digest computation must succeed");
        assert_eq!(digest.len(), 64);

        let mut tampered = state.clone();
        tampered.cursor.x = 6;
        let diff = diff_canonical_states(&state, &tampered)
            .expect("mutated cursor must produce explicit diff");
        assert!(diff.contains("cursor mismatch"), "diff: {diff}");
        assert_ne!(
            tampered.compute_digest_hex().expect("recompute"),
            state.state_digest_hex
        );
    }
}
