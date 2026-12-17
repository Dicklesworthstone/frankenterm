//! Acceptance test suite for `Dicklesworthstone/frankenterm#162` (UCR-17):
//! portable robot schemas, deterministic wait predicates, redaction invariants,
//! injected OS journal/policy/clock ports, and pure-Rust FrankenSQLite restart parity.

use frankenterm_robot_contracts::{
    CallerIdentity, DeterministicClock, DynamicPolicyPort, JournalPort, JournalRecord,
    MemoryJournal, PINNED_ROBOT_SCHEMAS, PaneDescriptor, PolicySnapshot, PortableRobotEngine,
    SCHEMA_ENVELOPE, SCHEMA_GET_TEXT, SCHEMA_SEARCH, SCHEMA_SEND, SCHEMA_STATE, SCHEMA_WAIT_FOR,
    SensitivityTier, WaitPredicateSpec, WaitRequest, error_codes, pinned_redaction_vectors,
    pinned_ucr17_fixtures, replay_fixture_on_journal, verify_all_pinned_fixtures,
};
use std::collections::BTreeSet;

fn compile_schema(raw: &str) -> jsonschema::Validator {
    let val: serde_json::Value = serde_json::from_str(raw).expect("valid embedded schema JSON");
    jsonschema::draft202012::new(&val).expect("valid Draft 2020-12 JSON schema")
}

fn assert_valid(validator: &jsonschema::Validator, value: &serde_json::Value, label: &str) {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| format!("{e}"))
        .collect();
    assert!(
        errors.is_empty(),
        "schema validation failed for {label}: {errors:?}\npayload={value}"
    );
}

#[test]
fn embedded_manifest_forbids_host_discovery_and_c_sqlite() {
    let manifest = include_str!("../Cargo.toml");
    let forbidden = [
        "rusqlite",
        "libsqlite3-sys",
        "frankenterm-core",
        "frankenterm-client",
        "frankenterm-mux",
        "portable-pty",
        "procinfo",
        "wezterm-",
        "mux =",
        "mux.",
    ];
    for needle in forbidden {
        assert!(
            !manifest.contains(needle),
            "frankenterm-robot-contracts/Cargo.toml must not depend on forbidden host/C-SQLite crate '{needle}'"
        );
    }
    assert_eq!(PINNED_ROBOT_SCHEMAS.len(), 7);
}

#[test]
fn all_emitted_envelopes_validate_against_pinned_draft_2020_12_schemas() {
    let v_envelope = compile_schema(SCHEMA_ENVELOPE.raw_json);
    let v_state = compile_schema(SCHEMA_STATE.raw_json);
    let v_get_text = compile_schema(SCHEMA_GET_TEXT.raw_json);
    let v_wait_for = compile_schema(SCHEMA_WAIT_FOR.raw_json);
    let v_send = compile_schema(SCHEMA_SEND.raw_json);
    let v_search = compile_schema(SCHEMA_SEARCH.raw_json);

    let journal = MemoryJournal::new();
    journal
        .upsert_pane(PaneDescriptor {
            pane_id: 7,
            pane_uuid: Some("uuid-pane-7".to_owned()),
            tab_id: 1,
            window_id: 1,
            domain: "frankenos".to_owned(),
            title: Some("builder".to_owned()),
            cwd: Some("/workspace".to_owned()),
            observed: true,
            ignore_reason: None,
        })
        .expect("upsert pane");
    journal
        .append_record(JournalRecord {
            ordinal: 0,
            event_id: "ev-schema-1".to_owned(),
            pane_id: 7,
            sequence: 1,
            occurred_at_ms: 1_700_000_000_000,
            visible_at_ms: 1_700_000_000_000,
            sensitivity: SensitivityTier::T1Standard,
            hidden: false,
            text: "DEPLOY_OK status=200".to_owned(),
        })
        .expect("append record");

    let caller = CallerIdentity::robot("frankenos.schema.tester");
    let policy = DynamicPolicyPort::new(PolicySnapshot::default());
    let clock = DeterministicClock::new(1_700_000_000_000);
    let engine = PortableRobotEngine::new(journal, policy, clock);

    // 1. state
    let state_val = serde_json::to_value(engine.execute_state(&caller)).expect("json");
    assert_valid(&v_envelope, &state_val, "state envelope");
    assert_valid(&v_state, &state_val["data"], "state data");

    // 2. get-text
    let get_text_val =
        serde_json::to_value(engine.execute_get_text(&caller, 7, 10, false)).expect("json");
    assert_valid(&v_envelope, &get_text_val, "get-text envelope");
    assert_valid(&v_get_text, &get_text_val["data"], "get-text data");

    // 3. wait-for (match + timeout)
    let wait_match = serde_json::to_value(engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Substring {
                needle: "DEPLOY_OK".to_owned(),
            },
            timeout_ms: 100,
            poll_interval_ms: 25,
        },
    ))
    .expect("json");
    assert_valid(&v_envelope, &wait_match, "wait-for match envelope");
    assert_valid(&v_wait_for, &wait_match["data"], "wait-for match data");

    let wait_timeout = serde_json::to_value(engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Regex {
                pattern: "^NEVER_MATCH$".to_owned(),
            },
            timeout_ms: 50,
            poll_interval_ms: 25,
        },
    ))
    .expect("json");
    assert_valid(&v_envelope, &wait_timeout, "wait-for timeout envelope");
    assert_valid(&v_wait_for, &wait_timeout["data"], "wait-for timeout data");

    // 4. send + chained wait-for
    let send_val = serde_json::to_value(engine.execute_send(
        &caller,
        7,
        "echo READY",
        Some(&WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Substring {
                needle: "READY".to_owned(),
            },
            timeout_ms: 50,
            poll_interval_ms: 25,
        }),
    ))
    .expect("json");
    assert_valid(&v_envelope, &send_val, "send envelope");
    assert_valid(&v_send, &send_val["data"], "send data");

    // 5. search
    let search_val = serde_json::to_value(engine.execute_search(&caller, "DEPLOY_OK", Some(7), 5))
        .expect("json");
    assert_valid(&v_envelope, &search_val, "search envelope");
    assert_valid(&v_search, &search_val["data"], "search data");

    // 6. Error envelopes (pane_not_found, invalid_args, fts_query_error, policy_denied, require_approval)
    let err_not_found =
        serde_json::to_value(engine.execute_get_text(&caller, 999, 5, false)).expect("json");
    assert_valid(&v_envelope, &err_not_found, "pane_not_found envelope");
    assert_eq!(
        err_not_found["error_code"].as_str(),
        Some(error_codes::PANE_NOT_FOUND)
    );

    let err_invalid = serde_json::to_value(engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 7,
            predicate: WaitPredicateSpec::Regex {
                pattern: "[unclosed".to_owned(),
            },
            timeout_ms: 10,
            poll_interval_ms: 5,
        },
    ))
    .expect("json");
    assert_valid(&v_envelope, &err_invalid, "invalid_args envelope");
    assert_eq!(
        err_invalid["error_code"].as_str(),
        Some(error_codes::INVALID_ARGS)
    );

    let err_search =
        serde_json::to_value(engine.execute_search(&caller, "   ", None, 10)).expect("json");
    assert_valid(&v_envelope, &err_search, "fts_query_error envelope");
    assert_eq!(
        err_search["error_code"].as_str(),
        Some(error_codes::FTS_QUERY_ERROR)
    );

    engine.policy().update(PolicySnapshot {
        allowed_panes: Some(BTreeSet::from([7])),
        require_send_approval: true,
        ..PolicySnapshot::default()
    });
    let err_approval =
        serde_json::to_value(engine.execute_send(&caller, 7, "rm -rf /", None)).expect("json");
    assert_valid(&v_envelope, &err_approval, "require_approval envelope");
    assert_eq!(
        err_approval["error_code"].as_str(),
        Some(error_codes::REQUIRE_APPROVAL)
    );

    engine.policy().update(PolicySnapshot {
        allowed_panes: Some(BTreeSet::new()),
        ..PolicySnapshot::default()
    });
    let err_denied =
        serde_json::to_value(engine.execute_get_text(&caller, 7, 5, false)).expect("json");
    assert_valid(&v_envelope, &err_denied, "policy_denied envelope");
    assert_eq!(
        err_denied["error_code"].as_str(),
        Some(error_codes::POLICY_DENIED)
    );
}

#[test]
fn hidden_and_redacted_output_never_satisfies_wait_or_leaks_into_errors() {
    let probe_key = [
        "sk-",
        "ant-",
        "api03-",
        "ucr17errleak0123456789abcdef0123456789ab",
    ]
    .concat();
    let hidden_canary = "HIDDEN_CHANNEL_COMPLETION_MARKER_555";

    let journal = MemoryJournal::new();
    journal
        .upsert_pane(PaneDescriptor {
            pane_id: 42,
            pane_uuid: None,
            tab_id: 1,
            window_id: 1,
            domain: "frankenos".to_owned(),
            title: Some("secret-pane".to_owned()),
            cwd: None,
            observed: true,
            ignore_reason: None,
        })
        .expect("upsert");
    journal
        .append_record(JournalRecord {
            ordinal: 0,
            event_id: "ev-hide".to_owned(),
            pane_id: 42,
            sequence: 1,
            occurred_at_ms: 5_000,
            visible_at_ms: 5_000,
            sensitivity: SensitivityTier::T1Standard,
            hidden: true,
            text: format!("probe={probe_key} {hidden_canary}"),
        })
        .expect("append hidden");

    let caller = CallerIdentity::robot("frankenos.redaction.check");
    let policy = DynamicPolicyPort::new(PolicySnapshot {
        denied_reason: Some(format!("denied while holding {probe_key}")),
        ..PolicySnapshot::default()
    });
    let clock = DeterministicClock::new(5_000);
    let engine = PortableRobotEngine::new(journal, policy, clock);

    // Policy error must scrub any secret in reason and never mention hidden text.
    let denied_wire = serde_json::to_string(&engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 42,
            predicate: WaitPredicateSpec::Substring {
                needle: hidden_canary.to_owned(),
            },
            timeout_ms: 20,
            poll_interval_ms: 10,
        },
    ))
    .expect("json");
    assert!(!denied_wire.contains(&probe_key));
    assert!(!denied_wire.contains(hidden_canary));

    // Invalid regex containing a secret must scrub the error message.
    let bad_regex_wire = serde_json::to_string(&engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 42,
            predicate: WaitPredicateSpec::Regex {
                pattern: format!("({probe_key}"),
            },
            timeout_ms: 20,
            poll_interval_ms: 10,
        },
    ))
    .expect("json");
    assert!(!bad_regex_wire.contains(&probe_key));

    // Allow access; wait on hidden_canary via regex MUST time out and never leak.
    engine.policy().update(PolicySnapshot::default());
    let wait_env = engine.execute_wait_for(
        &caller,
        &WaitRequest {
            pane_id: 42,
            predicate: WaitPredicateSpec::Regex {
                pattern: "HIDDEN_CHANNEL_COMPLETION_MARKER_[0-9]+".to_owned(),
            },
            timeout_ms: 30,
            poll_interval_ms: 15,
        },
    );
    let wait_wire = serde_json::to_string(&wait_env).expect("json");
    assert!(wait_env.ok);
    assert_eq!(wait_env.data.as_ref().map(|d| d.matched), Some(false));
    assert_eq!(
        wait_env
            .data
            .as_ref()
            .and_then(|d| d.evidence.as_ref())
            .map(|e| e.hidden_records_excluded),
        Some(1)
    );
    assert!(!wait_wire.contains(&probe_key));
    assert!(!wait_wire.contains(hidden_canary));

    assert_eq!(pinned_redaction_vectors().len(), 4);
}

#[test]
fn pinned_fixtures_pass_and_failing_control_reports_first_divergence() {
    let ok_report = verify_all_pinned_fixtures(false);
    assert_eq!(ok_report.passed, 4);
    assert_eq!(ok_report.failed, 0);
    assert_eq!(ok_report.unrun, 0);
    assert!(ok_report.first_divergence.is_none());

    let fail_report = verify_all_pinned_fixtures(true);
    assert_eq!(fail_report.passed, 3);
    assert_eq!(fail_report.failed, 1);
    assert_eq!(fail_report.unrun, 0);
    let div = fail_report
        .first_divergence
        .as_deref()
        .expect("expected failing control divergence");
    assert!(div.contains("elapsed_ms mismatch"), "got {div}");
}

#[cfg(feature = "frankensqlite-journal")]
#[test]
fn frankensqlite_journal_survives_restart_matches_memory_byte_for_byte_and_redacts_on_disk() {
    use frankenterm_robot_contracts::FrankenSqliteJournal;

    let fixtures = pinned_ucr17_fixtures();
    let dir = tempfile::tempdir().expect("tempdir");

    for (idx, fixture) in fixtures.iter().enumerate() {
        let mem_res = replay_fixture_on_journal(fixture, MemoryJournal::new(), false);
        assert!(
            mem_res.passed,
            "MemoryJournal failed {}: {:?}",
            fixture.fixture_id, mem_res.first_divergence
        );

        let db_path = dir.path().join(format!("fixture_{idx}.fsqlite3"));
        let fsql = FrankenSqliteJournal::open(&db_path).expect("open FrankenSqliteJournal");
        let fsql_res = replay_fixture_on_journal(fixture, fsql, false);
        assert!(
            fsql_res.passed,
            "FrankenSqliteJournal failed {}: {:?}",
            fixture.fixture_id, fsql_res.first_divergence
        );
        assert_eq!(
            mem_res.observed_wire_digest_sha256, fsql_res.observed_wire_digest_sha256,
            "MemoryJournal vs FrankenSqliteJournal wire JSON diverged on {}",
            fixture.fixture_id
        );
    }

    // Explicitly verify restart persistence, cursor monotonicity, and zero raw probes on disk
    // for fixture 2 (ucr17_hidden_output_and_secret_redaction_v1).
    let probe_anthropic = [
        "sk-",
        "ant-",
        "api03-",
        "ucr17probe0123456789abcdef0123456789abcd",
    ]
    .concat();
    let probe_github = ["ghp_", "ucr17probe0123456789abcdefghijkl0123"].concat();
    let db_path = dir.path().join("fixture_1.fsqlite3");

    // Verify raw file bytes on disk contain SQLite magic and ZERO raw redacted patterns.
    let raw_bytes = std::fs::read(&db_path).expect("read fsqlite3 file");
    assert!(raw_bytes.starts_with(b"SQLite format 3\0"));
    let contains_bytes = |haystack: &[u8], needle: &[u8]| {
        haystack
            .windows(needle.len())
            .any(|window| window.eq(needle))
    };
    assert!(
        !contains_bytes(&raw_bytes, probe_anthropic.as_bytes()),
        "raw Anthropic probe leaked onto disk!"
    );
    assert!(
        !contains_bytes(&raw_bytes, probe_github.as_bytes()),
        "raw GitHub probe leaked onto disk!"
    );

    // Commit cursor, drop, reopen, verify cursor survived and regression is rejected.
    {
        let j = FrankenSqliteJournal::open(&db_path).expect("open for cursor");
        j.commit_cursor("ucr17.restart.consumer", 2, 1_700_000_010_500)
            .expect("commit cursor 2");
    }
    let reopened = FrankenSqliteJournal::open(&db_path).expect("reopen after restart");
    assert_eq!(
        reopened
            .read_cursor("ucr17.restart.consumer")
            .expect("read cursor"),
        Some(2)
    );
    assert!(
        reopened
            .commit_cursor("ucr17.restart.consumer", 1, 1_700_000_010_600)
            .is_err(),
        "cursor regression must fail closed after restart"
    );

    // Re-run fixture 2 against reopened journal (idempotent) and verify identical digest.
    let mem_res = replay_fixture_on_journal(&fixtures[1], MemoryJournal::new(), false);
    let reopened_res = replay_fixture_on_journal(&fixtures[1], reopened, false);
    assert!(reopened_res.passed);
    assert_eq!(
        mem_res.observed_wire_digest_sha256,
        reopened_res.observed_wire_digest_sha256
    );
}
