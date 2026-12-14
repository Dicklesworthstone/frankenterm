#![cfg(feature = "mcp")]
// Asupersync 0.6 nests FastMCP's generic server loop past the default
// recursion limit where this crate instantiates it over MemoryTransport.
#![recursion_limit = "256"]

use frankenterm_core::config::Config;
use frankenterm_core::mcp::build_server_with_db;
use frankenterm_core::mcp_framework::{
    FrameworkLegacyContent, FrameworkTestClient, FrameworkTool,
    framework_create_memory_transport_pair,
};
use frankenterm_core::plan::{
    ApprovalState, Assignment, AssignmentId, CandidateAction, CandidateActionId, Mission,
    MissionActorRole, MissionId, MissionLifecycleState, MissionOwnership, Outcome, StepAction,
};
use frankenterm_core::runtime_async::CompatRuntime;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

struct CwdGuard {
    original_cwd: PathBuf,
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let restored = std::env::set_current_dir(&self.original_cwd);
        if std::thread::panicking() {
            if let Err(error) = restored {
                let _ = std::io::Write::write_fmt(
                    &mut std::io::stderr(),
                    format_args!("failed to restore original cwd during unwind: {error}\n"),
                );
            }
        } else {
            restored.expect("restore original cwd");
        }
    }
}

#[test]
fn cwd_restore_failure_preserves_active_panic() {
    let directory = tempfile::tempdir().expect("test directory");
    let missing = directory.path().join("missing");
    let result = std::panic::catch_unwind(|| {
        let _guard = CwdGuard {
            original_cwd: missing,
        };
        panic!("original assertion failure");
    });
    let panic = result.expect_err("original assertion must remain a failure");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"original assertion failure")
    );
}

struct TestHarness {
    workspace: PathBuf,
    client: OwnedTestClient,
    _cwd_guard: CwdGuard,
}

#[derive(Serialize)]
struct ToolContractCapture {
    tool: String,
    input_schema: Value,
    json_success_envelope: Value,
    toon_success_envelope: Value,
    boundary_invalid_params_error: String,
}

struct OwnedTestClient {
    inner: FrameworkTestClient,
    server_join: Option<std::thread::JoinHandle<()>>,
}

impl std::ops::Deref for OwnedTestClient {
    type Target = FrameworkTestClient;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl std::ops::DerefMut for OwnedTestClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl Drop for OwnedTestClient {
    fn drop(&mut self) {
        self.inner.close();
        if let Some(join) = self.server_join.take() {
            let result = join.join();
            if !std::thread::panicking() {
                result.expect("MCP server thread must finish successfully");
            }
        }
    }
}

fn spawn_client(db_path: Option<PathBuf>) -> OwnedTestClient {
    let mut config = Config::default();
    config.safety.require_prompt_active = false;
    let (client_transport, server_transport) = framework_create_memory_transport_pair();
    let server_join = std::thread::spawn(move || {
        let runtime = frankenterm_core::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .expect("build MCP test runtime");
        runtime.block_on(async {
            let cx = frankenterm_core::cx::Cx::current().expect("runtime-owned MCP context");
            let server = build_server_with_db(&cx, &config, db_path)
                .await
                .expect("build MCP server");
            frankenterm_core::runtime_async::spawn_blocking(move || {
                server.run_transport_returning_with_cx(&cx, server_transport)
            })
            .await
            .expect("join MCP transport worker")
            .expect("run MCP transport");
        });
    });

    let mut client = OwnedTestClient {
        inner: FrameworkTestClient::new(client_transport, frankenterm_core::cx::for_testing()),
        server_join: Some(server_join),
    };
    client
        .initialize()
        .expect("initialize in-memory MCP client");
    client
}

fn new_harness() -> TestHarness {
    let workspace = tempfile::tempdir().expect("create temp workspace").keep();
    fs::create_dir_all(workspace.join(".ft/mission")).expect("create mission dir");
    let original_cwd = std::env::current_dir().expect("capture current cwd");
    std::env::set_current_dir(&workspace).expect("enter temp workspace");
    let cwd_guard = CwdGuard { original_cwd };
    // Serve the workspace database, as `ft mcp` does. Mission mutations take
    // their kill-switch fence from that database, which must exist.
    let db_path = Config::default()
        .workspace_layout(None)
        .expect("workspace layout")
        .db_path;
    let client = spawn_client(Some(db_path));
    TestHarness {
        workspace,
        client,
        _cwd_guard: cwd_guard,
    }
}

fn mission_file_path(workspace: &Path) -> PathBuf {
    workspace.join(".ft/mission/active.json")
}

fn write_json<T: Serialize>(path: &Path, value: &T) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    let text = serde_json::to_string_pretty(value).expect("serialize fixture");
    fs::write(path, text).expect("write fixture");
}

fn tool_input_schema(client: &mut FrameworkTestClient, tool_name: &str) -> Value {
    client
        .list_tools()
        .expect("list tools")
        .into_iter()
        .find(|tool: &FrameworkTool| tool.name == tool_name)
        .map(|tool| tool.input_schema)
        .unwrap_or_else(|| panic!("missing tool {tool_name}"))
}

fn manifest_tool_schema(tool_name: &str) -> Value {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("mcp_manifest.json");
    let manifest: Value = serde_json::from_str(
        &fs::read_to_string(&manifest_path).expect("read mcp manifest fixture"),
    )
    .expect("parse mcp manifest fixture");
    manifest["tools"]
        .as_array()
        .expect("manifest tools array")
        .iter()
        .find(|tool| tool["name"] == tool_name)
        .and_then(|tool| tool.get("input_schema"))
        .cloned()
        .unwrap_or_else(|| panic!("missing manifest schema for {tool_name}"))
}

fn assert_schema_matches_manifest(tool_name: &str, actual_schema: &Value) {
    let expected_schema = manifest_tool_schema(tool_name);
    assert_eq!(
        actual_schema, &expected_schema,
        "schema drift vs tests/fixtures/mcp_manifest.json for {tool_name}"
    );
}

fn first_text_content(contents: &[FrameworkLegacyContent]) -> &str {
    contents
        .first()
        .and_then(|content| match content {
            FrameworkLegacyContent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .expect("expected first MCP content to be text")
}

fn parse_json_value(text: &str) -> Value {
    serde_json::from_str(text).expect("parse JSON payload")
}

fn parse_toon_value(text: &str) -> Value {
    let decoded = toon_rust::try_decode(text, None).expect("decode TOON payload");
    let json_text = toon_rust::cli::json_stringify::json_stringify_lines(&decoded, 0).join("\n");
    serde_json::from_str(&json_text).expect("TOON payload should stringify back to JSON")
}

fn parse_tool_envelope(contents: &[FrameworkLegacyContent], format: &str) -> Value {
    let text = first_text_content(contents);
    if format == "json" {
        parse_json_value(text)
    } else {
        parse_toon_value(text)
    }
}

fn assert_common_envelope_fields(envelope: &Value, ok: bool, label: &str) {
    assert_eq!(
        envelope["ok"],
        Value::Bool(ok),
        "{label} unexpected ok field: {envelope}"
    );
    assert!(
        envelope["elapsed_ms"].is_number(),
        "{label} missing elapsed_ms: {envelope}"
    );
    assert!(
        envelope["now"].is_number(),
        "{label} missing now: {envelope}"
    );
    assert_eq!(
        envelope["mcp_version"], "v1",
        "{label} unexpected mcp_version: {envelope}"
    );
    assert_eq!(
        envelope["version"],
        env!("CARGO_PKG_VERSION"),
        "{label} version"
    );
}

fn assert_success_envelope_shape(envelope: &Value, label: &str) {
    assert_common_envelope_fields(envelope, true, label);
    assert!(
        envelope["data"].is_object(),
        "{label} missing data: {envelope}"
    );
    assert!(
        envelope.get("error").is_none(),
        "{label} unexpected error: {envelope}"
    );
    assert!(
        envelope.get("error_code").is_none(),
        "{label} unexpected error_code: {envelope}"
    );
    assert!(
        envelope.get("hint").is_none(),
        "{label} unexpected hint: {envelope}"
    );
}

fn assert_boundary_error_contains(error: &str, field_hint: &str) {
    assert!(
        error.contains("[-32602]"),
        "expected framework invalid-params code in error: {error}"
    );
    assert!(
        error.contains(field_hint),
        "expected field hint '{field_hint}' in error: {error}"
    );
}

fn canonicalize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                match key.as_str() {
                    // Schemas are contracts, not volatile response data. A
                    // property named mission_file must retain its full schema.
                    "input_schema" => {}
                    "now" | "elapsed_ms" if child.is_number() => *child = Value::from(0_u64),
                    "mission_file" if child.is_string() => {
                        *child = Value::String("<mission_file>".to_string());
                    }
                    "mission_hash" | "content_sha256" if child.is_string() => {
                        *child = Value::String("<verified_content_hash>".to_string());
                    }
                    "checkpoint_id" if child.is_string() => {
                        *child = Value::String("<verified_checkpoint_id>".to_string());
                    }
                    _ if key.ends_with("_ms") && child.is_number() => *child = Value::from(0_i64),
                    _ => canonicalize(child),
                }
            }

            let mut sorted = std::collections::BTreeMap::new();
            for (key, child) in std::mem::take(map) {
                sorted.insert(key, child);
            }
            let mut rebuilt = Map::new();
            for (key, child) in sorted {
                rebuilt.insert(key, child);
            }
            *map = rebuilt;
        }
        Value::Array(items) => {
            for item in items {
                canonicalize(item);
            }
        }
        Value::Number(number) if number.is_f64() => {
            let value = number.as_f64().unwrap();
            // TOON decodes ordinary counters as f64. Normalize only exactly
            // representable small integers; authority tokens stay strings.
            if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
                *number = serde_json::Number::from(value as i64);
            }
        }
        _ => {}
    }
}

fn canonical_value(value: &Value) -> Value {
    let mut cloned = value.clone();
    canonicalize(&mut cloned);
    cloned
}

fn pretty_canonical(value: &Value) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&canonical_value(value)).expect("serialize canonical JSON")
    )
}

#[test]
fn canonicalization_preserves_schema_constraints_and_response_types() {
    let schema = json!({"properties": {
        "mission_file": {"type": "string", "maxLength": 4096},
        "expected_token": {"properties": {
            "content_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"}
        }},
        "timeout_ms": {"type": "integer", "minimum": 1}
    }});
    let response = json!({"input_schema": schema, "data": {
        "mission_file": "/owned/mission.json", "now": 123,
        "revision": "9007199254740993", "checkpoint_id": null
    }});
    let canonical = canonical_value(&response);
    assert_eq!(canonical["input_schema"], schema);
    assert_eq!(canonical["data"]["mission_file"], "<mission_file>");
    assert_eq!(canonical["data"]["now"], 0);
    assert_eq!(canonical["data"]["revision"], "9007199254740993");
    assert_eq!(canonical["data"]["checkpoint_id"], Value::Null);
    let mut changed = response.clone();
    changed["input_schema"]["properties"]["mission_file"]["maxLength"] = json!(4097);
    assert_ne!(canonical_value(&changed), canonical);
    let malformed = json!({"data": {
        "mission_file": 7, "now": "wrong", "timeout_ms": false,
        "content_sha256": {"invalid": true}, "checkpoint_id": 7
    }});
    assert_eq!(canonical_value(&malformed), malformed);
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden_robot_envelope")
        .join(format!("{name}.json"))
}

fn read_or_update_golden(path: &Path, actual: &str) -> String {
    if std::env::var("UPDATE_GOLDEN").is_ok() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create golden dir");
        }
        fs::write(path, actual).expect("write golden");
        return actual.to_string();
    }

    fs::read_to_string(path).unwrap_or_else(|err| {
        let actual_path = retain_actual_contract(actual);
        panic!(
            "missing MCP mission TOON conformance golden at {}: {err}. Review actual contract at {} before adding the expected artifact.",
            path.display(),
            actual_path.display()
        )
    })
}

fn retain_actual_contract(actual: &str) -> PathBuf {
    // RCH may retire its source mirror after the command. Keep evidence in the
    // worker's temporary directory, independently of that mirror's lifetime.
    let directory = tempfile::Builder::new()
        .prefix("ft-mcp-mission-toon-actual-")
        .tempdir()
        .expect("create retained contract evidence directory")
        .keep();
    let path = directory.join("wa_mission_toon_conformance.actual.json");
    fs::write(&path, actual).expect("retain actual contract for manual review");
    path
}

fn assert_matches_golden(name: &str, captures: &[ToolContractCapture]) {
    let actual_value = serde_json::to_value(captures).expect("serialize capture");
    let actual_text = pretty_canonical(&actual_value);
    let path = golden_path(name);
    let expected = read_or_update_golden(&path, &actual_text);

    // Schema objects preserve every constraint but their member order is not
    // part of the JSON contract. Compare parsed values, preserving array order
    // and exact scalar types, rather than incidental map insertion order.
    let mut expected_value: Value = serde_json::from_str(&expected).expect("parse expected golden");
    for capture in expected_value.as_array_mut().expect("golden captures") {
        for field in ["json_success_envelope", "toon_success_envelope"] {
            capture[field]["version"] = Value::from(env!("CARGO_PKG_VERSION"));
        }
    }
    let canonical_value: Value = serde_json::from_str(&actual_text).expect("parse actual capture");
    if expected_value != canonical_value {
        let actual_path = retain_actual_contract(&actual_text);
        panic!(
            "MCP mission TOON conformance golden drift detected. Review the diff between:\n  \
             expected: {}\n  actual:   {}\n\n\
             If intentional, regenerate with:\n  \
             UPDATE_GOLDEN=1 cargo test -p frankenterm-core --test wa_mission_toon_mcp_conformance \
             --features mcp,asupersync-runtime",
            path.display(),
            actual_path.display()
        );
    }
}

fn make_candidate(id: &str, pane_id: u64, text: &str, created_at_ms: i64) -> CandidateAction {
    CandidateAction {
        candidate_id: CandidateActionId(id.to_string()),
        requested_by: MissionActorRole::Planner,
        action: StepAction::SendText {
            pane_id,
            text: text.to_string(),
            paste_mode: Some(false),
        },
        rationale: format!("dispatch {text}"),
        score: Some(0.95),
        created_at_ms,
    }
}

fn make_assignment(
    assignment_id: &str,
    candidate_id: &str,
    assignee: &str,
    approval_state: ApprovalState,
    outcome: Option<Outcome>,
    created_at_ms: i64,
) -> Assignment {
    Assignment {
        assignment_id: AssignmentId(assignment_id.to_string()),
        candidate_id: CandidateActionId(candidate_id.to_string()),
        assigned_by: MissionActorRole::Dispatcher,
        assignee: assignee.to_string(),
        depends_on: Vec::new(),
        preconditions: Vec::new(),
        reservation_intent: None,
        approval_state,
        outcome,
        escalation: None,
        created_at_ms,
        updated_at_ms: None,
    }
}

fn make_running_mission() -> Mission {
    let mut mission = Mission::new(
        MissionId("mission:qiba0".to_string()),
        "Mission MCP Conformance",
        "ws-qiba0",
        MissionOwnership {
            planner: "planner-a".to_string(),
            dispatcher: "dispatcher-a".to_string(),
            operator: "operator-a".to_string(),
        },
        1_700_000_000_000,
    );
    // This fixture represents the same explicit incarnation in JSON and TOON.
    mission.generation = "0123456789abcdef0123456789abcdef".to_string();
    mission.lifecycle_state = MissionLifecycleState::Running;
    mission.candidates = vec![
        make_candidate("candidate:alpha", 1, "/approve alpha", 1_700_000_000_010),
        make_candidate("candidate:beta", 2, "/run beta", 1_700_000_000_020),
    ];
    mission.assignments = vec![
        make_assignment(
            "assignment:alpha",
            "candidate:alpha",
            "agent-alpha",
            ApprovalState::Pending {
                requested_by: "dispatcher-a".to_string(),
                requested_at_ms: 1_700_000_000_100,
            },
            None,
            1_700_000_000_110,
        ),
        make_assignment(
            "assignment:beta",
            "candidate:beta",
            "agent-beta",
            ApprovalState::Approved {
                approved_by: "operator-a".to_string(),
                approved_at_ms: 1_700_000_000_120,
                approval_code_hash: "sha256:approved".to_string(),
            },
            Some(Outcome::Success {
                reason_code: "step_completed".to_string(),
                completed_at_ms: 1_700_000_000_130,
            }),
            1_700_000_000_115,
        ),
    ];
    mission
}

fn make_paused_mission() -> Mission {
    let mut mission = make_running_mission();
    mission
        .pause_mission("operator-a", "maintenance_window", 1_700_000_000_200, None)
        .expect("pause seed mission");
    mission
}

fn seed_running_mission(harness: &mut TestHarness) {
    write_json(
        &mission_file_path(&harness.workspace),
        &make_running_mission(),
    );
}

fn seed_paused_mission(harness: &mut TestHarness) {
    write_json(
        &mission_file_path(&harness.workspace),
        &make_paused_mission(),
    );
}

fn assert_toon_token_can_authorize_exactly_one_mutation() {
    use frankenterm_core::tx_execution::MissionRevisionToken;

    let mut harness = new_harness();
    let path = mission_file_path(&harness.workspace);
    let mut mission = make_running_mission();
    mission.revision = (1_u64 << 53) + 1;
    mission.validate().unwrap();
    write_json(&path, &mission);

    let state = parse_tool_envelope(
        &harness
            .client
            .call_tool(
                "wa.mission_state",
                json!({
                    "format": "toon", "mission_file": path
                }),
            )
            .unwrap(),
        "toon",
    );
    assert_success_envelope_shape(&state, "large revision state");
    let token = state["data"]["revision_token"].clone();
    assert_eq!(token["revision"], "9007199254740993");
    assert_eq!(
        serde_json::from_value::<MissionRevisionToken>(token.clone()).unwrap(),
        MissionRevisionToken::from_mission(&mission).unwrap()
    );

    let paused = parse_tool_envelope(
        &harness
            .client
            .call_tool(
                "wa.mission_pause",
                json!({
                    "format": "toon", "mission_file": path,
                    "reason": "large_revision_roundtrip", "expected_token": token
                }),
            )
            .unwrap(),
        "toon",
    );
    assert_success_envelope_shape(&paused, "large revision pause");
    assert_mission_response_authority(&paused, &mission, &path);
    assert_eq!(
        paused["data"]["mutation"]["current"]["revision"],
        "9007199254740994"
    );
    let accepted = fs::read(&path).unwrap();

    let conflict = parse_tool_envelope(
        &harness
            .client
            .call_tool(
                "wa.mission_abort",
                json!({
                    "format": "toon", "mission_file": path,
                    "reason": "stale_large_revision", "expected_token": token
                }),
            )
            .unwrap(),
        "toon",
    );
    assert_common_envelope_fields(&conflict, false, "stale large revision");
    assert_eq!(conflict["error_code"], "mission.revision_conflict");
    assert_eq!(fs::read(&path).unwrap(), accepted);

    let mut numeric_token = paused["data"]["mutation"]["current"].clone();
    numeric_token["revision"] = json!(mission.revision + 1);
    let refused = harness
        .client
        .call_tool(
            "wa.mission_resume",
            json!({
                "format": "toon", "mission_file": path, "expected_token": numeric_token
            }),
        )
        .unwrap_err()
        .to_string();
    assert_boundary_error_contains(&refused, "expected_token.revision");
    assert_eq!(fs::read(&path).unwrap(), accepted);
    println!(
        "MISSION_TOON_AUTHORITY revision=9007199254740993 real_mcp_roundtrip=true durable_pause=true stale_abort_no_write=true numeric_token_refused=true"
    );
}

fn assert_mission_response_authority(envelope: &Value, before: &Mission, path: &Path) {
    use frankenterm_core::tx_execution::MissionRevisionToken;
    let after: Mission = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    after.validate().unwrap();
    let data = &envelope["data"];
    if let Some(hash) = data.get("mission_hash") {
        assert_eq!(hash, &Value::String(after.compute_hash()));
    }
    let current =
        serde_json::to_value(MissionRevisionToken::from_mission(&after).unwrap()).unwrap();
    if let Some(mutation) = data.get("mutation") {
        assert_eq!(
            mutation["previous"],
            serde_json::to_value(MissionRevisionToken::from_mission(before).unwrap()).unwrap()
        );
        assert_eq!(mutation["current"], current);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.revision, before.revision + 1);
        assert_eq!(mutation["changed"], true);
        assert_eq!(mutation["durability"], "file_and_directory_synced");
        assert_eq!(
            mutation["owner_acknowledgement"],
            "unavailable_no_mission_driver"
        );
        if let Some(checkpoint_id) = data.get("checkpoint_id").and_then(Value::as_str) {
            let checkpoint = after
                .pause_resume_state
                .current_checkpoint
                .as_ref()
                .or_else(|| after.pause_resume_state.checkpoint_history.last())
                .unwrap();
            assert_eq!(checkpoint_id, checkpoint.checkpoint_id);
        }
    } else {
        assert_eq!(
            serde_json::to_value(&after).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        if let Some(token) = data.get("revision_token") {
            assert_eq!(token, &current);
        }
    }
}

fn capture_tool_contract(
    tool_name: &str,
    success_setup: impl Fn(&mut TestHarness),
    success_args: impl Fn(&TestHarness, &str) -> Value,
    boundary_setup: impl Fn(&mut TestHarness),
    boundary_args: impl Fn(&TestHarness) -> Value,
    boundary_hint: &str,
) -> ToolContractCapture {
    let (input_schema, json_success_envelope) = {
        let mut json_harness = new_harness();
        success_setup(&mut json_harness);
        let mission_path = mission_file_path(&json_harness.workspace);
        let before: Mission = serde_json::from_slice(&fs::read(&mission_path).unwrap()).unwrap();
        let input_schema = tool_input_schema(&mut json_harness.client, tool_name);
        assert_schema_matches_manifest(tool_name, &input_schema);
        let arguments = success_args(&json_harness, "json");
        let json_success_envelope = parse_tool_envelope(
            &json_harness
                .client
                .call_tool(tool_name, arguments)
                .unwrap_or_else(|err| panic!("call {tool_name} json success case: {err}")),
            "json",
        );
        assert_mission_response_authority(&json_success_envelope, &before, &mission_path);
        (input_schema, json_success_envelope)
    };

    let toon_success_envelope = {
        let mut toon_harness = new_harness();
        success_setup(&mut toon_harness);
        let mission_path = mission_file_path(&toon_harness.workspace);
        let before: Mission = serde_json::from_slice(&fs::read(&mission_path).unwrap()).unwrap();
        let arguments = success_args(&toon_harness, "toon");
        let envelope = parse_tool_envelope(
            &toon_harness
                .client
                .call_tool(tool_name, arguments)
                .unwrap_or_else(|err| panic!("call {tool_name} toon success case: {err}")),
            "toon",
        );
        assert_mission_response_authority(&envelope, &before, &mission_path);
        envelope
    };

    assert_success_envelope_shape(&json_success_envelope, &format!("{tool_name} json"));
    assert_success_envelope_shape(&toon_success_envelope, &format!("{tool_name} toon"));
    assert_eq!(
        canonical_value(&json_success_envelope),
        canonical_value(&toon_success_envelope),
        "{tool_name} TOON envelope drifted from JSON success semantics"
    );

    let boundary_invalid_params_error = {
        let mut boundary_harness = new_harness();
        boundary_setup(&mut boundary_harness);
        let arguments = boundary_args(&boundary_harness);
        boundary_harness
            .client
            .call_tool(tool_name, arguments)
            .err()
            .map(|err| err.to_string())
            .unwrap_or_else(|| panic!("expected {tool_name} boundary-invalid case to fail"))
    };
    assert_boundary_error_contains(&boundary_invalid_params_error, boundary_hint);

    ToolContractCapture {
        tool: tool_name.to_string(),
        input_schema,
        json_success_envelope,
        toon_success_envelope,
        boundary_invalid_params_error,
    }
}

#[test]
fn mcp_conformance_wa_mission_toon_and_boundary_contract_matches_golden() {
    assert_toon_token_can_authorize_exactly_one_mutation();
    let captures = vec![
        capture_tool_contract(
            "wa.mission_state",
            seed_running_mission,
            |harness, format| {
                json!({
                    "format": format,
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "limit": 10
                })
            },
            |_| {},
            |_| {
                json!({
                    "format": "json",
                    "limit": 0
                })
            },
            "root.limit",
        ),
        capture_tool_contract(
            "wa.mission_explain",
            seed_running_mission,
            |harness, format| {
                json!({
                    "format": format,
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "assignment_id": "assignment:alpha"
                })
            },
            |_| {},
            |_| {
                json!({
                    "format": "json",
                    "assignment_id": 7
                })
            },
            "root.assignment_id",
        ),
        capture_tool_contract(
            "wa.mission_pause",
            seed_running_mission,
            |harness, format| {
                json!({
                    "format": format,
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "reason": "maintenance_window",
                    "requested_by": "operator-a"
                })
            },
            seed_running_mission,
            |harness| {
                json!({
                    "format": "json",
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "reason": 7,
                    "requested_by": "operator-a"
                })
            },
            "root.reason",
        ),
        capture_tool_contract(
            "wa.mission_resume",
            seed_paused_mission,
            |harness, format| {
                json!({
                    "format": format,
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "requested_by": "operator-a"
                })
            },
            seed_paused_mission,
            |harness| {
                json!({
                    "format": "json",
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "requested_by": 7
                })
            },
            "root.requested_by",
        ),
        capture_tool_contract(
            "wa.mission_abort",
            seed_running_mission,
            |harness, format| {
                json!({
                    "format": format,
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "reason": "operator_abort",
                    "requested_by": "operator-a",
                    "error_code": "mission.failure.manual_abort"
                })
            },
            seed_running_mission,
            |harness| {
                json!({
                    "format": "json",
                    "mission_file": mission_file_path(&harness.workspace).display().to_string(),
                    "reason": 7,
                    "requested_by": "operator-a"
                })
            },
            "root.reason",
        ),
    ];

    assert_matches_golden("wa_mission_toon_conformance", &captures);
}
