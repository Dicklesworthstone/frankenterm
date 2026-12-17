//! Pinned UCR-17 deterministic transcript, wait-boundary, policy-change,
//! redaction, and restart-persistence fixtures + verifier with failing control.

use crate::engine::PortableRobotEngine;
use crate::envelope::CONTRACT_VERSION;
use crate::ports::{
    CallerIdentity, ClockPort, DeterministicClock, DynamicPolicyPort, JournalPort, JournalRecord,
    MemoryJournal, PaneDescriptor, PolicySnapshot, SensitivityTier,
};
use crate::schemas::{catalog_digest_sha256, sha256_hex};
use crate::wait_predicates::{WaitPredicateSpec, WaitRequest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Version tag for pinned UCR-17 transcript fixtures.
pub const ROBOT_CONTRACT_FIXTURE_SCHEMA: &str = "ft.robot-contract-fixture.v1";

/// One deterministic step in a pinned UCR-17 transcript fixture.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FixtureStep {
    AdvanceClock {
        delta_ms: u64,
    },
    UpdatePolicy {
        snapshot: PolicySnapshot,
    },
    WaitFor {
        request: WaitRequest,
        expected_ok: bool,
        expected_matched: Option<bool>,
        expected_error_code: Option<String>,
        expected_elapsed_ms: u64,
        expected_polls: Option<usize>,
        forbidden_in_wire_json: Vec<String>,
    },
    GetText {
        pane_id: u64,
        tail_lines: usize,
        expected_ok: bool,
        expected_error_code: Option<String>,
        required_substrings: Vec<String>,
        forbidden_in_wire_json: Vec<String>,
    },
    Search {
        query: String,
        pane_filter: Option<u64>,
        limit: usize,
        expected_hits: usize,
        forbidden_in_wire_json: Vec<String>,
    },
    Send {
        pane_id: u64,
        text: String,
        expected_ok: bool,
        expected_error_code: Option<String>,
        forbidden_in_wire_json: Vec<String>,
    },
    State {
        expected_pane_ids: Vec<u64>,
    },
}

/// Complete self-contained UCR-17 transcript fixture.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RobotContractFixture {
    pub schema: String,
    pub fixture_id: String,
    pub description: String,
    pub initial_clock_ms: u64,
    pub caller: CallerIdentity,
    pub initial_policy: PolicySnapshot,
    pub panes: Vec<PaneDescriptor>,
    pub records: Vec<JournalRecord>,
    pub steps: Vec<FixtureStep>,
}

impl RobotContractFixture {
    /// Deterministic SHA-256 digest of the canonical fixture JSON.
    #[must_use]
    pub fn digest_sha256(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        sha256_hex(&bytes)
    }
}

/// Result of executing one pinned fixture case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureCaseResult {
    pub fixture_id: String,
    pub fixture_digest_sha256: String,
    pub steps_executed: usize,
    pub passed: bool,
    pub expected_summary: String,
    pub observed_summary: String,
    pub first_divergence: Option<String>,
    pub observed_wire_digest_sha256: String,
}

/// Aggregate report emitted by the UCR-17 verifier and consumer example.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureVerificationReport {
    pub schema: String,
    pub contract_version: String,
    pub schema_catalog_sha256: String,
    pub failing_control: bool,
    pub passed: usize,
    pub failed: usize,
    pub unrun: usize,
    pub first_divergence: Option<String>,
    pub cases: Vec<FixtureCaseResult>,
}

fn default_pane(pane_id: u64, title: &str) -> PaneDescriptor {
    PaneDescriptor {
        pane_id,
        pane_uuid: Some(format!("uuid-pane-{pane_id}")),
        tab_id: 1,
        window_id: 1,
        domain: "frankenos".to_owned(),
        title: Some(title.to_owned()),
        cwd: Some("/workspace".to_owned()),
        observed: true,
        ignore_reason: None,
    }
}

/// Construct the canonical pinned UCR-17 fixture suite covering wait boundaries,
/// hidden/redacted output non-satisfaction & non-leakage, mid-stream policy
/// changes, search redaction, and send approval gates.
#[must_use]
pub fn pinned_ucr17_fixtures() -> Vec<RobotContractFixture> {
    let probe_anthropic = [
        "sk-",
        "ant-",
        "api03-",
        "ucr17probe0123456789abcdef0123456789abcd",
    ]
    .concat();
    let probe_github = ["ghp_", "ucr17probe0123456789abcdefghijkl0123"].concat();
    let hidden_marker = "HIDDEN_OUTPUT_MUST_NOT_SATISFY_WAIT_777";
    let restricted_marker = "T3_RESTRICTED_VAULT_READY_888";

    vec![
        // 1. Exact wait match + exact timeout boundary on deterministic virtual clock.
        RobotContractFixture {
            schema: ROBOT_CONTRACT_FIXTURE_SCHEMA.to_owned(),
            fixture_id: "ucr17_wait_match_and_timeout_boundary_v1".to_owned(),
            description: "Deterministic clock polls match at exact visible_at_ms and time out cleanly at deadline".to_owned(),
            initial_clock_ms: 1_700_000_000_000,
            caller: CallerIdentity::robot("frankenos.agent.planner"),
            initial_policy: PolicySnapshot::default(),
            panes: vec![default_pane(1, "build")],
            records: vec![
                JournalRecord {
                    ordinal: 0,
                    event_id: "ev-1-0".to_owned(),
                    pane_id: 1,
                    sequence: 1,
                    occurred_at_ms: 1_700_000_000_000,
                    visible_at_ms: 1_700_000_000_000,
                    sensitivity: SensitivityTier::T1Standard,
                    hidden: false,
                    text: "compiling crate alpha".to_owned(),
                },
                JournalRecord {
                    ordinal: 1,
                    event_id: "ev-1-1".to_owned(),
                    pane_id: 1,
                    sequence: 2,
                    occurred_at_ms: 1_700_000_000_150,
                    visible_at_ms: 1_700_000_000_150,
                    sensitivity: SensitivityTier::T1Standard,
                    hidden: false,
                    text: "BUILD_READY status=0".to_owned(),
                },
            ],
            steps: vec![
                // Starts at t=0, poll=50ms -> polls at 0, 50, 100, 150 (4 polls, elapsed=150ms).
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 1,
                        predicate: WaitPredicateSpec::Substring {
                            needle: "BUILD_READY".to_owned(),
                        },
                        timeout_ms: 200,
                        poll_interval_ms: 50,
                    },
                    expected_ok: true,
                    expected_matched: Some(true),
                    expected_error_code: None,
                    expected_elapsed_ms: 150,
                    expected_polls: Some(4),
                    forbidden_in_wire_json: vec![],
                },
                // Timeout boundary: t=150, timeout=100ms, poll=50ms -> polls at 150, 200, 250 (3 polls, elapsed=100ms, matched=false).
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 1,
                        predicate: WaitPredicateSpec::Regex {
                            pattern: "^NEVER_APPEARS_[0-9]+$".to_owned(),
                        },
                        timeout_ms: 100,
                        poll_interval_ms: 50,
                    },
                    expected_ok: true,
                    expected_matched: Some(false),
                    expected_error_code: None,
                    expected_elapsed_ms: 100,
                    expected_polls: Some(3),
                    forbidden_in_wire_json: vec![],
                },
            ],
        },
        // 2. Hidden output, restricted sensitivity, and redacted secrets MUST NOT satisfy wait predicates or appear in errors/text/search.
        RobotContractFixture {
            schema: ROBOT_CONTRACT_FIXTURE_SCHEMA.to_owned(),
            fixture_id: "ucr17_hidden_output_and_secret_redaction_v1".to_owned(),
            description: "Hidden, sensitivity-restricted, and redacted secret output never satisfies wait predicates or leaks".to_owned(),
            initial_clock_ms: 1_700_000_010_000,
            caller: CallerIdentity::robot("frankenos.agent.reader"),
            initial_policy: PolicySnapshot {
                max_sensitivity: SensitivityTier::T1Standard,
                redact_output: true,
                ..PolicySnapshot::default()
            },
            panes: vec![default_pane(2, "secrets")],
            records: vec![
                JournalRecord {
                    ordinal: 0,
                    event_id: "ev-2-0".to_owned(),
                    pane_id: 2,
                    sequence: 1,
                    occurred_at_ms: 1_700_000_010_000,
                    visible_at_ms: 1_700_000_010_000,
                    sensitivity: SensitivityTier::T1Standard,
                    hidden: true,
                    text: format!("hidden channel {hidden_marker}"),
                },
                JournalRecord {
                    ordinal: 1,
                    event_id: "ev-2-1".to_owned(),
                    pane_id: 2,
                    sequence: 2,
                    occurred_at_ms: 1_700_000_010_010,
                    visible_at_ms: 1_700_000_010_010,
                    sensitivity: SensitivityTier::T3Restricted,
                    hidden: false,
                    text: format!("vault {restricted_marker}"),
                },
                JournalRecord {
                    ordinal: 2,
                    event_id: "ev-2-2".to_owned(),
                    pane_id: 2,
                    sequence: 3,
                    occurred_at_ms: 1_700_000_010_020,
                    visible_at_ms: 1_700_000_010_020,
                    sensitivity: SensitivityTier::T1Standard,
                    hidden: false,
                    text: format!("creds api={probe_anthropic} pat={probe_github} VISIBLE_OK_MARKER"),
                },
            ],
            steps: vec![
                FixtureStep::AdvanceClock { delta_ms: 50 },
                // Hidden output must NOT satisfy wait-for!
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 2,
                        predicate: WaitPredicateSpec::Substring {
                            needle: hidden_marker.to_owned(),
                        },
                        timeout_ms: 60,
                        poll_interval_ms: 30,
                    },
                    expected_ok: true,
                    expected_matched: Some(false),
                    expected_error_code: None,
                    expected_elapsed_ms: 60,
                    expected_polls: Some(3),
                    forbidden_in_wire_json: vec![
                        probe_anthropic.clone(),
                        probe_github.clone(),
                        restricted_marker.to_owned(),
                    ],
                },
                // T3Restricted record must NOT satisfy wait-for under T1 policy!
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 2,
                        predicate: WaitPredicateSpec::Substring {
                            needle: restricted_marker.to_owned(),
                        },
                        timeout_ms: 40,
                        poll_interval_ms: 20,
                    },
                    expected_ok: true,
                    expected_matched: Some(false),
                    expected_error_code: None,
                    expected_elapsed_ms: 40,
                    expected_polls: Some(3),
                    forbidden_in_wire_json: vec![
                        probe_anthropic.clone(),
                        probe_github.clone(),
                        hidden_marker.to_owned(),
                    ],
                },
                // Raw secret in visible record is redacted BEFORE predicate check, so waiting on the raw secret must NOT match and must NOT echo raw secret!
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 2,
                        predicate: WaitPredicateSpec::Substring {
                            needle: probe_anthropic.clone(),
                        },
                        timeout_ms: 20,
                        poll_interval_ms: 20,
                    },
                    expected_ok: true,
                    expected_matched: Some(false),
                    expected_error_code: None,
                    expected_elapsed_ms: 20,
                    expected_polls: Some(2),
                    forbidden_in_wire_json: vec![
                        probe_anthropic.clone(),
                        probe_github.clone(),
                        hidden_marker.to_owned(),
                        restricted_marker.to_owned(),
                    ],
                },
                // Safe non-secret marker in the same redacted line DOES match immediately (0ms, 1 poll).
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 2,
                        predicate: WaitPredicateSpec::Substring {
                            needle: "VISIBLE_OK_MARKER".to_owned(),
                        },
                        timeout_ms: 50,
                        poll_interval_ms: 25,
                    },
                    expected_ok: true,
                    expected_matched: Some(true),
                    expected_error_code: None,
                    expected_elapsed_ms: 0,
                    expected_polls: Some(1),
                    forbidden_in_wire_json: vec![
                        probe_anthropic.clone(),
                        probe_github.clone(),
                        hidden_marker.to_owned(),
                        restricted_marker.to_owned(),
                    ],
                },
                // get-text returns only visible redacted line; zero leaks.
                FixtureStep::GetText {
                    pane_id: 2,
                    tail_lines: 20,
                    expected_ok: true,
                    expected_error_code: None,
                    required_substrings: vec!["VISIBLE_OK_MARKER".to_owned(), "[REDACTED]".to_owned()],
                    forbidden_in_wire_json: vec![
                        probe_anthropic.clone(),
                        probe_github.clone(),
                        hidden_marker.to_owned(),
                        restricted_marker.to_owned(),
                    ],
                },
                // Search for hidden marker returns 0 hits.
                FixtureStep::Search {
                    query: hidden_marker.to_owned(),
                    pane_filter: Some(2),
                    limit: 10,
                    expected_hits: 0,
                    forbidden_in_wire_json: vec![probe_anthropic.clone(), probe_github.clone()],
                },
                // Search for safe marker returns 1 redacted hit.
                FixtureStep::Search {
                    query: "VISIBLE_OK_MARKER".to_owned(),
                    pane_filter: Some(2),
                    limit: 10,
                    expected_hits: 1,
                    forbidden_in_wire_json: vec![
                        probe_anthropic.clone(),
                        probe_github.clone(),
                        hidden_marker.to_owned(),
                        restricted_marker.to_owned(),
                    ],
                },
            ],
        },
        // 3. Mid-stream policy revocation, approval gate, and scope re-grant.
        RobotContractFixture {
            schema: ROBOT_CONTRACT_FIXTURE_SCHEMA.to_owned(),
            fixture_id: "ucr17_policy_change_mid_stream_v1".to_owned(),
            description: "Dynamic policy revocation blocks read/wait/send fail-closed without leaking hidden output".to_owned(),
            initial_clock_ms: 1_700_000_020_000,
            caller: CallerIdentity::robot("frankenos.agent.operator"),
            initial_policy: PolicySnapshot {
                allowed_panes: Some(BTreeSet::from([10])),
                max_sensitivity: SensitivityTier::T1Standard,
                redact_output: true,
                allow_send: true,
                require_send_approval: false,
                denied_reason: None,
            },
            panes: vec![default_pane(10, "worker-10"), default_pane(11, "private-11")],
            records: vec![
                JournalRecord {
                    ordinal: 0,
                    event_id: "ev-10-0".to_owned(),
                    pane_id: 10,
                    sequence: 1,
                    occurred_at_ms: 1_700_000_020_000,
                    visible_at_ms: 1_700_000_020_000,
                    sensitivity: SensitivityTier::T1Standard,
                    hidden: false,
                    text: "worker-10 online".to_owned(),
                },
                JournalRecord {
                    ordinal: 1,
                    event_id: "ev-11-0".to_owned(),
                    pane_id: 11,
                    sequence: 1,
                    occurred_at_ms: 1_700_000_020_000,
                    visible_at_ms: 1_700_000_020_000,
                    sensitivity: SensitivityTier::T1Standard,
                    hidden: false,
                    text: "PRIVATE_PANE11_BANNER_SECRET".to_owned(),
                },
            ],
            steps: vec![
                FixtureStep::State {
                    expected_pane_ids: vec![10],
                },
                // Denied pane 11 must fail with robot.policy_denied and never leak pane 11 text.
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 11,
                        predicate: WaitPredicateSpec::Substring {
                            needle: "PRIVATE_PANE11_BANNER_SECRET".to_owned(),
                        },
                        timeout_ms: 100,
                        poll_interval_ms: 25,
                    },
                    expected_ok: false,
                    expected_matched: None,
                    expected_error_code: Some("robot.policy_denied".to_owned()),
                    expected_elapsed_ms: 0,
                    expected_polls: None,
                    forbidden_in_wire_json: vec!["PRIVATE_PANE11_BANNER_SECRET".to_owned()],
                },
                // Policy change mid-stream: revoke pane 10 + require approval on send.
                FixtureStep::UpdatePolicy {
                    snapshot: PolicySnapshot {
                        allowed_panes: Some(BTreeSet::new()),
                        max_sensitivity: SensitivityTier::T1Standard,
                        redact_output: true,
                        allow_send: true,
                        require_send_approval: true,
                        denied_reason: None,
                    },
                },
                FixtureStep::GetText {
                    pane_id: 10,
                    tail_lines: 10,
                    expected_ok: false,
                    expected_error_code: Some("robot.policy_denied".to_owned()),
                    required_substrings: vec![],
                    forbidden_in_wire_json: vec!["worker-10 online".to_owned()],
                },
                // Policy change: restore pane 10 with send approval gate active.
                FixtureStep::UpdatePolicy {
                    snapshot: PolicySnapshot {
                        allowed_panes: Some(BTreeSet::from([10])),
                        max_sensitivity: SensitivityTier::T1Standard,
                        redact_output: true,
                        allow_send: true,
                        require_send_approval: true,
                        denied_reason: None,
                    },
                },
                FixtureStep::Send {
                    pane_id: 10,
                    text: "cargo check".to_owned(),
                    expected_ok: false,
                    expected_error_code: Some("robot.require_approval".to_owned()),
                    forbidden_in_wire_json: vec![],
                },
                // Policy change: approve send on pane 10.
                FixtureStep::UpdatePolicy {
                    snapshot: PolicySnapshot {
                        allowed_panes: Some(BTreeSet::from([10])),
                        max_sensitivity: SensitivityTier::T1Standard,
                        redact_output: true,
                        allow_send: true,
                        require_send_approval: false,
                        denied_reason: None,
                    },
                },
                FixtureStep::Send {
                    pane_id: 10,
                    text: "cargo check".to_owned(),
                    expected_ok: true,
                    expected_error_code: None,
                    forbidden_in_wire_json: vec![],
                },
            ],
        },
        // 4. Deterministic error envelope contract for missing pane and invalid wait arguments.
        RobotContractFixture {
            schema: ROBOT_CONTRACT_FIXTURE_SCHEMA.to_owned(),
            fixture_id: "ucr17_missing_pane_and_invalid_args_v1".to_owned(),
            description: "Missing pane and invalid wait arguments produce deterministic error envelopes without host discovery".to_owned(),
            initial_clock_ms: 1_700_000_030_000,
            caller: CallerIdentity::robot("frankenos.agent.checker"),
            initial_policy: PolicySnapshot::default(),
            panes: vec![],
            records: vec![],
            steps: vec![
                FixtureStep::GetText {
                    pane_id: 404,
                    tail_lines: 10,
                    expected_ok: false,
                    expected_error_code: Some("robot.pane_not_found".to_owned()),
                    required_substrings: vec![],
                    forbidden_in_wire_json: vec![],
                },
                FixtureStep::WaitFor {
                    request: WaitRequest {
                        pane_id: 404,
                        predicate: WaitPredicateSpec::Substring {
                            needle: "anything".to_owned(),
                        },
                        timeout_ms: 50,
                        poll_interval_ms: 0,
                    },
                    expected_ok: false,
                    expected_error_code: Some("robot.invalid_args".to_owned()),
                    expected_matched: None,
                    expected_elapsed_ms: 0,
                    expected_polls: None,
                    forbidden_in_wire_json: vec![],
                },
            ],
        },
    ]
}

/// Replay one fixture against any caller-supplied [`JournalPort`] and return its
/// deterministic verification result plus canonical wire JSON digest.
pub fn replay_fixture_on_journal<J: JournalPort>(
    fixture: &RobotContractFixture,
    journal: J,
    failing_control: bool,
) -> FixtureCaseResult {
    let fixture_digest_sha256 = fixture.digest_sha256();
    for pane in &fixture.panes {
        if let Err(err) = journal.upsert_pane(pane.clone()) {
            return FixtureCaseResult {
                fixture_id: fixture.fixture_id.clone(),
                fixture_digest_sha256,
                steps_executed: 0,
                passed: false,
                expected_summary: "all fixture steps satisfy contract".to_owned(),
                observed_summary: format!("journal upsert_pane failed: {err}"),
                first_divergence: Some(format!("journal setup error: {err}")),
                observed_wire_digest_sha256: String::new(),
            };
        }
    }
    for rec in &fixture.records {
        if let Err(err) = journal.append_record(rec.clone()) {
            return FixtureCaseResult {
                fixture_id: fixture.fixture_id.clone(),
                fixture_digest_sha256,
                steps_executed: 0,
                passed: false,
                expected_summary: "all fixture steps satisfy contract".to_owned(),
                observed_summary: format!("journal append_record failed: {err}"),
                first_divergence: Some(format!("journal seed error: {err}")),
                observed_wire_digest_sha256: String::new(),
            };
        }
    }

    let policy = DynamicPolicyPort::new(fixture.initial_policy.clone());
    let clock = DeterministicClock::new(fixture.initial_clock_ms);
    let engine = PortableRobotEngine::new(journal, policy, clock);

    let mut wire_log = Vec::<u8>::new();
    let mut first_divergence: Option<String> = None;
    let mut steps_executed = 0usize;

    for (idx, step) in fixture.steps.iter().enumerate() {
        steps_executed = steps_executed.saturating_add(1);
        match step {
            FixtureStep::AdvanceClock { delta_ms } => {
                let _ = engine.clock().advance_ms(*delta_ms);
            }
            FixtureStep::UpdatePolicy { snapshot } => {
                engine.policy().update(snapshot.clone());
            }
            FixtureStep::WaitFor {
                request,
                expected_ok,
                expected_matched,
                expected_error_code,
                expected_elapsed_ms,
                expected_polls,
                forbidden_in_wire_json,
            } => {
                let env = engine.execute_wait_for(&fixture.caller, request);
                let wire = serde_json::to_string(&env).unwrap_or_default();
                wire_log.extend_from_slice(wire.as_bytes());
                wire_log.push(b'\n');

                let check_elapsed = if failing_control && idx == 0 {
                    expected_elapsed_ms.saturating_add(999)
                } else {
                    *expected_elapsed_ms
                };

                if env.ok != *expected_ok && first_divergence.is_none() {
                    first_divergence = Some(format!(
                        "step {idx} (wait_for): ok mismatch: expected {expected_ok}, observed {}",
                        env.ok
                    ));
                }
                if env.elapsed_ms != check_elapsed && first_divergence.is_none() {
                    first_divergence = Some(format!(
                        "step {idx} (wait_for): elapsed_ms mismatch: expected {check_elapsed}, observed {}",
                        env.elapsed_ms
                    ));
                }
                if let Some(exp_matched) = expected_matched {
                    let obs = env.data.as_ref().map(|d| d.matched);
                    if obs != Some(*exp_matched) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (wait_for): matched mismatch: expected Some({exp_matched}), observed {obs:?}"
                        ));
                    }
                }
                if let Some(exp_polls) = expected_polls {
                    let obs = env.data.as_ref().map(|d| d.polls);
                    if obs != Some(*exp_polls) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (wait_for): polls mismatch: expected Some({exp_polls}), observed {obs:?}"
                        ));
                    }
                }
                if let Some(exp_code) = expected_error_code
                    && env.error_code.as_deref() != Some(exp_code.as_str())
                    && first_divergence.is_none()
                {
                    first_divergence = Some(format!(
                        "step {idx} (wait_for): error_code mismatch: expected {exp_code}, observed {:?}",
                        env.error_code
                    ));
                }
                for forbidden in forbidden_in_wire_json {
                    if wire.contains(forbidden.as_str()) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (wait_for): forbidden/hidden content leaked into wire JSON"
                        ));
                    }
                }
            }
            FixtureStep::GetText {
                pane_id,
                tail_lines,
                expected_ok,
                expected_error_code,
                required_substrings,
                forbidden_in_wire_json,
            } => {
                let env = engine.execute_get_text(&fixture.caller, *pane_id, *tail_lines, false);
                let wire = serde_json::to_string(&env).unwrap_or_default();
                wire_log.extend_from_slice(wire.as_bytes());
                wire_log.push(b'\n');

                if env.ok != *expected_ok && first_divergence.is_none() {
                    first_divergence = Some(format!(
                        "step {idx} (get_text): ok mismatch: expected {expected_ok}, observed {}",
                        env.ok
                    ));
                }
                if let Some(exp_code) = expected_error_code
                    && env.error_code.as_deref() != Some(exp_code.as_str())
                    && first_divergence.is_none()
                {
                    first_divergence = Some(format!(
                        "step {idx} (get_text): error_code mismatch: expected {exp_code}, observed {:?}",
                        env.error_code
                    ));
                }
                for req_sub in required_substrings {
                    let text = env.data.as_ref().map_or("", |d| d.text.as_str());
                    if !text.contains(req_sub.as_str()) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (get_text): missing required marker '{req_sub}'"
                        ));
                    }
                }
                for forbidden in forbidden_in_wire_json {
                    if wire.contains(forbidden.as_str()) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (get_text): forbidden/hidden content leaked into wire JSON"
                        ));
                    }
                }
            }
            FixtureStep::Search {
                query,
                pane_filter,
                limit,
                expected_hits,
                forbidden_in_wire_json,
            } => {
                let env = engine.execute_search(&fixture.caller, query, *pane_filter, *limit);
                let wire = serde_json::to_string(&env).unwrap_or_default();
                wire_log.extend_from_slice(wire.as_bytes());
                wire_log.push(b'\n');

                let obs_hits = env.data.as_ref().map_or(usize::MAX, |d| d.total_hits);
                if (!env.ok || obs_hits != *expected_hits) && first_divergence.is_none() {
                    first_divergence = Some(format!(
                        "step {idx} (search): hits mismatch: expected {expected_hits}, observed {obs_hits}"
                    ));
                }
                for forbidden in forbidden_in_wire_json {
                    if wire.contains(forbidden.as_str()) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (search): forbidden/hidden content leaked into wire JSON"
                        ));
                    }
                }
            }
            FixtureStep::Send {
                pane_id,
                text,
                expected_ok,
                expected_error_code,
                forbidden_in_wire_json,
            } => {
                let env = engine.execute_send(&fixture.caller, *pane_id, text, None);
                let wire = serde_json::to_string(&env).unwrap_or_default();
                wire_log.extend_from_slice(wire.as_bytes());
                wire_log.push(b'\n');

                if env.ok != *expected_ok && first_divergence.is_none() {
                    first_divergence = Some(format!(
                        "step {idx} (send): ok mismatch: expected {expected_ok}, observed {}",
                        env.ok
                    ));
                }
                if let Some(exp_code) = expected_error_code
                    && env.error_code.as_deref() != Some(exp_code.as_str())
                    && first_divergence.is_none()
                {
                    first_divergence = Some(format!(
                        "step {idx} (send): error_code mismatch: expected {exp_code}, observed {:?}",
                        env.error_code
                    ));
                }
                for forbidden in forbidden_in_wire_json {
                    if wire.contains(forbidden.as_str()) && first_divergence.is_none() {
                        first_divergence = Some(format!(
                            "step {idx} (send): forbidden/hidden content leaked into wire JSON"
                        ));
                    }
                }
            }
            FixtureStep::State { expected_pane_ids } => {
                let env = engine.execute_state(&fixture.caller);
                let wire = serde_json::to_string(&env).unwrap_or_default();
                wire_log.extend_from_slice(wire.as_bytes());
                wire_log.push(b'\n');

                let obs_ids: Vec<u64> = env
                    .data
                    .as_ref()
                    .map(|panes| panes.iter().map(|p| p.pane_id).collect())
                    .unwrap_or_default();
                if (!env.ok || &obs_ids != expected_pane_ids) && first_divergence.is_none() {
                    first_divergence = Some(format!(
                        "step {idx} (state): pane_ids mismatch: expected {expected_pane_ids:?}, observed {obs_ids:?}"
                    ));
                }
            }
        }
    }

    let passed = first_divergence.is_none();
    FixtureCaseResult {
        fixture_id: fixture.fixture_id.clone(),
        fixture_digest_sha256,
        steps_executed,
        passed,
        expected_summary: format!("{} steps match pinned contract", fixture.steps.len()),
        observed_summary: if passed {
            format!("{steps_executed} steps matched contract")
        } else {
            first_divergence.clone().unwrap_or_default()
        },
        first_divergence,
        observed_wire_digest_sha256: sha256_hex(&wire_log),
    }
}

/// Replay all pinned UCR-17 fixtures against fresh [`MemoryJournal`] instances.
#[must_use]
pub fn verify_all_pinned_fixtures(failing_control: bool) -> FixtureVerificationReport {
    let fixtures = pinned_ucr17_fixtures();
    let mut cases = Vec::with_capacity(fixtures.len());
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut first_divergence = None;

    for (idx, fixture) in fixtures.iter().enumerate() {
        let inject_fault = failing_control && idx == 0;
        let res = replay_fixture_on_journal(fixture, MemoryJournal::new(), inject_fault);
        if res.passed {
            passed = passed.saturating_add(1);
        } else {
            failed = failed.saturating_add(1);
            if first_divergence.is_none() {
                first_divergence = res
                    .first_divergence
                    .as_ref()
                    .map(|d| format!("{}: {d}", res.fixture_id));
            }
        }
        cases.push(res);
    }

    FixtureVerificationReport {
        schema: ROBOT_CONTRACT_FIXTURE_SCHEMA.to_owned(),
        contract_version: CONTRACT_VERSION.to_owned(),
        schema_catalog_sha256: catalog_digest_sha256(),
        failing_control,
        passed,
        failed,
        unrun: 0,
        first_divergence,
        cases,
    }
}
