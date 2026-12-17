//! Portable `ft robot` schemas, deterministic wait predicates, redaction
//! fixtures, and injected OS journal/policy/clock contracts for FrankenOS
//! (`Dicklesworthstone/frankenterm#162` / UCR-17 / Bead `ft-fos-ucr-17-miq`).
//!
//! # Embedded Graph Guarantees
//! - `#![forbid(unsafe_code)]`
//! - Zero host session discovery (`mux`, `frankenterm-client`, `portable-pty`, `procinfo`)
//! - Zero bundled C SQLite (`rusqlite` / `libsqlite3-sys`)
//! - Optional `frankensqlite-journal` feature (enabled by default) backs durable
//!   journals with pure-Rust `frankenterm-frankensqlite` (`fsqlite = "=0.5.1"`,
//!   single `asupersync = "=0.6.2"` closure).

#![forbid(unsafe_code)]

pub mod engine;
pub mod envelope;
pub mod fixtures;
pub mod ports;
pub mod schemas;
pub mod wait_predicates;

pub use engine::PortableRobotEngine;
pub use envelope::{
    CONTRACT_VERSION, GetTextData, PaneStateData, ROBOT_ENVELOPE_SCHEMA_VERSION,
    RobotResponseEnvelope, SearchData, SearchHitData, SendData, SendWaitSummary, WaitEvidence,
    WaitForData, error_codes,
};
pub use fixtures::{
    FixtureCaseResult, FixtureStep, FixtureVerificationReport, ROBOT_CONTRACT_FIXTURE_SCHEMA,
    RobotContractFixture, pinned_ucr17_fixtures, replay_fixture_on_journal,
    verify_all_pinned_fixtures,
};
#[cfg(feature = "frankensqlite-journal")]
pub use ports::FrankenSqliteJournal;
pub use ports::{
    CallerIdentity, ClockPort, DeterministicClock, DynamicPolicyPort, JournalPort, JournalRecord,
    MemoryJournal, PaneDescriptor, PolicyDecision, PolicyPort, PolicySnapshot, PortError,
    SensitivityTier,
};
pub use schemas::{
    PINNED_ROBOT_SCHEMAS, PinnedRobotSchema, SCHEMA_ENVELOPE, SCHEMA_EVENTS, SCHEMA_GET_TEXT,
    SCHEMA_SEARCH, SCHEMA_SEND, SCHEMA_STATE, SCHEMA_WAIT_FOR, catalog_digest_sha256,
    pinned_schema_by_name, pinned_schema_digest_sha256, sha256_hex,
};
pub use wait_predicates::{
    CompiledWaitPredicate, FilteredRecords, RedactionFilter, RedactionFixtureVector,
    WaitPredicateSpec, WaitRequest, pinned_redaction_vectors,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_schema_catalog_is_complete_and_valid_json() {
        assert_eq!(PINNED_ROBOT_SCHEMAS.len(), 7);
        for schema in PINNED_ROBOT_SCHEMAS {
            let parsed: serde_json::Value =
                serde_json::from_str(schema.raw_json).expect("valid schema JSON");
            assert_eq!(parsed["$id"].as_str(), Some(schema.schema_id));
            assert_eq!(pinned_schema_by_name(schema.name), Some(*schema));
            assert_eq!(pinned_schema_digest_sha256(*schema).len(), 64);
        }
        assert_eq!(catalog_digest_sha256().len(), 64);
    }

    #[test]
    fn pinned_redaction_vectors_prevent_secret_or_hidden_wait_satisfaction() {
        let filter = RedactionFilter::new();
        let allow_t1 = PolicyDecision::Allow {
            max_sensitivity: SensitivityTier::T1Standard,
            redact_output: true,
        };
        for vec in pinned_redaction_vectors() {
            let rec = JournalRecord {
                ordinal: 0,
                event_id: vec.fixture_id.clone(),
                pane_id: 1,
                sequence: 1,
                occurred_at_ms: 1_000,
                visible_at_ms: 1_000,
                sensitivity: vec.sensitivity,
                hidden: vec.hidden,
                text: vec.raw_input.clone(),
            };
            let visible = filter.filter_record(&rec, &allow_t1);
            for forbidden in &vec.forbidden_substrings {
                let pred = WaitPredicateSpec::Substring {
                    needle: forbidden.clone(),
                }
                .compile()
                .expect("compile predicate");
                let matched = visible
                    .as_ref()
                    .is_some_and(|(txt, _)| pred.matches_visible_text(txt));
                assert_eq!(
                    matched, vec.expected_wait_match_on_secret,
                    "vector {} violated non-satisfaction invariant",
                    vec.fixture_id
                );
                if let Some((txt, _)) = &visible {
                    assert!(
                        !txt.contains(forbidden.as_str()),
                        "vector {} leaked forbidden substring into visible text",
                        vec.fixture_id
                    );
                }
            }
            if let Some(marker) = &vec.expected_safe_marker {
                let (txt, _) = visible.expect("visible redacted line expected");
                assert!(txt.contains(marker.as_str()));
            } else {
                assert!(visible.is_none());
            }
        }
    }

    #[test]
    fn pinned_ucr17_fixtures_pass_and_failing_control_diverges() {
        let report = verify_all_pinned_fixtures(false);
        assert_eq!(report.passed, 4);
        assert_eq!(report.failed, 0);
        assert_eq!(report.unrun, 0);
        assert!(report.first_divergence.is_none());

        let failing = verify_all_pinned_fixtures(true);
        assert_eq!(failing.failed, 1);
        assert!(failing.first_divergence.is_some());
    }
}
