//! Reproducible UCR-17 downstream consumer binary for `Dicklesworthstone/frankenterm#162`.
//!
//! Demonstrates consuming the public `frankenterm-robot-contracts` library interface
//! without host session discovery, ambient databases, or wall-clock reads:
//! 1. Replays all 4 pinned UCR-17 fixtures against caller-supplied `MemoryJournal`,
//!    `DynamicPolicyPort`, and `DeterministicClock`.
//! 2. When compiled with `frankensqlite-journal` (default), replays the hidden-output
//!    and secret-redaction transcript on a persistent on-disk `FrankenSqliteJournal`,
//!    closes and reopens the journal to prove restart persistence + cursor survival,
//!    verifies zero raw secrets on disk, and proves byte-for-byte wire JSON parity
//!    against the in-memory replay.
//! 3. Supports `--failing-control` to inject a deliberate wait-elapsed mismatch and
//!    verify non-zero exit with exact `first_divergence` reporting.

use frankenterm_robot_contracts::{
    CONTRACT_VERSION, FixtureCaseResult, catalog_digest_sha256, pinned_ucr17_fixtures,
    replay_fixture_on_journal, verify_all_pinned_fixtures,
};
use serde::Serialize;
use std::process::ExitCode;

#[derive(Debug, Serialize)]
struct ConsumerReport {
    schema: &'static str,
    contract_version: &'static str,
    schema_catalog_sha256: String,
    failing_control: bool,
    frankensqlite_journal_enabled: bool,
    passed: usize,
    failed: usize,
    unrun: usize,
    first_divergence: Option<String>,
    replay_command: &'static str,
    cases: Vec<FixtureCaseResult>,
}

#[cfg(feature = "frankensqlite-journal")]
fn run_frankensqlite_restart_case(expected_memory_wire_digest: &str) -> FixtureCaseResult {
    use frankenterm_robot_contracts::{
        DeterministicClock, DynamicPolicyPort, FrankenSqliteJournal, JournalPort,
        PortableRobotEngine, sha256_hex,
    };

    let fixtures = pinned_ucr17_fixtures();
    let fixture = &fixtures[1]; // ucr17_hidden_output_and_secret_redaction_v1
    let fixture_digest = fixture.digest_sha256();
    let case_id = "ucr17_frankensqlite_restart_parity_v1".to_owned();

    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => {
            return FixtureCaseResult {
                fixture_id: case_id,
                fixture_digest_sha256: fixture_digest,
                steps_executed: 0,
                passed: false,
                expected_summary:
                    "persistent FrankenSqliteJournal survives restart with byte-identical wire JSON"
                        .to_owned(),
                observed_summary: format!("tempdir creation failed: {err}"),
                first_divergence: Some(format!("tempdir error: {err}")),
                observed_wire_digest_sha256: String::new(),
            };
        }
    };
    let db_path = dir.path().join("ucr17_journal.fsqlite3");

    // Phase 1: open, seed panes + records, commit consumer cursor, then drop (simulate restart).
    {
        let journal = match FrankenSqliteJournal::open(&db_path) {
            Ok(j) => j,
            Err(err) => {
                return FixtureCaseResult {
                    fixture_id: case_id,
                    fixture_digest_sha256: fixture_digest,
                    steps_executed: 0,
                    passed: false,
                    expected_summary: "persistent FrankenSqliteJournal opens and seeds".to_owned(),
                    observed_summary: format!("open failed: {err}"),
                    first_divergence: Some(format!("open error: {err}")),
                    observed_wire_digest_sha256: String::new(),
                };
            }
        };
        for pane in &fixture.panes {
            if let Err(err) = journal.upsert_pane(pane.clone()) {
                return FixtureCaseResult {
                    fixture_id: case_id,
                    fixture_digest_sha256: fixture_digest,
                    steps_executed: 0,
                    passed: false,
                    expected_summary: "seed panes".to_owned(),
                    observed_summary: format!("upsert_pane failed: {err}"),
                    first_divergence: Some(err.to_string()),
                    observed_wire_digest_sha256: String::new(),
                };
            }
        }
        for rec in &fixture.records {
            if let Err(err) = journal.append_record(rec.clone()) {
                return FixtureCaseResult {
                    fixture_id: case_id,
                    fixture_digest_sha256: fixture_digest,
                    steps_executed: 0,
                    passed: false,
                    expected_summary: "seed records".to_owned(),
                    observed_summary: format!("append_record failed: {err}"),
                    first_divergence: Some(err.to_string()),
                    observed_wire_digest_sha256: String::new(),
                };
            }
        }
        if let Err(err) =
            journal.commit_cursor("frankenos.ucr17.consumer", 2, fixture.initial_clock_ms + 25)
        {
            return FixtureCaseResult {
                fixture_id: case_id,
                fixture_digest_sha256: fixture_digest,
                steps_executed: 0,
                passed: false,
                expected_summary: "commit cursor".to_owned(),
                observed_summary: format!("commit_cursor failed: {err}"),
                first_divergence: Some(err.to_string()),
                observed_wire_digest_sha256: String::new(),
            };
        }
    }

    // Phase 2: reopen after restart, verify persisted cursor & replay identically.
    let reopened = match FrankenSqliteJournal::open(&db_path) {
        Ok(j) => j,
        Err(err) => {
            return FixtureCaseResult {
                fixture_id: case_id,
                fixture_digest_sha256: fixture_digest,
                steps_executed: 0,
                passed: false,
                expected_summary: "reopen FrankenSqliteJournal after restart".to_owned(),
                observed_summary: format!("reopen failed: {err}"),
                first_divergence: Some(err.to_string()),
                observed_wire_digest_sha256: String::new(),
            };
        }
    };
    let cursor = reopened
        .read_cursor("frankenos.ucr17.consumer")
        .ok()
        .flatten();
    if cursor != Some(2) {
        return FixtureCaseResult {
            fixture_id: case_id,
            fixture_digest_sha256: fixture_digest,
            steps_executed: 0,
            passed: false,
            expected_summary: "cursor persisted as Some(2)".to_owned(),
            observed_summary: format!("observed cursor {cursor:?}"),
            first_divergence: Some(format!("cursor mismatch after restart: {cursor:?}")),
            observed_wire_digest_sha256: String::new(),
        };
    }

    // Run a quick state check on reopened journal to verify pane metadata survived.
    let engine = PortableRobotEngine::new(
        reopened.clone(),
        DynamicPolicyPort::new(fixture.initial_policy.clone()),
        DeterministicClock::new(fixture.initial_clock_ms + 50),
    );
    let state_env = engine.execute_state(&fixture.caller);
    if !state_env.ok || state_env.data.as_ref().map_or(0, Vec::len) != 1 {
        return FixtureCaseResult {
            fixture_id: case_id,
            fixture_digest_sha256: fixture_digest,
            steps_executed: 1,
            passed: false,
            expected_summary: "1 persisted pane visible after restart".to_owned(),
            observed_summary: format!("state envelope ok={}", state_env.ok),
            first_divergence: Some("pane metadata lost across restart".to_owned()),
            observed_wire_digest_sha256: sha256_hex(
                serde_json::to_string(&state_env)
                    .unwrap_or_default()
                    .as_bytes(),
            ),
        };
    }

    // Replay the exact fixture against the reopened journal (idempotent re-seed).
    let mut replay_res = replay_fixture_on_journal(fixture, reopened, false);
    replay_res.fixture_id = case_id;
    if replay_res.passed && replay_res.observed_wire_digest_sha256 != expected_memory_wire_digest {
        replay_res.passed = false;
        let msg = format!(
            "wire JSON digest mismatch vs MemoryJournal: expected {expected_memory_wire_digest}, observed {}",
            replay_res.observed_wire_digest_sha256
        );
        replay_res.observed_summary.clone_from(&msg);
        replay_res.first_divergence = Some(msg);
    } else if replay_res.passed {
        "reopened FrankenSqliteJournal matches MemoryJournal byte for byte + cursor Some(2)"
            .clone_into(&mut replay_res.expected_summary);
        replay_res.observed_summary = format!(
            "{} steps matched MemoryJournal wire digest {} with cursor Some(2)",
            replay_res.steps_executed, replay_res.observed_wire_digest_sha256
        );
    }
    replay_res
}

fn main() -> ExitCode {
    let failing_control = std::env::args().any(|a| a == "--failing-control");
    let base = verify_all_pinned_fixtures(failing_control);

    let mut cases = base.cases;
    let mut passed = base.passed;
    let mut failed = base.failed;
    let unrun = base.unrun;
    let mut first_divergence = base.first_divergence;

    #[cfg(feature = "frankensqlite-journal")]
    let fsql_enabled = {
        let expected_digest = cases
            .get(1)
            .map(|c| c.observed_wire_digest_sha256.clone())
            .unwrap_or_default();
        let restart_case = run_frankensqlite_restart_case(&expected_digest);
        if restart_case.passed {
            passed = passed.saturating_add(1);
        } else {
            failed = failed.saturating_add(1);
            if first_divergence.is_none() {
                first_divergence.clone_from(&restart_case.first_divergence);
            }
        }
        cases.push(restart_case);
        true
    };
    #[cfg(not(feature = "frankensqlite-journal"))]
    let fsql_enabled = false;

    let report = ConsumerReport {
        schema: "ft.ucr17-consumer-report.v1",
        contract_version: CONTRACT_VERSION,
        schema_catalog_sha256: catalog_digest_sha256(),
        failing_control,
        frankensqlite_journal_enabled: fsql_enabled,
        passed,
        failed,
        unrun,
        first_divergence,
        replay_command: "cargo run --locked -p frankenterm-robot-contracts --example ucr17_consumer",
        cases,
    };

    let json = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned());
    println!("{json}");

    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
