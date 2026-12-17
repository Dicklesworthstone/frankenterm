//! Typed client types for `ft robot` JSON responses.
//!
//! These types mirror the serialization-side types in the `wa` binary and provide
//! `Deserialize` so consumers can parse robot JSON output without hand-parsing.
//!
//! # Usage
//!
//! ```no_run
//! use frankenterm_core::robot_types::{RobotResponse, GetTextData};
//!
//! let json = r#"{"ok":true,"data":{"pane_id":1,"text":"hello","tail_lines":100,"escapes_included":false},"elapsed_ms":5,"version":"0.1.0","now":1700000000000}"#;
//! let resp: RobotResponse<GetTextData> = serde_json::from_str(json).unwrap();
//! assert!(resp.ok);
//! assert_eq!(resp.data.unwrap().text, "hello");
//! ```

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error_codes::ErrorCategory;

// ============================================================================
// Schema-driven contract infrastructure (ft-hac7w.1)
// ============================================================================
//
// The `family_contract` namespace re-exports `crate::robot_family_contract`
// so callers can reach the schema-DSL through the natural `robot_types`
// entry point — `frankenterm_core::robot_types::family_contract::*`.
//
// See `docs/robot-contracts/meta-schema.md` for the meta-schema spec
// and `crate::robot_family_contract::profile_family_contract` for the
// proof-of-concept declaration consumed by
// `tests/robot_family_conformance/`.

/// Re-export of the schema-DSL types defined in
/// [`crate::robot_family_contract`].
pub mod family_contract {
    pub use crate::robot_family_contract::*;
}

// ============================================================================
// Envelope
// ============================================================================

/// The standard JSON envelope wrapping all robot mode responses.
///
/// Every `ft robot <command> --format json` call returns this envelope.
/// Use `parse_response` or `RobotResponse::<T>::from_json` for convenience.
#[derive(Debug, Clone)]
pub struct RobotResponse<T> {
    /// `true` when the command succeeded.
    pub ok: bool,
    /// Command-specific payload (present when `ok == true`).
    pub data: Option<T>,
    /// Raw diagnostic payload carried by an `ok=false` envelope's `data`
    /// field. The custom serializer writes this back to wire `data` for
    /// failed envelopes so typed clients can proxy or persist error envelopes
    /// without dropping structured diagnostic context.
    pub error_data: Option<serde_json::Value>,
    /// Human-readable error message (present when `ok == false`).
    pub error: Option<String>,
    /// Machine-readable error code like `"robot.pane_not_found"` (present when `ok == false`).
    pub error_code: Option<String>,
    /// Actionable hint for recovery (present on some errors).
    pub hint: Option<String>,
    /// Wall-clock milliseconds the command took.
    pub elapsed_ms: u64,
    /// ft version that produced this response.
    pub version: String,
    /// Unix epoch milliseconds when the response was generated.
    pub now: u64,
    /// Envelope schema version for forward-compat across ft
    /// releases (br-ft-fpcvz).
    ///
    /// `version` above tracks the BINARY semver; `schema_version`
    /// tracks the ENVELOPE-shape contract independently. A
    /// bug-fix release that adds an envelope field bumps
    /// `schema_version` without necessarily touching the binary
    /// semver; conversely an internal-only release can bump the
    /// binary `version` without changing the envelope shape.
    ///
    /// Clients should compare against
    /// [`RobotResponse::SCHEMA_VERSION`] and route through a
    /// compat layer when they differ.
    ///
    /// Defaults to 1 on incoming envelopes that pre-date the
    /// field, preserving wire-compat with pre-fix servers.
    pub schema_version: u32,
}

impl<T> Serialize for RobotResponse<T>
where
    T: Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let has_wire_data = if self.ok {
            self.data.is_some()
        } else {
            self.error_data.is_some()
        };
        let field_count = 5
            + usize::from(has_wire_data)
            + usize::from(self.error.is_some())
            + usize::from(self.error_code.is_some())
            + usize::from(self.hint.is_some());
        let mut state = serializer.serialize_struct("RobotResponse", field_count)?;
        state.serialize_field("ok", &self.ok)?;
        if self.ok {
            if let Some(data) = &self.data {
                state.serialize_field("data", data)?;
            }
        } else if let Some(error_data) = &self.error_data {
            state.serialize_field("data", error_data)?;
        }
        if let Some(error) = &self.error {
            state.serialize_field("error", error)?;
        }
        if let Some(error_code) = &self.error_code {
            state.serialize_field("error_code", error_code)?;
        }
        if let Some(hint) = &self.hint {
            state.serialize_field("hint", hint)?;
        }
        state.serialize_field("elapsed_ms", &self.elapsed_ms)?;
        state.serialize_field("version", &self.version)?;
        state.serialize_field("now", &self.now)?;
        state.serialize_field("schema_version", &self.schema_version)?;
        state.end()
    }
}

impl<'de, T> Deserialize<'de> for RobotResponse<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireRobotResponse {
            ok: bool,
            #[serde(default)]
            data: Option<serde_json::Value>,
            #[serde(default)]
            error: Option<String>,
            #[serde(default)]
            error_code: Option<String>,
            #[serde(default)]
            hint: Option<String>,
            elapsed_ms: u64,
            version: String,
            now: u64,
            #[serde(default = "default_robot_response_schema_version")]
            schema_version: u32,
        }

        let wire = WireRobotResponse::deserialize(deserializer)?;
        let (data, error_data) = if wire.ok {
            let data = match wire.data {
                Some(value) => Some(T::deserialize(value).map_err(D::Error::custom)?),
                None => None,
            };
            (data, None)
        } else {
            (None, wire.data)
        };

        Ok(Self {
            ok: wire.ok,
            data,
            error_data,
            error: wire.error,
            error_code: wire.error_code,
            hint: wire.hint,
            elapsed_ms: wire.elapsed_ms,
            version: wire.version,
            now: wire.now,
            schema_version: wire.schema_version,
        })
    }
}

/// Initial schema version for [`RobotResponse`]. Bump
/// `RobotResponse::SCHEMA_VERSION` and `default_robot_response_schema_version`
/// in lockstep when the envelope shape changes (br-ft-fpcvz).
const fn default_robot_response_schema_version() -> u32 {
    1
}

impl<T> RobotResponse<T> {
    /// Current envelope schema version (br-ft-fpcvz). Bump in
    /// lockstep with `default_robot_response_schema_version` when
    /// the envelope shape changes — clients compare against this
    /// constant to decide whether they're talking to a newer
    /// server with extra fields.
    ///
    /// The const-assert below binds this constant to the serde
    /// default function so a future bump that touches only one of
    /// them refuses to compile (br-ft-vk4l6).
    pub const SCHEMA_VERSION: u32 = 1;

    /// Build a success envelope wrapping `data`.
    pub fn success(data: T, elapsed_ms: u64) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            ok: true,
            data: Some(data),
            error_data: None,
            error: None,
            error_code: None,
            hint: None,
            elapsed_ms,
            version: crate::VERSION.to_string(),
            now,
            schema_version: Self::SCHEMA_VERSION,
        }
    }
}

/// Compile-time guard binding the serde default function to the public
/// `SCHEMA_VERSION` constant. [ft-vk4l6]
///
/// Pre-fix the lockstep was documentation-only — a bump that updated
/// `RobotResponse::<T>::SCHEMA_VERSION` without also updating
/// `default_robot_response_schema_version` (or vice versa) silently desynced
/// envelopes constructed by the local server from envelopes deserialized
/// from a peer that omitted the `schema_version` field.
///
/// The assertion is monomorphic on `()` since the constant does not depend
/// on `T`, so const-eval can resolve it at compile time.
const _: () = assert!(
    default_robot_response_schema_version() == RobotResponse::<()>::SCHEMA_VERSION,
    "schema_version constant and default fn must move in lockstep — \
     bump both or neither (br-ft-vk4l6 / br-ft-fpcvz forward-compat contract)",
);

impl<T: serde::de::DeserializeOwned> RobotResponse<T> {
    /// Parse a JSON string into a typed response.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// Parse a JSON byte slice into a typed response.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }

    /// Returns the data if `ok == true`, otherwise returns an error with the
    /// error message and code from the response.
    pub fn into_result(self) -> Result<T, RobotError> {
        if self.ok {
            match self.data {
                Some(data) => Ok(data),
                None => Err(RobotError {
                    code: self.error_code,
                    message: "ok=true but data is null".to_string(),
                    hint: None,
                }),
            }
        } else {
            Err(RobotError {
                code: self.error_code,
                message: self.error.unwrap_or_else(|| "unknown error".to_string()),
                hint: self.hint,
            })
        }
    }

    /// Returns the parsed `ErrorCode` if present.
    pub fn parsed_error_code(&self) -> Option<ErrorCode> {
        self.error_code.as_deref().and_then(ErrorCode::parse)
    }
}

/// Error extracted from a failed `RobotResponse`.
#[derive(Debug, Clone)]
pub struct RobotError {
    /// Machine-readable error code (e.g. `"robot.pane_not_found"`).
    pub code: Option<String>,
    /// Human-readable error message.
    pub message: String,
    /// Actionable hint for recovery.
    pub hint: Option<String>,
}

impl std::fmt::Display for RobotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(code) = &self.code {
            write!(f, "[{}] {}", code, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for RobotError {}

// ============================================================================
// Error codes
// ============================================================================

/// Parsed error code from `ft robot` responses.
///
/// Robot mode emits stable string codes like `robot.pane_not_found` and
/// `robot.timeout`. The contract is string-based rather than the internal
/// `FT-*` catalog, so the typed client preserves the exact robot code instead
/// of projecting it onto the internal numeric catalog.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ErrorCode(String);

impl ErrorCode {
    /// Parse a `robot.*` wire error code into an `ErrorCode`.
    pub fn parse(s: &str) -> Option<Self> {
        if !is_valid_robot_error_code(s) {
            return None;
        }
        Some(Self(s.to_string()))
    }

    /// Returns the exact `robot.*` wire code string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the error category.
    ///
    /// This is best-effort classification for the stable public robot surface,
    /// not a projection of the internal `FT-*` catalog.
    pub fn category(&self) -> ErrorCategory {
        match self.as_str() {
            "robot.storage_error"
            | "robot.fts_query_error"
            | "robot.reservation_conflict"
            | "robot.event_not_found"
            | "robot.cursor_discontinuity"
            | "robot.storage_effect_indeterminate" => ErrorCategory::Storage,
            "robot.rule_not_found" => ErrorCategory::Pattern,
            "robot.config_error"
            | "robot.feature_not_available"
            | "robot.invalid_service"
            | "robot.unsupported"
            | "robot.not_implemented"
            | "robot.invalid_args"
            | "robot.unknown_subcommand"
            | "robot.code_not_found"
            | "robot.cass_not_installed" => ErrorCategory::Config,
            "robot.policy_denied"
            | "robot.require_approval"
            | "robot.rate_limited"
            | "robot.approval_error" => ErrorCategory::Policy,
            "robot.timeout" | "robot.cass_timeout" | "robot.cass_error" | "robot.caut_error" => {
                ErrorCategory::Network
            }
            "robot.assignment_not_found" => ErrorCategory::Workflow,
            code if code.starts_with("robot.workflow_")
                || code.starts_with("robot.mission_")
                || code.starts_with("robot.tx_") =>
            {
                ErrorCategory::Workflow
            }
            "robot.wezterm_error"
            | "robot.wezterm_not_found"
            | "robot.wezterm_not_running"
            | "robot.wezterm_socket_not_found"
            | "robot.wezterm_command_failed"
            | "robot.wezterm_mutation_indeterminate"
            | "robot.wezterm_parse_error"
            | "robot.wezterm_output_too_large"
            | "robot.mux_version_skew"
            | "robot.pane_not_found"
            | "robot.circuit_open" => ErrorCategory::Wezterm,
            "robot.internal_error"
            | "robot.cass_invalid_json"
            | "robot.cass_output_too_large"
            | "robot.agent_detection_error" => ErrorCategory::Internal,
            _ => ErrorCategory::Internal,
        }
    }

    /// Returns `true` if this is a retryable error.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.as_str(),
            "robot.wezterm_not_running"
                | "robot.wezterm_socket_not_found"
                | "robot.wezterm_command_failed"
                | "robot.timeout"
                | "robot.cass_timeout"
                | "robot.cass_error"
                | "robot.caut_error"
                | "robot.agent_detection_error"
                | "robot.rate_limited"
                | "robot.mission_reservation_conflict"
                | "robot.mission_rate_limited"
                | "robot.mission_stale_state"
                | "robot.mission_dispatch_error"
                | "robot.mission_approval_expired"
                | "robot.circuit_open"
                // Tx contention is transient — caller waits + retries
                // (see mcp_tools.rs:188-244 emit sites and their hints).
                // [ft-mjaqp]
                | "robot.tx_lock_failed"
                | "robot.tx_in_progress"
        )
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Default actionable hint for a recognized `robot.*` error code.
/// [ft-tzolj]
///
/// Pre-fix the `hint` field on `RobotResponse` / `RobotError` was purely
/// caller-supplied; emit sites that forgot to populate it shipped error
/// responses with `hint: None`, leaving operators to look up the code in
/// external docs. This registry centralises actionable suggestions for the
/// 20+ most-emitted codes so callers can fall back to it when they don't
/// have site-specific guidance:
///
/// ```ignore
/// let hint = caller_hint.or_else(|| {
///     code.as_ref().and_then(robot_types::hint_for)
/// });
/// ```
///
/// Unknown codes return `None` — callers should NOT fabricate a generic
/// hint; absence is a signal that this code needs an entry here. The
/// returned strings are `&'static` so the registry is allocation-free.
#[must_use]
pub fn hint_for(code: &ErrorCode) -> Option<&'static str> {
    Some(match code.as_str() {
        // Wezterm / pane lifecycle
        "robot.pane_not_found" => {
            "Run `ft robot state` to discover live panes; the pane id may have been recycled."
        }
        "robot.wezterm_not_found" => {
            "Install WezTerm or set `FT_WEZTERM_PATH` to the binary location."
        }
        "robot.wezterm_not_running" => {
            "Start WezTerm (or its mux server); the connection target is not listening."
        }
        "robot.wezterm_socket_not_found" => {
            "Verify `FT_WEZTERM_SOCKET` and that the mux server has finished booting."
        }
        "robot.wezterm_command_failed" | "robot.wezterm_error" => {
            "Inspect WezTerm logs; transient failures will resolve after retry."
        }
        "robot.wezterm_mutation_indeterminate" => {
            "The mux mutation may already have taken effect. Reconcile live mux state and verify the intended postcondition; do not blindly retry."
        }
        "robot.wezterm_parse_error" => {
            "WezTerm output didn't match the expected schema — likely a version skew."
        }
        "robot.mux_version_skew" => {
            "This ft and the running mux are from different releases (their codec windows do not overlap). Install matching generations of ft and FrankenTerm.app (see docs/codec-atomic-redeploy.md); `ft doctor --json` shows which socket was dialed. Retrying cannot help."
        }
        "robot.wezterm_output_too_large" => {
            "Inspect backend health and reduce the metadata scope or pane count; retrying the same oversized response cannot succeed."
        }
        "robot.circuit_open" => {
            "Upstream circuit breaker is open; wait for the cooldown window before retrying."
        }
        // Timeouts and rate limits
        "robot.timeout" | "robot.cass_timeout" => {
            "Retry after a short backoff; consider raising the per-call timeout if persistent."
        }
        "robot.rate_limited" => "Back off and retry; the operation tripped the rate limiter.",
        // Policy / approval
        "robot.policy_denied" => {
            "Run `ft why --recent denied` to see which rule blocked the request."
        }
        "robot.require_approval" => {
            "Approve via `ft approve <code>` or wait for the configured approver."
        }
        "robot.approval_error" => "Approval pipeline failed; check the approval-store status.",
        // Storage
        "robot.storage_error" => {
            "Check disk space and storage health (`ft db check`); retry after recovery."
        }
        "robot.fts_query_error" => {
            "Re-issue the query with simpler syntax; FTS5 rejected the input."
        }
        "robot.reservation_conflict" | "robot.event_not_found" => {
            "Refresh local state and retry; the row was modified or removed concurrently."
        }
        "robot.cursor_discontinuity" => {
            "Inspect the structured discontinuity data; resume with the exact original scope or explicitly establish a fresh tail token."
        }
        "robot.storage_effect_indeterminate" => {
            "The storage effect may already be durable. Reconcile the affected state and writer health; do not automatically retry."
        }
        // Tx contention
        "robot.tx_lock_failed" => {
            "Retry the tx operation; the in-process lock registry was poisoned."
        }
        "robot.tx_in_progress" => {
            "Wait for the in-flight wa.tx_run or wa.tx_rollback call for this contract to finish."
        }
        "robot.tx_oversize" | "robot.mission_oversize" => {
            "Payload exceeds the configured size cap; split the request or raise the limit."
        }
        "robot.tx_rollback_proof_missing" => {
            "Do not rerun the commit or rollback. Inspect and reconcile the contract receipts, external effects, and workspace .ft/tx_ledgers records first: missing durable proof does not establish that an external effect was absent. For future new transactions, execute commits through MCP wa.tx_run, `ft tx run`, or `ft robot tx run` so receipts and authoritative proofs are persisted together; do not fabricate receipts."
        }
        "robot.tx_rollback_proof_conflict" => {
            "Do not blindly rerun the commit or rollback. Inspect and reconcile the contract receipts with the workspace .ft/tx_ledgers records first; ambiguous or contradictory durable state may represent an external effect that was already dispatched."
        }
        // Mission lifecycle
        "robot.mission_kill_switch_activated" => {
            "The run's kill-switch level blocked this gate; after investigating the trip cause, rerun with `--kill-switch off`."
        }
        "robot.mission_reservation_conflict" => {
            "Another mission holds the reservation; retry after release."
        }
        "robot.mission_approval_expired" => {
            "Approval window lapsed; re-request approval and retry."
        }
        // Cass external tool
        "robot.cass_not_installed" => {
            "Install via `brew install cass` or set `FT_CASS_BIN` to the binary path."
        }
        "robot.cass_invalid_json" => {
            "Cass returned malformed JSON — capture the raw output for the cass maintainers."
        }
        "robot.cass_output_too_large" => {
            "Reduce the cass query scope; the output exceeded the buffered cap."
        }
        // Config / unsupported
        "robot.config_error" => "Validate frankenterm.toml; the loaded configuration was rejected.",
        "robot.feature_not_available" | "robot.unsupported" | "robot.not_implemented" => {
            "Feature is gated or not built into this binary — check feature flags."
        }
        "robot.invalid_args" | "robot.unknown_subcommand" => {
            "See `ft <command> --help` for the accepted argument shape."
        }
        // Internal — caller cannot recover from these without code changes
        "robot.internal_error" | "robot.agent_detection_error" => {
            "Capture the full stderr and file an issue; this code signals a bug, not a usage error."
        }
        _ => return None,
    })
}

fn is_valid_robot_error_code(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("robot.") else {
        return false;
    };

    let mut saw_segment = false;
    for segment in rest.split('.') {
        if segment.is_empty()
            || !segment
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return false;
        }
        saw_segment = true;
    }

    saw_segment
}

// ============================================================================
// Pane operations
// ============================================================================

/// Response data for `ft robot get-text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetTextData {
    pub pane_id: u64,
    pub text: String,
    pub tail_lines: usize,
    pub escapes_included: bool,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub truncation_info: Option<TruncationInfo>,
}

/// Response data for `ft robot dom ...`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomData {
    pub pane_id: u64,
    pub query: DomQueryKind,
    pub source: String,
    pub confidence: f64,
    pub semantic_data_unavailable: bool,
    pub unavailable_reason: Option<String>,
    pub requested_command_index: Option<i64>,
    pub zones: Vec<DomSemanticZone>,
    pub command: Option<DomCommandData>,
    pub output: Option<DomCommandOutputData>,
    pub exit_code: Option<DomExitCodeData>,
}

/// `ft robot dom` query kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomQueryKind {
    Zones,
    LastCommand,
    OutputOf,
    ExitCode,
}

/// Semantic zone entry returned by `ft robot dom`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomSemanticZone {
    pub start_y: isize,
    pub start_x: usize,
    pub end_y: isize,
    pub end_x: usize,
    pub semantic_type: DomSemanticZoneKind,
    pub text: String,
}

/// Semantic type for a `ft robot dom` zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomSemanticZoneKind {
    Prompt,
    Input,
    Output,
}

/// Command input selected by a `ft robot dom` query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomCommandData {
    pub command_index: i64,
    pub text: String,
    pub zone: DomSemanticZone,
}

/// Command output selected by a `ft robot dom output-of` query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomCommandOutputData {
    pub command_index: i64,
    pub text: String,
    pub zone: DomSemanticZone,
}

/// Exit status selected by a `ft robot dom exit-code` query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomExitCodeData {
    pub command_index: i64,
    pub code: i32,
}

/// `ft robot dom` grid-backed query kind for panes without OSC 133 zones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomGridQueryKind {
    CursorLine,
    BottomRows,
    ScreenDiffSinceSeq,
}

/// One terminal grid row returned by a grid-backed DOM query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomGridRowData {
    pub y: isize,
    pub text: String,
    pub last_changed_seq: u64,
}

/// Cursor location plus the row currently containing the cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomGridCursorData {
    pub x: usize,
    pub y: isize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row: Option<DomGridRowData>,
}

/// Rows that changed after a caller-provided screen sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomGridDiffData {
    pub since_seq: u64,
    pub current_seq: u64,
    /// False means the requested sequence predates retained row-change metadata.
    pub complete: bool,
    pub changed_rows: Vec<DomGridRowData>,
}

/// Response data for grid-backed DOM primitives on TUI/alt-screen panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomGridData {
    pub pane_id: u64,
    pub query: DomGridQueryKind,
    pub source: String,
    pub confidence: f64,
    pub grid_data_unavailable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub alt_screen: bool,
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<DomGridCursorData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<DomGridRowData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<DomGridDiffData>,
}

/// Response data for batched `ft robot get-text --panes ...` and `--all`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchGetTextData {
    pub pane_ids: Vec<u64>,
    pub tail_lines: usize,
    pub escapes_included: bool,
    pub results: BTreeMap<u64, PaneTextResult>,
}

/// Response data for `ft robot state --include-text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateWithTextData {
    pub panes: Vec<PaneStateData>,
    pub tail_lines: usize,
    pub escapes_included: bool,
    pub pane_text: BTreeMap<u64, PaneTextResult>,
}

/// Pane metadata entry returned by `ft robot state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneStateData {
    pub pane_id: u64,
    #[serde(default)]
    pub pane_uuid: Option<String>,
    pub tab_id: u64,
    pub window_id: u64,
    pub domain: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub observed: bool,
    #[serde(default)]
    pub ignore_reason: Option<String>,
    /// Authoritative vs inferred state classification, provenance, incarnation,
    /// interval, capture gaps, and freshness (GH #167).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<crate::verified_pane_state::VerifiedPaneStateClassification>,
}

/// Per-pane result entry for batch pane text reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PaneTextResult {
    Ok {
        text: String,
        #[serde(default)]
        truncated: bool,
        #[serde(default)]
        truncation_info: Option<TruncationInfo>,
    },
    Error {
        code: String,
        message: String,
        #[serde(default)]
        hint: Option<String>,
    },
}

/// Truncation details when pane output exceeds limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_bytes: Option<usize>,
    pub returned_bytes: usize,
    pub original_lines: usize,
    pub returned_lines: usize,
}

/// Response data for `ft robot send`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendData {
    pub pane_id: u64,
    pub injection: serde_json::Value,
    #[serde(default)]
    pub wait_for: Option<WaitForData>,
    #[serde(default)]
    pub verification_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<SubmitReceipt>,
}

/// Durable submission state for a mutating send operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitReceiptState {
    Submitted,
    QueuedBehindOperation,
    StuckInComposer,
    PaneCrashedToShell,
    VerificationUnavailable,
    PolicyDenied,
    RequiresApproval,
    SendFailed,
}

impl SubmitReceiptState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::QueuedBehindOperation => "queued_behind_operation",
            Self::StuckInComposer => "stuck_in_composer",
            Self::PaneCrashedToShell => "pane_crashed_to_shell",
            Self::VerificationUnavailable => "verification_unavailable",
            Self::PolicyDenied => "policy_denied",
            Self::RequiresApproval => "requires_approval",
            Self::SendFailed => "send_failed",
        }
    }
}

/// Caller-selected strength for verified submit receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitGuaranteeLevel {
    /// Only prove the policy-approved write call completed.
    Write,
    /// Prove the text reached the agent composer or moved beyond it.
    Composer,
    /// Prove the text was submitted or queued behind an active operation.
    Submitted,
    /// Prove the submit produced working/output evidence, not just a cleared composer.
    Working,
}

impl Default for SubmitGuaranteeLevel {
    fn default() -> Self {
        Self::Write
    }
}

impl SubmitGuaranteeLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Composer => "composer",
            Self::Submitted => "submitted",
            Self::Working => "working",
        }
    }

    #[must_use]
    pub const fn requires_submit_profile(self) -> bool {
        !matches!(self, Self::Write)
    }

    #[must_use]
    pub fn is_met_by(self, state: SubmitReceiptState, evidence_rule_ids: &[String]) -> bool {
        match self {
            Self::Write => matches!(
                state,
                SubmitReceiptState::Submitted
                    | SubmitReceiptState::QueuedBehindOperation
                    | SubmitReceiptState::StuckInComposer
            ),
            Self::Composer => matches!(
                state,
                SubmitReceiptState::Submitted
                    | SubmitReceiptState::QueuedBehindOperation
                    | SubmitReceiptState::StuckInComposer
            ),
            Self::Submitted => matches!(
                state,
                SubmitReceiptState::Submitted | SubmitReceiptState::QueuedBehindOperation
            ),
            Self::Working => {
                state == SubmitReceiptState::Submitted
                    && evidence_rule_ids
                        .iter()
                        .any(|rule| is_canonical_submit_working_evidence(rule))
            }
        }
    }
}

fn is_canonical_submit_working_evidence(rule_id: &str) -> bool {
    let Some(evidence) = rule_id.strip_prefix("submit_profile:") else {
        return false;
    };

    for semantic_kind in [
        "semantic_output_after_input",
        "canary_semantic_output_after_input",
    ] {
        if let Some(profile_id) = evidence.strip_suffix(semantic_kind) {
            let Some(profile_id) = profile_id.strip_suffix(':') else {
                continue;
            };
            return is_canonical_submit_profile_id(profile_id);
        }
    }

    let Some((profile_and_kind, index_text)) = evidence.rsplit_once(':') else {
        return false;
    };
    let Some(profile_id) = profile_and_kind.strip_suffix(":working_state") else {
        return false;
    };
    let Ok(index) = index_text.parse::<usize>() else {
        return false;
    };

    is_canonical_submit_profile_id(profile_id) && index.to_string() == index_text
}

fn is_canonical_submit_profile_id(profile_id: &str) -> bool {
    !profile_id.is_empty()
        && !profile_id.contains(':')
        && !profile_id.chars().any(char::is_whitespace)
        && profile_id.contains('.')
        && profile_id.split('.').all(|segment| !segment.is_empty())
}

fn default_submit_guarantee_met() -> bool {
    true
}

/// Idempotent send receipt persisted with the corresponding audit action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitReceipt {
    pub state: SubmitReceiptState,
    #[serde(default)]
    pub guarantee_level: SubmitGuaranteeLevel,
    #[serde(default = "default_submit_guarantee_met")]
    pub guarantee_met: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_version: Option<String>,
    pub attempts: u32,
    #[serde(default)]
    pub evidence_rule_ids: Vec<String>,
    pub elapsed_ms: u64,
    pub polls: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_after: Option<String>,
    pub idempotency_key: String,
}

/// Wait-for result data (used by send and wait-for commands).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitForData {
    pub pane_id: u64,
    pub pattern: String,
    pub matched: bool,
    pub elapsed_ms: u64,
    pub polls: usize,
    #[serde(default)]
    pub is_regex: bool,
    /// Structured verified wait evaluation outcome, provenance, incarnation,
    /// freshness, and leak-free diagnostics (GH #167).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<crate::verified_pane_state::VerifiedWaitOutcome>,
}

// ============================================================================
// Search & Events
// ============================================================================

/// Response data for `ft robot search`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchData {
    pub query: String,
    pub results: Vec<SearchHit>,
    pub total_hits: usize,
    pub limit: usize,
    #[serde(default)]
    pub pane_filter: Option<u64>,
    #[serde(default)]
    pub since_filter: Option<i64>,
    #[serde(default)]
    pub until_filter: Option<i64>,
    /// Search mode used (fts5, lexical, semantic, hybrid, two-tier).
    #[serde(default)]
    pub mode: Option<String>,
    /// Tier-level metrics from the search pipeline.
    #[serde(default)]
    pub metrics: Option<serde_json::Value>,
}

/// Individual search result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub segment_id: i64,
    pub pane_id: u64,
    pub seq: u64,
    pub captured_at: i64,
    #[serde(deserialize_with = "crate::deserialize_finite_f64")]
    pub score: f64,
    #[serde(default)]
    pub snippet: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    /// Semantic similarity score (when using semantic/hybrid mode).
    #[serde(default, deserialize_with = "crate::deserialize_optional_finite_f64")]
    pub semantic_score: Option<f64>,
    /// Fused rank position from RRF (when using hybrid mode).
    #[serde(default)]
    pub fusion_rank: Option<usize>,
}

/// Response data for `ft robot search-index stats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchIndexStatsData {
    pub index_dir: String,
    pub state_path: String,
    pub format_version: u32,
    pub document_count: usize,
    pub segment_count: usize,
    pub index_size_bytes: u64,
    pub pending_docs: usize,
    pub max_index_size_bytes: u64,
    pub ttl_days: u64,
    pub flush_interval_secs: u64,
    pub flush_docs_threshold: usize,
    #[serde(default)]
    pub newest_captured_at_ms: Option<i64>,
    #[serde(default)]
    pub oldest_captured_at_ms: Option<i64>,
    #[serde(default)]
    pub freshness_age_ms: Option<i64>,
    #[serde(default)]
    pub last_update_ts: Option<i64>,
    #[serde(default)]
    pub source_counts: BTreeMap<String, usize>,
    #[serde(default)]
    pub embedder_tiers_available: Vec<String>,
    pub background_job_status: String,
    pub indexing_error_count: usize,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Per-result scoring breakdown for `ft robot search --explain`.
///
/// Provides full visibility into how each search result was scored across
/// the multi-tier pipeline: lexical (BM25), semantic similarity, RRF fusion,
/// and optional cross-encoder reranking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchScoringBreakdown {
    /// BM25 lexical score (if lexical/hybrid mode).
    #[serde(default, deserialize_with = "crate::deserialize_optional_finite_f64")]
    pub bm25_score: Option<f64>,
    /// Matching terms from the lexical query (highlighted).
    #[serde(default)]
    pub matching_terms: Vec<String>,
    /// Semantic cosine similarity score (if semantic/hybrid mode).
    #[serde(default, deserialize_with = "crate::deserialize_optional_finite_f64")]
    pub semantic_similarity: Option<f64>,
    /// Embedder tier that produced the semantic vector.
    #[serde(default)]
    pub embedder_tier: Option<String>,
    /// Reciprocal Rank Fusion rank position (1-based).
    #[serde(default)]
    pub rrf_rank: Option<usize>,
    /// RRF fused score.
    #[serde(default, deserialize_with = "crate::deserialize_optional_finite_f64")]
    pub rrf_score: Option<f64>,
    /// Cross-encoder reranker score (if quality tier completed).
    #[serde(default, deserialize_with = "crate::deserialize_optional_finite_f64")]
    pub reranker_score: Option<f64>,
    /// Final combined score used for ordering.
    #[serde(deserialize_with = "crate::deserialize_finite_f64")]
    pub final_score: f64,
}

/// Extended search hit with per-result scoring explanation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainedSearchHit {
    /// Base search hit fields.
    #[serde(flatten)]
    pub hit: SearchHit,
    /// Detailed scoring breakdown.
    pub scoring: SearchScoringBreakdown,
}

/// Response data for `ft robot search --explain`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchExplainData {
    pub query: String,
    pub results: Vec<ExplainedSearchHit>,
    pub total_hits: usize,
    pub limit: usize,
    #[serde(default)]
    pub pane_filter: Option<u64>,
    /// Search mode used.
    pub mode: String,
    /// Pipeline timing breakdown.
    #[serde(default)]
    pub timing: Option<SearchPipelineTiming>,
    /// Two-tier metrics from the search pipeline.
    #[serde(default)]
    pub tier_metrics: Option<serde_json::Value>,
}

/// Timing breakdown for the search pipeline phases.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchPipelineTiming {
    /// Total query time in microseconds.
    pub total_us: u64,
    /// Lexical retrieval time in microseconds.
    #[serde(default)]
    pub lexical_us: Option<u64>,
    /// Semantic retrieval time in microseconds.
    #[serde(default)]
    pub semantic_us: Option<u64>,
    /// RRF fusion time in microseconds.
    #[serde(default)]
    pub fusion_us: Option<u64>,
    /// Reranking time in microseconds.
    #[serde(default)]
    pub rerank_us: Option<u64>,
}

/// Phase marker for streaming JSONL search output.
///
/// Emitted between result batches in `--format jsonl` to indicate
/// which tier of the search pipeline produced the following results.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SearchStreamPhase {
    /// Fast tier results (hash embedder + BM25).
    #[serde(rename = "phase_fast")]
    Fast { result_count: usize },
    /// Quality tier results (FastEmbed semantic retrieval + optional reranking).
    #[serde(rename = "phase_quality")]
    Quality { result_count: usize },
    /// Search complete.
    #[serde(rename = "phase_done")]
    Done { total_results: usize, total_us: u64 },
}

/// Indexing pipeline status for `ft robot search-index pipeline`.
///
/// Extends `SearchIndexStatsData` with pipeline-level operational state
/// from [`ContentIndexingPipeline`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchPipelineStatusData {
    /// Pipeline lifecycle state (running, paused, stopped).
    pub state: String,
    /// Per-pane watermark info.
    pub watermarks: Vec<PipelineWatermarkInfo>,
    /// Total indexing ticks performed.
    pub total_ticks: u64,
    /// Total documents indexed across all panes.
    pub total_docs_indexed: u64,
    /// Total scrollback lines consumed across all panes.
    pub total_lines_consumed: u64,
    /// Index-level stats snapshot.
    #[serde(default)]
    pub index_stats: Option<serde_json::Value>,
}

/// Per-pane watermark info for pipeline status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineWatermarkInfo {
    /// Pane identifier.
    pub pane_id: u64,
    /// Highest captured_at_ms value that has been indexed.
    pub last_indexed_at_ms: i64,
    /// Total documents indexed from this pane.
    pub total_docs_indexed: u64,
    /// Session ID associated with this pane.
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Response for `ft robot search-index pause/resume/rebuild` control commands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchPipelineControlResult {
    /// The action that was performed.
    pub action: String,
    /// Whether the action succeeded.
    pub success: bool,
    /// Pipeline state after the action.
    pub state_after: String,
    /// Optional message providing context.
    #[serde(default)]
    pub message: Option<String>,
}

/// Per-query search pipeline metrics.
///
/// Reports the search mode, fusion parameters, and per-tier performance
/// for observability and debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchMetricsData {
    /// Mode requested by the caller (e.g. "hybrid", "semantic", "lexical").
    pub requested_mode: String,
    /// Mode actually used after fallback logic.
    pub effective_mode: String,
    /// Reason for mode fallback, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    /// RRF fusion parameter k.
    pub rrf_k: u32,
    /// Weight assigned to lexical results in fusion.
    pub lexical_weight: f32,
    /// Weight assigned to semantic results in fusion.
    pub semantic_weight: f32,
    /// Fusion backend used (e.g. "frankensearch_rrf").
    pub fusion_backend: String,
    /// Number of lexical candidate results.
    pub lexical_candidates: usize,
    /// Number of semantic candidate results.
    pub semantic_candidates: usize,
    /// Whether the semantic embedding cache was hit.
    pub semantic_cache_hit: bool,
    /// Semantic tier latency in milliseconds.
    pub semantic_latency_ms: u64,
    /// Number of rows scanned by the semantic tier.
    pub semantic_rows_scanned: usize,
    /// Current semantic budget state (e.g. "nominal", "degraded").
    pub semantic_budget_state: String,
    /// Backoff deadline for semantic tier (epoch ms), if rate-limited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_backoff_until_ms: Option<i64>,
}

/// Response data for `ft robot search-index reindex`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchIndexReindexData {
    pub batch_size: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_filter: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_filter: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_filter: Option<i64>,
    pub scanned_segments: usize,
    pub submitted_docs: usize,
    pub accepted_docs: usize,
    pub skipped_empty_docs: usize,
    pub skipped_duplicate_docs: usize,
    pub skipped_cass_docs: usize,
    pub skipped_resize_pause_docs: usize,
    pub deferred_rate_limited_docs: usize,
    pub flushed_docs: usize,
    pub expired_docs: usize,
    pub evicted_docs: usize,
    pub pane_metadata_docs: usize,
    pub flush_operations: usize,
    pub final_document_count: usize,
    pub final_index_size_bytes: u64,
    #[serde(default)]
    pub source_counts: BTreeMap<String, usize>,
}

/// Response data for `ft robot events`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsData {
    pub events: Vec<EventItem>,
    pub total_count: usize,
    pub limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub start_at_tail: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_filter: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_type_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triage_state_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_filter: Option<String>,
    #[serde(default)]
    pub unhandled_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_filter: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub would_handle: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// Individual event item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventItem {
    pub id: i64,
    pub pane_id: u64,
    pub rule_id: String,
    pub pack_id: String,
    pub event_type: String,
    pub severity: String,
    pub confidence: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Value>,
    pub captured_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handled_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_handle_with: Option<EventWouldHandle>,
}

/// Workflow preview for events dry-run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventWouldHandle {
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_run: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Response data for event annotation/triage mutations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMutationData {
    pub event_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<bool>,
    pub annotations: serde_json::Value,
}

/// Response data for `ft robot events subscriptions` and portable robot
/// subscription introspection queries.
pub type EventSubscriptionsData = crate::event_stream::SubscriptionQueryResponse;

fn robot_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn robot_error_response<T>(
    code: impl Into<String>,
    message: impl Into<String>,
    hint: Option<String>,
    error_data: Option<serde_json::Value>,
    elapsed_ms: u64,
) -> RobotResponse<T> {
    RobotResponse {
        ok: false,
        data: None,
        error_data,
        error: Some(message.into()),
        error_code: Some(code.into()),
        hint,
        elapsed_ms,
        version: crate::VERSION.to_string(),
        now: robot_now_ms(),
        schema_version: RobotResponse::<T>::SCHEMA_VERSION,
    }
}

/// Portable robot API query against an authoritative [`crate::event_stream::SubscriptionRegistry`].
///
/// Enforces query version validation, bounded limits, strict caller-scope
/// isolation (hidden subscriptions affect neither counts nor returned errors),
/// and explicit differentiation between an unavailable registry (`None`) and a
/// verified empty registry (`Some(reg)` with 0 visible subscriptions).
#[must_use]
pub fn query_robot_subscriptions(
    registry: Option<&crate::event_stream::SubscriptionRegistry>,
    request: &crate::event_stream::SubscriptionQueryRequest,
    caller_scope: Option<&str>,
    elapsed_ms: u64,
) -> RobotResponse<EventSubscriptionsData> {
    use crate::event_stream::{SUBSCRIPTION_QUERY_VERSION, SubscriptionQueryResponse};

    if request.version != SUBSCRIPTION_QUERY_VERSION {
        return robot_error_response(
            "robot.subscriptions.unsupported_version",
            format!(
                "unsupported subscription query version {}; expected {}",
                request.version, SUBSCRIPTION_QUERY_VERSION
            ),
            Some(format!("Pass version={SUBSCRIPTION_QUERY_VERSION}.")),
            None,
            elapsed_ms,
        );
    }

    let Some(registry) = registry else {
        let unavailable = SubscriptionQueryResponse::unavailable(request);
        return robot_error_response(
            "robot.subscriptions.unavailable",
            "subscription registry unavailable",
            Some(
                "Ensure the watcher service is running with an active subscription registry."
                    .to_string(),
            ),
            serde_json::to_value(unavailable).ok(),
            elapsed_ms,
        );
    };

    match registry.query_scoped(request, caller_scope) {
        Ok(data) => RobotResponse::success(data, elapsed_ms),
        Err(err) => robot_error_response(err.code(), err.to_string(), None, None, elapsed_ms),
    }
}

/// Convert an [`crate::ipc::IpcClient::list_subscriptions_with_cx`] outcome
/// into a canonical portable [`RobotResponse<EventSubscriptionsData>`] envelope.
#[must_use]
pub fn robot_subscriptions_from_ipc_response(
    request: &crate::event_stream::SubscriptionQueryRequest,
    ipc_result: Result<crate::ipc::IpcResponse, crate::events::UserVarError>,
    elapsed_ms: u64,
) -> RobotResponse<EventSubscriptionsData> {
    use crate::event_stream::SubscriptionQueryResponse;

    match ipc_result {
        Ok(resp) if resp.ok => match resp
            .data
            .map(serde_json::from_value::<EventSubscriptionsData>)
        {
            Some(Ok(data)) => RobotResponse::success(data, elapsed_ms),
            Some(Err(err)) => robot_error_response(
                "robot.subscriptions.invalid_response",
                format!("failed to decode subscription registry response: {err}"),
                None,
                None,
                elapsed_ms,
            ),
            None => robot_error_response(
                "robot.subscriptions.invalid_response",
                "watcher returned ok=true without subscription payload",
                None,
                None,
                elapsed_ms,
            ),
        },
        Ok(resp) => {
            let code = resp
                .error_code
                .unwrap_or_else(|| "robot.subscriptions.query_failed".to_string());
            let message = resp
                .error
                .unwrap_or_else(|| "subscription query failed".to_string());
            robot_error_response(code, message, resp.hint, resp.data, elapsed_ms)
        }
        Err(err) => {
            let unavailable = SubscriptionQueryResponse::unavailable(request);
            robot_error_response(
                "robot.subscriptions.unavailable",
                format!("subscription registry unavailable: {err}"),
                Some(
                    "Start the watcher service (`ft watch`) and verify IPC socket permissions/token."
                        .to_string(),
                ),
                serde_json::to_value(unavailable).ok(),
                elapsed_ms,
            )
        }
    }
}

// ============================================================================
// Agent Inventory
// ============================================================================

/// Response data for `ft robot agents list` / `ft robot agents inventory`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInventoryData {
    /// Agents detected via filesystem probes.
    pub installed: Vec<InstalledAgentInfo>,
    /// Agents currently active in panes, keyed by pane_id.
    pub running: std::collections::BTreeMap<u64, RunningAgentInfo>,
    /// Aggregate counts.
    pub summary: AgentInventorySummary,
    /// Whether the `agent-detection` feature is compiled in.
    pub filesystem_detection_available: bool,
}

/// Schema version for active-agent health snapshots.
pub const ACTIVE_AGENT_HEALTH_SCHEMA_VERSION: u32 = 1;

/// Per-agent evidence entries are intentionally bounded so robot responses
/// remain suitable for repeated operator polling.
pub const ACTIVE_AGENT_HEALTH_MAX_EVIDENCE_LINKS: usize = 8;

/// Per-agent risk lists are bounded for the same reason as evidence links.
pub const ACTIVE_AGENT_HEALTH_MAX_RISK_FLAGS: usize = 12;

/// Joined active-agent health response for operator convergence views.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveAgentHealthData {
    /// Schema version for forward-compatible robot/MCP payloads.
    pub schema_version: u32,
    /// Epoch milliseconds when the snapshot was assembled.
    pub generated_at_ms: u64,
    /// Per-agent records after response bounds have been applied.
    pub agents: Vec<ActiveAgentHealthRecord>,
    /// Aggregate counts derived from `agents`.
    pub summary: ActiveAgentHealthSummary,
    /// Number of records omitted by `from_agents_bounded`.
    #[serde(default)]
    pub truncated_agents: usize,
}

impl ActiveAgentHealthData {
    /// Build an untruncated snapshot and derive summary counts from the records.
    #[must_use]
    pub fn new(generated_at_ms: u64, agents: Vec<ActiveAgentHealthRecord>) -> Self {
        Self::from_agents_bounded(generated_at_ms, agents, usize::MAX)
    }

    /// Build a bounded snapshot, truncating per-agent evidence/risk lists and
    /// limiting the number of returned agents to `max_agents`.
    #[must_use]
    pub fn from_agents_bounded(
        generated_at_ms: u64,
        agents: Vec<ActiveAgentHealthRecord>,
        max_agents: usize,
    ) -> Self {
        let total_agents = agents.len();
        let bounded_agents: Vec<ActiveAgentHealthRecord> = agents
            .into_iter()
            .take(max_agents)
            .map(ActiveAgentHealthRecord::bounded)
            .collect();
        let truncated_agents = total_agents.saturating_sub(bounded_agents.len());
        let summary = ActiveAgentHealthSummary::from_records(&bounded_agents);

        Self {
            schema_version: ACTIVE_AGENT_HEALTH_SCHEMA_VERSION,
            generated_at_ms,
            agents: bounded_agents,
            summary,
            truncated_agents,
        }
    }
}

/// Aggregate active-agent health counts.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveAgentHealthSummary {
    pub total_agents: usize,
    pub idle_agents: usize,
    pub active_agents: usize,
    pub stuck_agents: usize,
    pub rate_limited_agents: usize,
    pub converged_agents: usize,
    pub unknown_agents: usize,
    pub high_risk_agents: usize,
    pub needs_human_action: usize,
    pub missing_bead_assignment: usize,
    pub missing_proof_lane: usize,
}

impl ActiveAgentHealthSummary {
    /// Derive summary counters from per-agent records.
    #[must_use]
    pub fn from_records(records: &[ActiveAgentHealthRecord]) -> Self {
        let mut summary = Self {
            total_agents: records.len(),
            ..Self::default()
        };

        for record in records {
            match record.state {
                ActiveAgentConvergenceState::Idle => summary.idle_agents += 1,
                ActiveAgentConvergenceState::Active => summary.active_agents += 1,
                ActiveAgentConvergenceState::Stuck => summary.stuck_agents += 1,
                ActiveAgentConvergenceState::RateLimited => summary.rate_limited_agents += 1,
                ActiveAgentConvergenceState::Converged => summary.converged_agents += 1,
                ActiveAgentConvergenceState::Unknown => summary.unknown_agents += 1,
            }

            if record
                .risk_flags
                .iter()
                .any(AgentHealthRiskFlag::is_high_or_critical)
            {
                summary.high_risk_agents += 1;
            }

            if record.recommended_action.requires_human_action() {
                summary.needs_human_action += 1;
            }

            if record.bead.is_none() {
                summary.missing_bead_assignment += 1;
            }

            if record.proof_lane.is_none() {
                summary.missing_proof_lane += 1;
            }
        }

        summary
    }
}

/// One active-agent health row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveAgentHealthRecord {
    /// Stable agent identifier from Agent Mail, pane inventory, or fallback slug.
    pub agent_id: String,
    /// Human-facing agent name when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// Canonical provider slug such as `codex`, `claude`, or `gemini`.
    pub provider: String,
    /// Pane id when this record is attached to a live pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<u64>,
    /// Current working directory reported by the pane or agent tracker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Joined convergence classification.
    pub state: ActiveAgentConvergenceState,
    /// Age of the last state transition or evidence refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_age_ms: Option<u64>,
    /// Current Beads assignment, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bead: Option<AgentHealthBeadRef>,
    /// Latest commit attributed to this agent, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_commit: Option<AgentHealthCommitRef>,
    /// Most relevant proof lane for the current assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_lane: Option<AgentHealthProofLane>,
    /// Bounded risk flags supporting the recommendation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_flags: Vec<AgentHealthRiskFlag>,
    /// Next recommended operator or robot action.
    pub recommended_action: AgentHealthRecommendedAction,
    /// Bounded evidence references. These are links/ids, not raw pane text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<AgentHealthEvidenceLink>,
    /// Confidence in the joined state.
    pub confidence: AgentHealthConfidence,
}

impl ActiveAgentHealthRecord {
    /// Return a copy with bounded risk/evidence vectors.
    #[must_use]
    pub fn bounded(mut self) -> Self {
        self.evidence
            .truncate(ACTIVE_AGENT_HEALTH_MAX_EVIDENCE_LINKS);
        self.risk_flags.truncate(ACTIVE_AGENT_HEALTH_MAX_RISK_FLAGS);
        self
    }

    /// Whether a `stuck` classification is backed by non-placeholder evidence.
    #[must_use]
    pub fn has_actionable_stuck_evidence(&self) -> bool {
        self.state == ActiveAgentConvergenceState::Stuck
            && self
                .evidence
                .iter()
                .any(AgentHealthEvidenceLink::can_support_stuck_state)
    }

    /// Whether the record only knows about placeholder idle text.
    #[must_use]
    pub fn has_only_placeholder_idle_evidence(&self) -> bool {
        !self.evidence.is_empty()
            && self
                .evidence
                .iter()
                .all(|e| e.kind == AgentHealthEvidenceKind::PlaceholderIdleText)
    }
}

/// Joined convergence state for an active agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveAgentConvergenceState {
    Idle,
    Active,
    Stuck,
    RateLimited,
    Converged,
    Unknown,
}

/// Confidence bucket for inferred health state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHealthConfidence {
    None,
    Low,
    Medium,
    High,
}

/// Current Beads assignment for an agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHealthBeadRef {
    pub id: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_age_ms: Option<u64>,
}

/// Latest commit attributed to an agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHealthCommitRef {
    pub sha: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed: Option<bool>,
}

/// Proof lane attached to the current assignment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHealthProofLane {
    pub command: String,
    pub status: AgentHealthProofStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_uri: Option<String>,
}

/// Proof status exposed in the agent health model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHealthProofStatus {
    Unknown,
    NotRequired,
    Queued,
    Running,
    Passed,
    Failed,
    SkippedNotProven,
}

/// Risk flag attached to an agent health row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHealthRiskFlag {
    pub code: AgentHealthRiskCode,
    pub severity: AgentHealthRiskSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_index: Option<usize>,
}

impl AgentHealthRiskFlag {
    #[must_use]
    pub fn is_high_or_critical(&self) -> bool {
        matches!(
            self.severity,
            AgentHealthRiskSeverity::High | AgentHealthRiskSeverity::Critical
        )
    }
}

/// Machine-readable risk code for operator filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHealthRiskCode {
    UnknownAgent,
    StalePaneState,
    StaleBeadClaim,
    NoBeadAssignment,
    ProofMissing,
    ProofFailed,
    RateLimited,
    UncommittedWork,
    DirtyWorkspace,
    CrossAgentConflict,
    PlaceholderIdleOnly,
    HumanReviewRequired,
}

/// Risk severity for an active-agent health flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHealthRiskSeverity {
    Low,
    Medium,
    High,
    Critical,
}

/// Recommended next action for an agent row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHealthRecommendedAction {
    pub kind: AgentHealthRecommendedActionKind,
    pub confidence: AgentHealthConfidence,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_indices: Vec<usize>,
}

impl AgentHealthRecommendedAction {
    #[must_use]
    pub fn requires_human_action(&self) -> bool {
        self.kind == AgentHealthRecommendedActionKind::EscalateHuman
    }
}

/// Operator action categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHealthRecommendedActionKind {
    None,
    ContinueWork,
    Wait,
    InspectPane,
    RunProofLane,
    ReassignBead,
    ReopenBead,
    MarkConverged,
    EscalateHuman,
    Unknown,
}

/// Evidence reference supporting a health row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentHealthEvidenceLink {
    pub kind: AgentHealthEvidenceKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl AgentHealthEvidenceLink {
    #[must_use]
    pub fn can_support_stuck_state(&self) -> bool {
        self.kind != AgentHealthEvidenceKind::PlaceholderIdleText
    }
}

/// Evidence kind used for health-state attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHealthEvidenceKind {
    PaneState,
    BeadsAssignment,
    GitCommit,
    ProofLane,
    AgentMail,
    RobotEvent,
    PlaceholderIdleText,
    ManualNote,
}

/// Individual installed agent from filesystem detection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledAgentInfo {
    /// Canonical agent slug (e.g. "claude", "codex", "gemini").
    pub slug: String,
    /// Human-readable display name (e.g. "Claude Code", "Codex").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Whether the agent was detected on this machine.
    pub detected: bool,
    /// Human-readable evidence strings from probes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    /// Filesystem root paths that were found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub root_paths: Vec<String>,
    /// Path to agent's configuration file, if found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    /// Path to agent binary, if found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    /// Detected agent version string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Agent currently active in a pane (from correlator).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningAgentInfo {
    /// Canonical agent slug.
    pub slug: String,
    /// Human-readable display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Inferred agent state: "starting", "working", "rate_limited",
    /// "waiting_approval", "idle", "active", "unknown".
    pub state: String,
    /// Session ID extracted from agent output, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// How this agent was detected.
    pub source: String,
    /// Pane ID where this agent is running.
    pub pane_id: u64,
}

/// Aggregate counts for agent inventory.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AgentInventorySummary {
    /// Number of distinct agents detected on filesystem.
    pub installed_count: usize,
    /// Number of panes with an active agent.
    pub running_count: usize,
    /// Number of installed agents that have configuration files.
    pub configured_count: usize,
    /// Number of installed agents not currently running.
    pub installed_but_idle_count: usize,
}

/// Response data for `ft robot agents detect --refresh`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDetectRefreshResult {
    /// Whether the refresh was performed.
    pub refreshed: bool,
    /// Number of agents detected after refresh.
    pub detected_count: usize,
    /// Total agents probed.
    pub total_probed: usize,
    /// Optional message (e.g. "feature not available").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl From<&crate::agent_correlator::InstalledAgentInventoryEntry> for InstalledAgentInfo {
    fn from(entry: &crate::agent_correlator::InstalledAgentInventoryEntry) -> Self {
        Self {
            slug: entry.slug.clone(),
            display_name: None,
            detected: entry.detected,
            evidence: entry.evidence.clone(),
            root_paths: entry.root_paths.clone(),
            config_path: entry.config_path.clone(),
            binary_path: entry.binary_path.clone(),
            version: entry.version.clone(),
        }
    }
}

impl From<(u64, &crate::agent_correlator::RunningAgentInventoryEntry)> for RunningAgentInfo {
    fn from((pane_id, entry): (u64, &crate::agent_correlator::RunningAgentInventoryEntry)) -> Self {
        Self {
            slug: entry.slug.clone(),
            display_name: None,
            state: entry.state.clone(),
            session_id: entry.session_id.clone(),
            source: match entry.source {
                crate::agent_correlator::DetectionSource::PatternEngine => "pattern_engine",
                crate::agent_correlator::DetectionSource::FleetSpawn => "fleet_spawn",
                crate::agent_correlator::DetectionSource::PaneTitle => "pane_title",
                crate::agent_correlator::DetectionSource::ProcessName => "process_name",
                crate::agent_correlator::DetectionSource::ScreenText => "screen_text",
            }
            .to_string(),
            pane_id,
        }
    }
}

impl From<&crate::agent_correlator::AgentInventory> for AgentInventoryData {
    fn from(inv: &crate::agent_correlator::AgentInventory) -> Self {
        let installed: Vec<InstalledAgentInfo> =
            inv.installed.iter().map(InstalledAgentInfo::from).collect();
        let running: std::collections::BTreeMap<u64, RunningAgentInfo> = inv
            .running
            .iter()
            .map(|(&pid, entry)| (pid, RunningAgentInfo::from((pid, entry))))
            .collect();

        let running_slugs: std::collections::HashSet<&str> =
            running.values().map(|r| r.slug.as_str()).collect();
        let installed_count = installed.iter().filter(|a| a.detected).count();
        let running_count = running.len();
        let configured_count = installed.iter().filter(|a| a.config_path.is_some()).count();
        let installed_but_idle_count = installed
            .iter()
            .filter(|a| a.detected && !running_slugs.contains(a.slug.as_str()))
            .count();

        Self {
            installed,
            running,
            summary: AgentInventorySummary {
                installed_count,
                running_count,
                configured_count,
                installed_but_idle_count,
            },
            filesystem_detection_available: crate::agent_correlator::filesystem_detection_available(
            ),
        }
    }
}

// ============================================================================
// Agent Configuration (ft-dr6zv.2.4)
// ============================================================================

/// Response data for `ft robot agents configure`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfigureData {
    /// Results per agent.
    pub results: Vec<AgentConfigureResultItem>,
    /// Total agents processed.
    pub total: usize,
    /// Number of files created.
    pub created: usize,
    /// Number of files updated (append or replace).
    pub updated: usize,
    /// Number of files skipped (already current).
    pub skipped: usize,
    /// Number of errors.
    pub errors: usize,
}

/// Per-agent result in a configure operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfigureResultItem {
    /// Agent slug.
    pub slug: String,
    /// Human-readable agent name.
    pub display_name: String,
    /// What action was taken.
    pub action: String,
    /// Target file path; project scope is workspace-relative, global scope is
    /// absolute when the detected root can be resolved.
    pub filename: String,
    /// Whether a backup was created before modification.
    pub backup_created: bool,
    /// Error message if this agent's config generation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response data for `ft robot agents configure --dry-run`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfigureDryRunData {
    /// Plan items showing what would happen.
    pub plan: Vec<AgentConfigurePlanItem>,
    /// Total agents in the plan.
    pub total: usize,
    /// How many would create new files.
    pub would_create: usize,
    /// How many would modify existing files.
    pub would_modify: usize,
    /// How many would be skipped.
    pub would_skip: usize,
    /// How many agents could not be prepared for configuration.
    pub errors: usize,
}

/// A single item in a configure dry-run plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfigurePlanItem {
    /// Agent slug.
    pub slug: String,
    /// Human-readable agent name.
    pub display_name: String,
    /// Config file type (e.g. "claude_md", "agents_md").
    pub config_kind: String,
    /// Where the file would be placed.
    pub scope: String,
    /// Target file path; project scope is workspace-relative, global scope is
    /// absolute when the detected root can be resolved.
    pub filename: String,
    /// Whether the target file already exists.
    pub file_exists: bool,
    /// Whether the FrankenTerm section already exists in the file.
    /// When planning fails before the file can be inspected, `false` may also
    /// mean the section presence is unknown.
    pub section_exists: bool,
    /// What action would be taken.
    pub action: String,
    /// Preview of the content that would be written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_preview: Option<String>,
    /// Error message when dry-run planning for this agent failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ============================================================================
// Agent Subspace RPC (ft-7h5da.11.11)
// ============================================================================

/// Version for the terminal-bypass agent-subspace RPC receipt contract.
pub const AGENT_SUBSPACE_RPC_SCHEMA_VERSION: u32 = 1;

/// Canonical route for inter-agent RPC that must not ride terminal scrollback.
pub const AGENT_SUBSPACE_RPC_ROUTE: &str = "wa://subspace/rpc";

/// Initial payload cap for one subspace RPC request.
///
/// This is intentionally smaller than the distributed wire-protocol cap. The
/// surface is for coordination messages and compact structured payloads, not
/// bulk artifact transfer.
pub const AGENT_SUBSPACE_RPC_MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// Serialization accepted by the first subspace RPC contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSubspaceRpcSerialization {
    Json,
}

/// Policy decision recorded for an agent-subspace RPC request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSubspaceRpcPolicyDecision {
    Allow,
    Deny,
    RequireApproval,
    Defer,
}

/// Redaction outcome recorded before an RPC payload can leave the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSubspaceRpcRedactionState {
    Redacted,
    NoSensitiveFields,
    RejectedUnredactable,
}

/// Delivery mode for agent-subspace RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSubspaceRpcDeliveryMode {
    TerminalBypass,
}

/// Policy receipt for `wa://subspace/rpc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSubspaceRpcPolicyReceipt {
    pub decision: AgentSubspaceRpcPolicyDecision,
    pub policy_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_code: Option<String>,
}

/// Redaction receipt for `wa://subspace/rpc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSubspaceRpcRedactionReceipt {
    pub state: AgentSubspaceRpcRedactionState,
    pub sensitivity_tier: String,
    pub redacted_field_count: usize,
}

/// Audit receipt for `wa://subspace/rpc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSubspaceRpcAuditReceipt {
    pub audit_id: String,
    pub recorded_at_ms: u64,
}

/// Delivery receipt for `wa://subspace/rpc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSubspaceRpcDeliveryReceipt {
    pub mode: AgentSubspaceRpcDeliveryMode,
    pub terminal_render_buffer: bool,
    pub delivery_queue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<u64>,
}

/// Response data for the terminal-bypass Agent Subspace RPC contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSubspaceRpcData {
    pub schema_version: u32,
    pub route: String,
    pub rpc_id: String,
    pub idempotency_key: String,
    pub sender_agent: String,
    pub recipient_agent: String,
    pub serialization: AgentSubspaceRpcSerialization,
    pub payload: serde_json::Value,
    pub payload_bytes: usize,
    pub payload_sha256: String,
    pub policy: AgentSubspaceRpcPolicyReceipt,
    pub redaction: AgentSubspaceRpcRedactionReceipt,
    pub audit: AgentSubspaceRpcAuditReceipt,
    pub delivery: AgentSubspaceRpcDeliveryReceipt,
}

impl AgentSubspaceRpcData {
    /// Validate the fields that make this a terminal-bypass, policy-gated RPC.
    pub fn validate_contract(&self) -> Result<(), AgentSubspaceRpcContractError> {
        if self.schema_version != AGENT_SUBSPACE_RPC_SCHEMA_VERSION {
            return Err(AgentSubspaceRpcContractError::InvalidSchemaVersion {
                found: self.schema_version,
            });
        }
        if self.route != AGENT_SUBSPACE_RPC_ROUTE {
            return Err(AgentSubspaceRpcContractError::InvalidRoute {
                route: self.route.clone(),
            });
        }

        for (field, value) in [
            ("rpc_id", self.rpc_id.as_str()),
            ("idempotency_key", self.idempotency_key.as_str()),
            ("sender_agent", self.sender_agent.as_str()),
            ("recipient_agent", self.recipient_agent.as_str()),
            ("policy.policy_id", self.policy.policy_id.as_str()),
            (
                "redaction.sensitivity_tier",
                self.redaction.sensitivity_tier.as_str(),
            ),
            ("audit.audit_id", self.audit.audit_id.as_str()),
            (
                "delivery.delivery_queue",
                self.delivery.delivery_queue.as_str(),
            ),
        ] {
            if value.trim().is_empty() {
                return Err(AgentSubspaceRpcContractError::EmptyField { field });
            }
        }

        let serialized_payload = serde_json::to_vec(&self.payload).map_err(|err| {
            AgentSubspaceRpcContractError::PayloadSerializationFailed {
                error: err.to_string(),
            }
        })?;
        if serialized_payload.len() != self.payload_bytes {
            return Err(AgentSubspaceRpcContractError::PayloadByteCountMismatch {
                declared: self.payload_bytes,
                actual: serialized_payload.len(),
            });
        }
        if self.payload_bytes > AGENT_SUBSPACE_RPC_MAX_PAYLOAD_BYTES {
            return Err(AgentSubspaceRpcContractError::PayloadTooLarge {
                payload_bytes: self.payload_bytes,
                max_payload_bytes: AGENT_SUBSPACE_RPC_MAX_PAYLOAD_BYTES,
            });
        }

        let actual_digest = agent_subspace_rpc_payload_sha256_bytes(&serialized_payload);
        if self.payload_sha256 != actual_digest {
            return Err(AgentSubspaceRpcContractError::PayloadDigestMismatch {
                declared: self.payload_sha256.clone(),
                actual: actual_digest,
            });
        }

        if self.delivery.mode != AgentSubspaceRpcDeliveryMode::TerminalBypass
            || self.delivery.terminal_render_buffer
        {
            return Err(AgentSubspaceRpcContractError::TerminalRenderBufferDelivery);
        }

        Ok(())
    }
}

/// Compute the stable JSON payload byte count used by `wa://subspace/rpc`.
pub fn agent_subspace_rpc_payload_bytes(
    payload: &serde_json::Value,
) -> Result<usize, serde_json::Error> {
    serde_json::to_vec(payload).map(|bytes| bytes.len())
}

/// Compute the stable JSON payload digest used by `wa://subspace/rpc`.
pub fn agent_subspace_rpc_payload_sha256(
    payload: &serde_json::Value,
) -> Result<String, serde_json::Error> {
    serde_json::to_vec(payload).map(|bytes| agent_subspace_rpc_payload_sha256_bytes(&bytes))
}

fn agent_subspace_rpc_payload_sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    hex::encode(Sha256::digest(bytes))
}

/// Validation failures for the Agent Subspace RPC contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSubspaceRpcContractError {
    InvalidSchemaVersion {
        found: u32,
    },
    InvalidRoute {
        route: String,
    },
    EmptyField {
        field: &'static str,
    },
    PayloadSerializationFailed {
        error: String,
    },
    PayloadByteCountMismatch {
        declared: usize,
        actual: usize,
    },
    PayloadTooLarge {
        payload_bytes: usize,
        max_payload_bytes: usize,
    },
    PayloadDigestMismatch {
        declared: String,
        actual: String,
    },
    TerminalRenderBufferDelivery,
}

impl std::fmt::Display for AgentSubspaceRpcContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSchemaVersion { found } => write!(
                f,
                "agent-subspace RPC schema version {found} does not match {AGENT_SUBSPACE_RPC_SCHEMA_VERSION}"
            ),
            Self::InvalidRoute { route } => {
                write!(
                    f,
                    "agent-subspace RPC route must be {AGENT_SUBSPACE_RPC_ROUTE}, got {route}"
                )
            }
            Self::EmptyField { field } => write!(f, "agent-subspace RPC field {field} is empty"),
            Self::PayloadSerializationFailed { error } => {
                write!(
                    f,
                    "agent-subspace RPC payload serialization failed: {error}"
                )
            }
            Self::PayloadByteCountMismatch { declared, actual } => write!(
                f,
                "agent-subspace RPC payload_bytes declares {declared} bytes but serialized JSON is {actual} bytes"
            ),
            Self::PayloadTooLarge {
                payload_bytes,
                max_payload_bytes,
            } => write!(
                f,
                "agent-subspace RPC payload is {payload_bytes} bytes; max is {max_payload_bytes} bytes"
            ),
            Self::PayloadDigestMismatch { declared, actual } => write!(
                f,
                "agent-subspace RPC payload_sha256 declares {declared}, computed {actual}"
            ),
            Self::TerminalRenderBufferDelivery => write!(
                f,
                "agent-subspace RPC delivery must bypass the terminal render buffer"
            ),
        }
    }
}

impl std::error::Error for AgentSubspaceRpcContractError {}

// ============================================================================
// Mission (ft-1i2ge.5.2)
// ============================================================================

/// Run-state classification for a mission assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionRunState {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
}

/// Approval-gate state classification for a mission assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionAgentState {
    NotRequired,
    Pending,
    Approved,
    Denied,
    Expired,
}

/// Composite action readiness for a mission assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionActionState {
    Ready,
    Blocked,
    Completed,
}

/// Filter parameters for mission state and decision queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionStateFilters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_state: Option<crate::plan::MissionLifecycleState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_state: Option<MissionRunState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<MissionAgentState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_state: Option<MissionActionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    pub limit: usize,
}

/// Per-outcome counters across mission assignments.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MissionAssignmentCounters {
    pub pending_approval: usize,
    pub approved: usize,
    pub denied: usize,
    pub expired: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub unresolved: usize,
}

/// Available state transition from the current lifecycle position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionTransitionInfo {
    pub kind: String,
    pub to: String,
}

/// Individual assignment in the robot mission state payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionAssignmentData {
    pub assignment_id: String,
    pub candidate_id: String,
    pub assignee: String,
    /// Authored requirements; this state view does not attest durable success.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<crate::tx_plan_compiler::Precondition>,
    pub assigned_by: crate::plan::MissionActorRole,
    pub action_type: String,
    pub run_state: MissionRunState,
    pub agent_state: MissionAgentState,
    pub action_state: MissionActionState,
    pub approval_state: crate::plan::ApprovalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::plan::Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// Response data for `ft robot mission state`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionStateData {
    pub mission_file: String,
    pub mission_id: String,
    pub title: String,
    pub mission_hash: String,
    pub lifecycle_state: crate::plan::MissionLifecycleState,
    pub mission_matches_filter: bool,
    pub candidate_count: usize,
    pub assignment_count: usize,
    pub matched_assignment_count: usize,
    pub returned_assignment_count: usize,
    pub filters: MissionStateFilters,
    pub assignment_counters: MissionAssignmentCounters,
    pub available_transitions: Vec<MissionTransitionInfo>,
    pub assignments: Vec<MissionAssignmentData>,
}

/// Failure classification entry for mission decision explainability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionFailureCatalogEntry {
    pub reason_code: String,
    pub error_code: String,
    pub terminality: String,
    pub retryability: String,
    pub human_hint: String,
    pub machine_hint: String,
}

/// Per-assignment decision data with dispatch details.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionDecisionData {
    pub assignment: MissionAssignmentData,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_action: Option<crate::plan::StepAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_contract: Option<crate::plan::MissionDispatchContract>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_target: Option<crate::plan::MissionDispatchTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dry_run_execution: Option<crate::plan::MissionDispatchExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_error: Option<String>,
}

/// Response data for `ft robot mission decisions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionDecisionsData {
    pub mission_file: String,
    pub mission_id: String,
    pub title: String,
    pub mission_hash: String,
    pub lifecycle_state: crate::plan::MissionLifecycleState,
    pub mission_matches_filter: bool,
    pub candidate_count: usize,
    pub assignment_count: usize,
    pub matched_assignment_count: usize,
    pub returned_assignment_count: usize,
    pub filters: MissionStateFilters,
    pub available_transitions: Vec<MissionTransitionInfo>,
    pub failure_catalog: Vec<MissionFailureCatalogEntry>,
    pub decisions: Vec<MissionDecisionData>,
}

// ============================================================================
// Transactional Execution (ft-1i2ge.8.8)
// ============================================================================

/// Risk classification for a transaction step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxStepRisk {
    Low,
    Medium,
    High,
    Critical,
}

/// Transaction lifecycle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxPhaseState {
    Planned,
    Preparing,
    Committing,
    Compensating,
    Completed,
    Aborted,
}

/// Precondition kind for a transaction step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TxPreconditionKind {
    PolicyApproved,
    ReservationHeld { paths: Vec<String> },
    ApprovalRequired { approver: String },
    TargetReachable { target_id: String },
    ContextFresh { max_age_ms: u64 },
}

/// Precondition on a transaction step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxPreconditionData {
    pub kind: TxPreconditionKind,
    pub description: String,
    pub required: bool,
}

/// Compensation kind for rollback/recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TxCompensationKind {
    Rollback,
    NotifyOperator,
    RetryWithBackoff { max_retries: u32 },
    SkipAndContinue,
    Alternative { alternative_step_id: String },
}

/// Compensating action associated with a step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxCompensatingActionData {
    pub step_id: String,
    pub description: String,
    pub action_type: TxCompensationKind,
}

/// Risk summary across all steps in a plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxRiskSummaryData {
    pub total_steps: usize,
    pub high_risk_count: usize,
    pub critical_risk_count: usize,
    pub uncompensated_steps: usize,
    pub overall_risk: TxStepRisk,
}

/// Rejected dependency edge in plan compilation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxRejectedEdgeData {
    pub from_step: String,
    pub to_step: String,
    pub reason: String,
}

/// Step data in a compiled transaction plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxStepData {
    pub id: String,
    pub bead_id: String,
    pub agent_id: String,
    pub description: String,
    pub depends_on: Vec<String>,
    pub preconditions: Vec<TxPreconditionData>,
    pub compensations: Vec<TxCompensatingActionData>,
    pub risk: TxStepRisk,
    pub score: f64,
}

/// Response data for `ft robot tx plan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxPlanData {
    pub plan_id: String,
    pub plan_hash: u64,
    pub steps: Vec<TxStepData>,
    pub execution_order: Vec<String>,
    pub parallel_levels: Vec<Vec<String>>,
    pub risk_summary: TxRiskSummaryData,
    pub rejected_edges: Vec<TxRejectedEdgeData>,
}

/// Step outcome in a transaction execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TxStepOutcome {
    Success {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
    },
    Failed {
        error_code: String,
        error_message: String,
        compensated: bool,
    },
    Skipped {
        reason: String,
    },
    Compensated {
        compensation_result: String,
    },
    Pending,
}

/// Resume recommendation after transaction interruption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxResumeRecommendation {
    ContinueFromCheckpoint,
    RestartFresh,
    CompensateAndAbort,
    AlreadyComplete,
}

/// Per-step execution record in a transaction ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxStepRecordData {
    pub ordinal: u64,
    pub step_id: String,
    pub idem_key: String,
    pub execution_id: String,
    pub timestamp_ms: u64,
    pub outcome: TxStepOutcome,
    pub risk: TxStepRisk,
    pub prev_hash: String,
    pub agent_id: String,
}

/// Chain verification result for idempotency integrity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxChainVerificationData {
    pub chain_intact: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_break_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_ordinals: Vec<u64>,
    pub total_records: usize,
}

/// Response data for `ft robot tx run`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxRunData {
    pub execution_id: String,
    pub plan_id: String,
    pub plan_hash: u64,
    pub phase: TxPhaseState,
    pub step_count: usize,
    pub completed_count: usize,
    pub failed_count: usize,
    pub skipped_count: usize,
    pub records: Vec<TxStepRecordData>,
    pub chain_verification: TxChainVerificationData,
}

/// Resume context for interrupted transactions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxResumeData {
    pub execution_id: String,
    pub plan_id: String,
    pub interrupted_phase: TxPhaseState,
    pub completed_steps: Vec<String>,
    pub failed_steps: Vec<String>,
    pub remaining_steps: Vec<String>,
    pub compensated_steps: Vec<String>,
    pub chain_intact: bool,
    pub last_hash: String,
    pub recommendation: TxResumeRecommendation,
}

/// Response data for `ft robot tx rollback`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxRollbackData {
    pub execution_id: String,
    pub plan_id: String,
    pub phase: TxPhaseState,
    pub compensated_steps: Vec<String>,
    pub failed_compensations: Vec<String>,
    pub total_compensated: usize,
    pub total_failed: usize,
    pub chain_verification: TxChainVerificationData,
}

/// Forensic bundle classification level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxBundleClassification {
    Internal,
    TeamReview,
    ExternalAudit,
}

/// Timeline entry in a forensic bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxTimelineEntryData {
    pub timestamp_ms: u64,
    pub phase: String,
    pub step_id: String,
    pub kind: String,
    pub reason_code: String,
    pub summary: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<u64>,
    pub record_hash: String,
}

/// Response data for `ft robot tx show`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxShowData {
    pub execution_id: String,
    pub plan_id: String,
    pub plan_hash: u64,
    pub phase: TxPhaseState,
    pub classification: TxBundleClassification,
    pub step_count: usize,
    pub record_count: usize,
    pub high_risk_count: usize,
    pub critical_risk_count: usize,
    pub overall_risk: TxStepRisk,
    pub chain_intact: bool,
    pub timeline: Vec<TxTimelineEntryData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<TxResumeData>,
    pub records: Vec<TxStepRecordData>,
    pub redacted_field_count: usize,
}

// ============================================================================
// Workflows
// ============================================================================

/// Response data for `ft robot workflow run`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunData {
    pub workflow_name: String,
    pub pane_id: u64,
    #[serde(default)]
    pub execution_id: Option<String>,
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub step_index: Option<usize>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
}

/// Response data for `ft robot workflow list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowListData {
    pub workflows: Vec<WorkflowInfo>,
    pub total: usize,
    #[serde(default)]
    pub enabled_count: Option<usize>,
}

/// Individual workflow info.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowInfo {
    pub name: String,
    pub enabled: bool,
    #[serde(default)]
    pub trigger_event_types: Option<Vec<String>>,
    #[serde(default)]
    pub requires_pane: Option<bool>,
}

/// Response data for `ft robot workflow status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStatusData {
    pub execution_id: String,
    pub workflow_name: String,
    #[serde(default)]
    pub pane_id: Option<u64>,
    #[serde(default)]
    pub trigger_event_id: Option<i64>,
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub current_step: Option<usize>,
    #[serde(default)]
    pub total_steps: Option<usize>,
    #[serde(default)]
    pub plan: Option<serde_json::Value>,
    #[serde(default)]
    pub created_at: Option<i64>,
}

/// Response data for workflow status list (--pane or --active).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStatusListData {
    pub executions: Vec<WorkflowStatusDetailData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_filter: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_only: Option<bool>,
    pub count: usize,
}

/// Response data for `ft robot workflow abort`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowAbortData {
    pub execution_id: String,
    pub aborted: bool,
    pub forced: bool,
    #[serde(default)]
    pub workflow_name: Option<String>,
    #[serde(default)]
    pub previous_status: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Step log entry in a workflow execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStepLog {
    pub step_index: usize,
    pub step_name: String,
    pub result_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_summary: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_refs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

/// Action plan associated with a workflow execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowActionPlan {
    pub plan_id: String,
    pub plan_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

/// Extended workflow status with step logs and action plan.
///
/// This type includes all fields from main.rs `RobotWorkflowStatusData`,
/// providing the complete status view for detailed workflow inspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowStatusDetailData {
    pub execution_id: String,
    pub workflow_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_event_id: Option<i64>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_step_result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_step: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_condition: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_logs: Option<Vec<WorkflowStepLog>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_plan: Option<WorkflowActionPlan>,
}

// ============================================================================
// Rules
// ============================================================================

/// Response data for `ft robot rules list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesListData {
    pub rules: Vec<RuleItem>,
    #[serde(default)]
    pub pack_filter: Option<String>,
    #[serde(default)]
    pub agent_type_filter: Option<String>,
}

/// Individual rule item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleItem {
    pub id: String,
    pub agent_type: String,
    pub event_type: String,
    pub severity: String,
    pub description: String,
    #[serde(default)]
    pub workflow: Option<String>,
    pub anchor_count: usize,
    pub has_regex: bool,
}

/// Response data for `ft robot rules test`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesTestData {
    pub text_length: usize,
    pub match_count: usize,
    pub matches: Vec<RuleMatchItem>,
}

/// Individual rule match item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleMatchItem {
    pub rule_id: String,
    pub start: usize,
    pub end: usize,
    pub matched_text: String,
    #[serde(default)]
    pub trace: Option<RuleTraceInfo>,
}

/// Trace info for rule match debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleTraceInfo {
    pub anchors_checked: bool,
    pub regex_matched: bool,
}

/// Response data for `ft robot rules show`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleDetailData {
    pub id: String,
    pub agent_type: String,
    pub event_type: String,
    pub severity: String,
    pub description: String,
    pub anchors: Vec<String>,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub workflow: Option<String>,
    #[serde(default)]
    pub manual_fix: Option<String>,
    #[serde(default)]
    pub learn_more_url: Option<String>,
}

/// Response data for `ft robot rules lint`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesLintData {
    pub total_rules: usize,
    pub rules_checked: usize,
    pub errors: Vec<LintIssue>,
    pub warnings: Vec<LintIssue>,
    #[serde(default)]
    pub fixture_coverage: Option<FixtureCoverage>,
    pub passed: bool,
}

/// Individual lint issue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LintIssue {
    pub rule_id: String,
    pub category: String,
    pub message: String,
    #[serde(default)]
    pub suggestion: Option<String>,
}

/// Fixture coverage statistics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureCoverage {
    pub rules_with_fixtures: usize,
    pub rules_without_fixtures: Vec<String>,
    pub total_fixtures: usize,
}

// ============================================================================
// Accounts
// ============================================================================

/// Response data for `ft robot accounts list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountsListData {
    pub accounts: Vec<AccountInfo>,
    pub total: usize,
    pub service: String,
    #[serde(default)]
    pub pick_preview: Option<AccountPickPreview>,
}

/// Individual account info.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountInfo {
    pub account_id: String,
    pub service: String,
    #[serde(default)]
    pub name: Option<String>,
    /// `null` when caut reported no percentage (an unknown balance, not 0%).
    pub percent_remaining: Option<f64>,
    #[serde(default)]
    pub reset_at: Option<String>,
    #[serde(default)]
    pub tokens_used: Option<i64>,
    #[serde(default)]
    pub tokens_remaining: Option<i64>,
    #[serde(default)]
    pub tokens_limit: Option<i64>,
    pub last_refreshed_at: i64,
    #[serde(default)]
    pub last_used_at: Option<i64>,
}

/// Pick preview showing which account would be selected next.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountPickPreview {
    #[serde(default)]
    pub selected_account_id: Option<String>,
    #[serde(default)]
    pub selected_name: Option<String>,
    pub selection_reason: String,
    pub threshold_percent: f64,
    pub candidates_count: usize,
    pub filtered_count: usize,
    #[serde(default)]
    pub quota_advisory: Option<AccountQuotaAdvisoryInfo>,
}

/// Quota advisory details returned with account pick previews.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountQuotaAdvisoryInfo {
    pub availability: String,
    pub low_quota_threshold_percent: f64,
    #[serde(default)]
    pub selected_percent_remaining: Option<f64>,
    #[serde(default)]
    pub warning: Option<String>,
    pub blocking: bool,
}

/// Response data for `ft robot accounts refresh`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountsRefreshData {
    pub service: String,
    pub refreshed_count: usize,
    #[serde(default)]
    pub refreshed_at: Option<String>,
    pub accounts: Vec<AccountInfo>,
}

// ============================================================================
// Reservations
// ============================================================================

/// Response data for `ft robot reservations reserve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReserveData {
    pub reservation: ReservationInfo,
}

/// Response data for `ft robot reservations release`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseData {
    pub reservation_id: i64,
    pub released: bool,
}

/// Response data for `ft robot reservations list`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReservationsListData {
    pub reservations: Vec<ReservationInfo>,
    pub total: usize,
}

/// Individual reservation info.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReservationInfo {
    pub id: i64,
    pub pane_id: u64,
    pub owner_kind: String,
    pub owner_id: String,
    #[serde(default)]
    pub reason: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub released_at: Option<i64>,
    pub status: String,
}

// ============================================================================
// Meta / Diagnostics
// ============================================================================

/// Response data for `ft robot why`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhyData {
    pub code: String,
    pub category: String,
    pub title: String,
    pub explanation: String,
    #[serde(default)]
    pub suggestions: Option<Vec<String>>,
    #[serde(default)]
    pub see_also: Option<Vec<String>>,
}

/// Response data for `ft robot approve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApproveData {
    pub code: String,
    pub valid: bool,
    #[serde(default)]
    pub created_at: Option<u64>,
    #[serde(default)]
    pub action_kind: Option<String>,
    #[serde(default)]
    pub pane_id: Option<u64>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub action_fingerprint: Option<String>,
    #[serde(default)]
    pub dry_run: Option<bool>,
}

/// Response data for `ft robot quick-start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickStartData {
    pub description: String,
    pub global_flags: Vec<QuickStartGlobalFlag>,
    pub core_loop: Vec<QuickStartStep>,
    pub commands: Vec<QuickStartCommand>,
    pub tips: Vec<String>,
    pub error_handling: QuickStartErrorHandling,
}

/// Global flag for quick-start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickStartGlobalFlag {
    pub flag: String,
    #[serde(default)]
    pub env_var: Option<String>,
    pub description: String,
}

/// Step in the core loop for quick-start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickStartStep {
    pub step: u8,
    pub action: String,
    pub command: String,
}

/// Command entry for quick-start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickStartCommand {
    pub name: String,
    pub args: String,
    pub summary: String,
    pub examples: Vec<String>,
}

/// Error handling section for quick-start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickStartErrorHandling {
    pub common_codes: Vec<QuickStartErrorCode>,
    pub safety_notes: Vec<String>,
}

/// Common error code entry for quick-start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuickStartErrorCode {
    pub code: String,
    pub meaning: String,
    pub recovery: String,
}

// ============================================================================
// Diagnostics (health / leak / backpressure)
// ============================================================================

/// Response data for `ft robot health`.
///
/// Aggregates all live health, leak-risk, and backpressure signals into a single
/// machine-readable snapshot that operators and agents can use for day-2
/// diagnostics without attaching a profiler or parsing raw logs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthDiagnosticsData {
    /// Overall health level: "green", "yellow", "red", "black".
    pub health_level: String,
    /// Human-readable one-line summary of the current state.
    pub summary: String,
    /// Timestamp when this snapshot was taken (epoch ms).
    pub snapshot_at: u64,

    // -- Pane / runtime state --
    /// Number of panes currently being observed.
    pub observed_panes: usize,
    /// Current capture queue depth.
    pub capture_queue_depth: usize,
    /// Current write queue depth.
    pub write_queue_depth: usize,
    /// Average ingest lag in milliseconds.
    pub ingest_lag_avg_ms: f64,
    /// Maximum ingest lag in milliseconds.
    pub ingest_lag_max_ms: u64,
    /// Whether the database is writable.
    pub db_writable: bool,

    // -- Backpressure --
    /// Current backpressure tier: "Green", "Yellow", "Red", "Black".
    #[serde(default)]
    pub backpressure_tier: Option<String>,
    /// Fleet scrollback pressure tier: "Normal", "Elevated", "Critical", "Emergency".
    #[serde(default)]
    pub fleet_pressure_tier: Option<String>,
    /// Complete or degraded mux tiered-scrollback evidence for this health tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_scrollback_telemetry: Option<crate::crash::FleetScrollbackTelemetrySnapshot>,

    // -- Crash / restart resilience --
    /// Total watcher restarts since process start.
    pub restart_count: u32,
    /// Number of consecutive crashes without a stable run.
    pub consecutive_crashes: u32,
    /// Whether the watcher is currently in a detected crash loop.
    pub in_crash_loop: bool,
    /// Current backoff delay in milliseconds (0 if healthy).
    pub current_backoff_ms: u64,

    // -- Leak-risk inventory --
    /// Live leak-risk inventory snapshot.
    pub leak_risk: HealthLeakRiskData,

    // -- Warnings --
    /// Active warnings from the health subsystem.
    #[serde(default)]
    pub warnings: Vec<String>,

    // -- Guidance --
    /// Machine-readable action hints for the current state.
    #[serde(default)]
    pub guidance: Vec<HealthGuidance>,
}

/// Leak-risk inventory projected for the health diagnostics surface.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthLeakRiskData {
    /// Total panes tracked in the runtime registry.
    pub tracked_pane_entries: usize,
    /// Live pane arena reservations.
    pub pane_arena_count: usize,
    /// Sum of currently tracked pane-arena bytes.
    pub pane_arena_tracked_bytes: u64,
    /// Peak pane-arena bytes observed.
    pub pane_arena_peak_bytes: u64,
    /// Storage lock contention events.
    pub storage_lock_contention_events: u64,
    /// Maximum storage lock wait observed (ms).
    pub storage_lock_wait_max_ms: f64,
    /// Maximum storage lock hold observed (ms).
    pub storage_lock_hold_max_ms: f64,
    /// Whether the watchdog reports any unhealthy components.
    pub watchdog_unhealthy: bool,
    /// Names of unhealthy watchdog components, if any.
    #[serde(default)]
    pub unhealthy_components: Vec<String>,
}

/// Actionable guidance entry for health diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthGuidance {
    /// Severity: "info", "warning", "critical".
    pub severity: String,
    /// Machine-readable guidance code.
    pub code: String,
    /// Human-readable recommendation.
    pub message: String,
}

impl HealthDiagnosticsData {
    /// Build a diagnostics snapshot from the global health state.
    ///
    /// Returns `None` if no health snapshot is available (e.g. daemon not running).
    #[must_use]
    pub fn from_health_snapshot(snap: &crate::crash::HealthSnapshot) -> Self {
        let leak_risk = HealthLeakRiskData {
            tracked_pane_entries: snap.leak_risk_inventory.tracked_pane_entries,
            pane_arena_count: snap.leak_risk_inventory.pane_arena_count,
            pane_arena_tracked_bytes: snap.leak_risk_inventory.pane_arena_tracked_bytes,
            pane_arena_peak_bytes: snap.leak_risk_inventory.pane_arena_peak_tracked_bytes,
            storage_lock_contention_events: snap.leak_risk_inventory.storage_lock_contention_events,
            storage_lock_wait_max_ms: snap.leak_risk_inventory.storage_lock_wait_max_ms,
            storage_lock_hold_max_ms: snap.leak_risk_inventory.storage_lock_hold_max_ms,
            watchdog_unhealthy: !snap
                .leak_risk_inventory
                .watchdog
                .unhealthy_components
                .is_empty(),
            unhealthy_components: snap
                .leak_risk_inventory
                .watchdog
                .unhealthy_components
                .iter()
                .map(|c| format!("{:?}", c.component))
                .collect(),
        };

        let health_level = Self::compute_health_level(snap);
        let summary = Self::compute_summary(snap, &health_level);
        let guidance = Self::compute_guidance(snap, &leak_risk);

        Self {
            health_level,
            summary,
            snapshot_at: snap.timestamp,
            observed_panes: snap.observed_panes,
            capture_queue_depth: snap.capture_queue_depth,
            write_queue_depth: snap.write_queue_depth,
            ingest_lag_avg_ms: snap.ingest_lag_avg_ms,
            ingest_lag_max_ms: snap.ingest_lag_max_ms,
            db_writable: snap.db_writable,
            backpressure_tier: snap.backpressure_tier.clone(),
            fleet_pressure_tier: snap.fleet_pressure_tier.clone(),
            fleet_scrollback_telemetry: snap.fleet_scrollback_telemetry.clone(),
            restart_count: snap.restart_count,
            consecutive_crashes: snap.consecutive_crashes,
            in_crash_loop: snap.in_crash_loop,
            current_backoff_ms: snap.current_backoff_ms,
            leak_risk,
            warnings: snap.warnings.clone(),
            guidance,
        }
    }

    fn compute_health_level(snap: &crate::crash::HealthSnapshot) -> String {
        // Black: crash loop or DB not writable
        if snap.in_crash_loop || !snap.db_writable {
            return "black".to_string();
        }
        // Red: backpressure Red/Black, fleet Critical/Emergency, or consecutive crashes >= 3
        if matches!(snap.backpressure_tier.as_deref(), Some("Red" | "Black"))
            || matches!(
                snap.fleet_pressure_tier.as_deref(),
                Some("Critical" | "Emergency")
            )
            || snap.consecutive_crashes >= 3
        {
            return "red".to_string();
        }
        // Yellow: backpressure Yellow, fleet Elevated, any warnings, or high ingest lag
        if matches!(snap.backpressure_tier.as_deref(), Some("Yellow"))
            || matches!(snap.fleet_pressure_tier.as_deref(), Some("Elevated"))
            || !snap.warnings.is_empty()
            || snap.ingest_lag_max_ms > 1000
        {
            return "yellow".to_string();
        }
        "green".to_string()
    }

    fn compute_summary(snap: &crate::crash::HealthSnapshot, level: &str) -> String {
        match level {
            "black" => {
                if snap.in_crash_loop {
                    format!(
                        "Crash loop detected ({} consecutive crashes, {}ms backoff)",
                        snap.consecutive_crashes, snap.current_backoff_ms
                    )
                } else {
                    "Database is not writable — capture pipeline stalled".to_string()
                }
            }
            "red" => {
                let mut parts = Vec::new();
                if let Some(ref tier) = snap.backpressure_tier {
                    if tier == "Red" || tier == "Black" {
                        parts.push(format!("backpressure {tier}"));
                    }
                }
                if let Some(ref tier) = snap.fleet_pressure_tier {
                    if tier == "Critical" || tier == "Emergency" {
                        parts.push(format!("fleet pressure {tier}"));
                    }
                }
                if snap.consecutive_crashes >= 3 {
                    parts.push(format!("{} consecutive crashes", snap.consecutive_crashes));
                }
                format!("Degraded: {}", parts.join(", "))
            }
            "yellow" => {
                format!(
                    "Elevated: {} panes observed, {} warnings",
                    snap.observed_panes,
                    snap.warnings.len()
                )
            }
            _ => {
                format!(
                    "Healthy: {} panes observed, ingest lag {:.1}ms avg",
                    snap.observed_panes, snap.ingest_lag_avg_ms
                )
            }
        }
    }

    fn compute_guidance(
        snap: &crate::crash::HealthSnapshot,
        leak: &HealthLeakRiskData,
    ) -> Vec<HealthGuidance> {
        let mut g = Vec::new();

        if snap.in_crash_loop {
            g.push(HealthGuidance {
                severity: "critical".to_string(),
                code: "crash_loop".to_string(),
                message: "Watcher is in a crash loop. Check logs and consider `ft doctor` for root cause.".to_string(),
            });
        }

        if !snap.db_writable {
            g.push(HealthGuidance {
                severity: "critical".to_string(),
                code: "db_not_writable".to_string(),
                message: "Database is not writable. Check disk space and file permissions."
                    .to_string(),
            });
        }

        if matches!(snap.backpressure_tier.as_deref(), Some("Red" | "Black")) {
            g.push(HealthGuidance {
                severity: "critical".to_string(),
                code: "backpressure_high".to_string(),
                message: "Queue backpressure is critically high. Consider reducing active panes or increasing poll interval.".to_string(),
            });
        }

        if matches!(
            snap.fleet_pressure_tier.as_deref(),
            Some("Critical" | "Emergency")
        ) {
            g.push(HealthGuidance {
                severity: "critical".to_string(),
                code: "fleet_pressure_high".to_string(),
                message: "Fleet memory pressure is critically high. Consider evicting warm scrollback or reducing pane count.".to_string(),
            });
        }

        if leak.storage_lock_contention_events > 100 {
            g.push(HealthGuidance {
                severity: "warning".to_string(),
                code: "lock_contention".to_string(),
                message: format!(
                    "Storage lock contention detected ({} events, max wait {:.1}ms). Investigate concurrent access patterns.",
                    leak.storage_lock_contention_events, leak.storage_lock_wait_max_ms
                ),
            });
        }

        if leak.watchdog_unhealthy {
            g.push(HealthGuidance {
                severity: "warning".to_string(),
                code: "watchdog_unhealthy".to_string(),
                message: format!(
                    "Watchdog reports unhealthy components: {}",
                    leak.unhealthy_components.join(", ")
                ),
            });
        }

        if snap.ingest_lag_max_ms > 5000 {
            g.push(HealthGuidance {
                severity: "warning".to_string(),
                code: "ingest_lag_high".to_string(),
                message: format!(
                    "Maximum ingest lag is {}ms. Delta extraction may be falling behind.",
                    snap.ingest_lag_max_ms
                ),
            });
        }

        if g.is_empty() {
            g.push(HealthGuidance {
                severity: "info".to_string(),
                code: "nominal".to_string(),
                message: "All systems nominal. No action required.".to_string(),
            });
        }

        g
    }
}

// ============================================================================
// Convenience parsing
// ============================================================================

/// Parse a raw JSON string into a typed `RobotResponse<T>`.
///
/// This is a convenience wrapper around `serde_json::from_str`.
pub fn parse_response<T: serde::de::DeserializeOwned>(
    json: &str,
) -> Result<RobotResponse<T>, serde_json::Error> {
    serde_json::from_str(json)
}

/// Parse a raw JSON string into a `RobotResponse<serde_json::Value>` for
/// untyped success-payload access when the data type is not known at compile
/// time. For `ok=false` envelopes, diagnostic `data` is exposed through
/// [`RobotResponse::error_data`] so typed clients do not have to deserialize
/// arbitrary error context as the success payload.
pub fn parse_response_untyped(
    json: &str,
) -> Result<RobotResponse<serde_json::Value>, serde_json::Error> {
    serde_json::from_str(json)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explained_search_scores_roundtrip_buffered_numbers() {
        let value = json!({
            "segment_id": 0, "pane_id": 0, "seq": 1, "captured_at": 123,
            "score": 0.95, "semantic_score": 0.75,
            "scoring": {"bm25_score": 1.5, "matching_terms": ["é界"],
                "semantic_similarity": 0.75, "rrf_score": 0.125,
                "reranker_score": 0.9, "final_score": 0.95}
        });
        let decoded: ExplainedSearchHit = serde_json::from_value(value.clone()).unwrap();
        let canonical = serde_json::to_value(decoded).unwrap();
        let from_text: ExplainedSearchHit = serde_json::from_str(&canonical.to_string()).unwrap();
        assert_eq!(serde_json::to_value(from_text).unwrap(), canonical);
        for field in [
            "semantic_score",
            "bm25_score",
            "semantic_similarity",
            "rrf_score",
            "reranker_score",
        ] {
            for absent in [true, false] {
                let mut input = value.clone();
                let object = if field == "semantic_score" {
                    &mut input
                } else {
                    &mut input["scoring"]
                };
                if absent {
                    object.as_object_mut().unwrap().remove(field);
                } else {
                    object[field] = serde_json::Value::Null;
                }
                for decoded in [
                    serde_json::from_value::<ExplainedSearchHit>(input.clone()).unwrap(),
                    serde_json::from_str::<ExplainedSearchHit>(&input.to_string()).unwrap(),
                ] {
                    let encoded = serde_json::to_value(decoded).unwrap();
                    let actual = if field == "semantic_score" {
                        &encoded[field]
                    } else {
                        &encoded["scoring"][field]
                    };
                    assert!(actual.is_null());
                }
            }
        }
        for field in [
            "score",
            "semantic_score",
            "bm25_score",
            "semantic_similarity",
            "rrf_score",
            "reranker_score",
            "final_score",
        ] {
            for invalid in [json!("0.5"), json!(true), json!({}), json!([])] {
                let mut input = value.clone();
                let object = if matches!(field, "score" | "semantic_score") {
                    &mut input
                } else {
                    &mut input["scoring"]
                };
                object[field] = invalid;
                assert!(serde_json::from_str::<ExplainedSearchHit>(&input.to_string()).is_err());
                assert!(serde_json::from_value::<ExplainedSearchHit>(input).is_err());
            }
        }
        for invalid in ["1e400", "-1e400"] {
            let text = value
                .to_string()
                .replace("\"score\":0.95", &format!("\"score\":{invalid}"));
            assert!(serde_json::from_str::<ExplainedSearchHit>(&text).is_err());
            if let Ok(input) = serde_json::from_str::<serde_json::Value>(&text) {
                assert!(serde_json::from_value::<ExplainedSearchHit>(input).is_err());
            }
        }
    }

    // -- Envelope parsing ---------------------------------------------------

    #[test]
    fn parse_success_envelope() {
        let json = json!({
            "ok": true,
            "data": {"pane_id": 1, "text": "hello", "tail_lines": 100, "escapes_included": false},
            "elapsed_ms": 5,
            "version": "0.1.0",
            "now": 1700000000000u64
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        assert!(resp.ok);
        let data = resp.data.unwrap();
        assert_eq!(data.pane_id, 1);
        assert_eq!(data.text, "hello");
        assert_eq!(data.tail_lines, 100);
        assert!(!data.escapes_included);
        assert!(!data.truncated);
        assert!(data.truncation_info.is_none());
    }

    #[test]
    fn parse_error_envelope() {
        let json = json!({
            "ok": false,
            "error": "pane 42 not found",
            "error_code": "robot.pane_not_found",
            "hint": "check ft list-panes",
            "elapsed_ms": 2,
            "version": "0.1.0",
            "now": 1700000000000u64
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        assert!(!resp.ok);
        assert!(resp.data.is_none());
        assert!(resp.error_data.is_none());
        assert_eq!(resp.error.as_deref(), Some("pane 42 not found"));
        assert_eq!(resp.error_code.as_deref(), Some("robot.pane_not_found"));
        assert_eq!(resp.hint.as_deref(), Some("check ft list-panes"));
    }

    #[test]
    fn error_envelope_diagnostic_data_shape_does_not_block_typed_decode() {
        let diagnostic_shapes = [
            json!({"family": "fleet", "action": "scale", "requested": {"count": 3}}),
            json!(["fleet", "scale", "diagnostic"]),
            json!("plain diagnostic text"),
            json!(42),
        ];

        for diagnostic_data in diagnostic_shapes {
            let json = json!({
                "ok": false,
                "data": diagnostic_data,
                "error": "fleet plan failed",
                "error_code": "robot.fleet.plan_error",
                "hint": "inspect data.requested",
                "elapsed_ms": 13,
                "version": "0.2.0",
                "now": 1700000000000u64,
                "schema_version": RobotResponse::<GetTextData>::SCHEMA_VERSION,
            });

            let resp: RobotResponse<GetTextData> = serde_json::from_value(json)
                .expect("typed clients must decode error envelopes regardless of data shape");
            assert!(!resp.ok);
            assert!(
                resp.data.is_none(),
                "error diagnostic data must not be coerced into the success payload"
            );
            assert!(
                resp.error_data.is_some(),
                "diagnostic data should remain available to typed clients"
            );
            let err = resp
                .into_result()
                .expect_err("ok=false must become RobotError");
            assert_eq!(err.code.as_deref(), Some("robot.fleet.plan_error"));
            assert_eq!(err.message, "fleet plan failed");
            assert_eq!(err.hint.as_deref(), Some("inspect data.requested"));
        }
    }

    #[test]
    fn error_envelope_diagnostic_data_encode_decode_is_idempotent() {
        let diagnostic_shapes = [
            json!({"family": "fleet", "action": "scale", "requested": {"count": 3}}),
            json!(["fleet", "scale", "diagnostic"]),
            json!("plain diagnostic text"),
            json!(42),
        ];

        for diagnostic_data in diagnostic_shapes {
            let wire = json!({
                "ok": false,
                "data": diagnostic_data,
                "error": "fleet plan failed",
                "error_code": "robot.fleet.plan_error",
                "hint": "inspect data.requested",
                "elapsed_ms": 13,
                "version": "0.2.0",
                "now": 1700000000000u64,
                "schema_version": RobotResponse::<GetTextData>::SCHEMA_VERSION,
            });

            let decoded: RobotResponse<GetTextData> = serde_json::from_value(wire).unwrap();
            let encoded_once = serde_json::to_value(&decoded).unwrap();
            assert_eq!(
                encoded_once.get("data"),
                decoded.error_data.as_ref(),
                "error diagnostic data must survive typed decode -> encode"
            );

            let decoded_again: RobotResponse<GetTextData> =
                serde_json::from_value(encoded_once.clone()).unwrap();
            let encoded_twice = serde_json::to_value(&decoded_again).unwrap();

            assert_eq!(
                decoded_again.error_data, decoded.error_data,
                "error diagnostic data must survive repeated decode cycles"
            );
            assert_eq!(
                encoded_twice, encoded_once,
                "robot error envelope encode/decode must be idempotent"
            );
        }
    }

    #[test]
    fn success_envelope_still_requires_typed_data_shape() {
        let json = json!({
            "ok": true,
            "data": {"family": "fleet", "action": "scale"},
            "elapsed_ms": 13,
            "version": "0.2.0",
            "now": 1700000000000u64,
            "schema_version": RobotResponse::<GetTextData>::SCHEMA_VERSION,
        });

        let err = serde_json::from_value::<RobotResponse<GetTextData>>(json)
            .expect_err("ok=true data must still deserialize as the requested success payload");
        assert!(
            err.to_string().contains("pane_id"),
            "expected missing GetTextData field error, got {err}"
        );
    }

    #[test]
    fn into_result_ok() {
        let json = json!({
            "ok": true,
            "data": {"pane_id": 1, "text": "x", "tail_lines": 1, "escapes_included": false},
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.text, "x");
    }

    #[test]
    fn into_result_err() {
        let json = json!({
            "ok": false,
            "error": "denied",
            "error_code": "robot.policy_denied",
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let err = resp.into_result().unwrap_err();
        assert_eq!(err.message, "denied");
        assert_eq!(err.code.as_deref(), Some("robot.policy_denied"));
        assert!(err.to_string().contains("robot.policy_denied"));
    }

    #[test]
    fn into_result_ok_null_data() {
        let json = json!({
            "ok": true,
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let err = resp.into_result().unwrap_err();
        assert!(err.message.contains("null"));
    }

    // -- Error code parsing -------------------------------------------------

    #[test]
    fn error_code_roundtrip() {
        for code in [
            "robot.wezterm_not_found",
            "robot.wezterm_mutation_indeterminate",
            "robot.wezterm_output_too_large",
            "robot.storage_effect_indeterminate",
            "robot.reservation_conflict",
            "robot.require_approval",
            "robot.workflow_aborted",
            "robot.workflow_error",
            "robot.workflow_not_found",
            "robot.internal_error",
        ] {
            let parsed = ErrorCode::parse(code).unwrap();
            assert_eq!(parsed.as_str(), code);
        }
    }

    #[test]
    fn error_code_forward_compatible_unknown() {
        let parsed = ErrorCode::parse("robot.future_error_code").unwrap();
        assert_eq!(parsed.as_str(), "robot.future_error_code");
        assert_eq!(parsed.category(), ErrorCategory::Internal);
    }

    #[test]
    fn error_code_invalid_prefix() {
        assert!(ErrorCode::parse("FT-1001").is_none());
        assert!(ErrorCode::parse("pane_not_found").is_none());
        assert!(ErrorCode::parse("garbage").is_none());
    }

    #[test]
    fn error_code_categories() {
        assert_eq!(
            ErrorCode::parse("robot.wezterm_not_found")
                .unwrap()
                .category(),
            ErrorCategory::Wezterm
        );
        assert_eq!(
            ErrorCode::parse("robot.storage_error").unwrap().category(),
            ErrorCategory::Storage
        );
        assert_eq!(
            ErrorCode::parse("robot.rule_not_found").unwrap().category(),
            ErrorCategory::Pattern
        );
        assert_eq!(
            ErrorCode::parse("robot.policy_denied").unwrap().category(),
            ErrorCategory::Policy
        );
        assert_eq!(
            ErrorCode::parse("robot.workflow_aborted")
                .unwrap()
                .category(),
            ErrorCategory::Workflow
        );
        assert_eq!(
            ErrorCode::parse("robot.workflow_error").unwrap().category(),
            ErrorCategory::Workflow
        );
        assert_eq!(
            ErrorCode::parse("robot.workflow_not_found")
                .unwrap()
                .category(),
            ErrorCategory::Workflow
        );
        assert_eq!(
            ErrorCode::parse("robot.mission_error").unwrap().category(),
            ErrorCategory::Workflow
        );
        assert_eq!(
            ErrorCode::parse("robot.tx_error").unwrap().category(),
            ErrorCategory::Workflow
        );
        assert_eq!(
            ErrorCode::parse("robot.timeout").unwrap().category(),
            ErrorCategory::Network
        );
        assert_eq!(
            ErrorCode::parse("robot.cass_timeout").unwrap().category(),
            ErrorCategory::Network
        );
        assert_eq!(
            ErrorCode::parse("robot.feature_not_available")
                .unwrap()
                .category(),
            ErrorCategory::Config
        );
        assert_eq!(
            ErrorCode::parse("robot.future_error_code")
                .unwrap()
                .category(),
            ErrorCategory::Internal
        );
        // Codes that previously fell through to Internal catch-all
        assert_eq!(
            ErrorCode::parse("robot.invalid_args").unwrap().category(),
            ErrorCategory::Config
        );
        assert_eq!(
            ErrorCode::parse("robot.unknown_subcommand")
                .unwrap()
                .category(),
            ErrorCategory::Config
        );
        assert_eq!(
            ErrorCode::parse("robot.code_not_found").unwrap().category(),
            ErrorCategory::Config
        );
        // Data-format errors from external tools are Internal, not Network —
        // the response arrived but its content was malformed or oversized.
        assert_eq!(
            ErrorCode::parse("robot.cass_invalid_json")
                .unwrap()
                .category(),
            ErrorCategory::Internal
        );
        assert_eq!(
            ErrorCode::parse("robot.cass_output_too_large")
                .unwrap()
                .category(),
            ErrorCategory::Internal
        );
        // Agent detection is a local pane-analysis operation, not a network call.
        assert_eq!(
            ErrorCode::parse("robot.agent_detection_error")
                .unwrap()
                .category(),
            ErrorCategory::Internal
        );
        assert_eq!(
            ErrorCode::parse("robot.internal_error").unwrap().category(),
            ErrorCategory::Internal
        );
    }

    #[test]
    fn error_code_retryable() {
        assert!(
            ErrorCode::parse("robot.wezterm_not_running")
                .unwrap()
                .is_retryable()
        );
        assert!(
            ErrorCode::parse("robot.rate_limited")
                .unwrap()
                .is_retryable()
        );
        assert!(ErrorCode::parse("robot.timeout").unwrap().is_retryable());
        assert!(
            !ErrorCode::parse("robot.policy_denied")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.config_error")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.internal_error")
                .unwrap()
                .is_retryable()
        );
        // Transient external-tool errors are retryable
        assert!(ErrorCode::parse("robot.cass_error").unwrap().is_retryable());
        assert!(ErrorCode::parse("robot.caut_error").unwrap().is_retryable());
        // Transient local-subsystem errors are retryable
        assert!(
            ErrorCode::parse("robot.agent_detection_error")
                .unwrap()
                .is_retryable()
        );
        // Mission failure retryability should stay aligned with plan::MissionFailureCode.
        assert!(
            ErrorCode::parse("robot.mission_reservation_conflict")
                .unwrap()
                .is_retryable()
        );
        assert!(
            ErrorCode::parse("robot.mission_rate_limited")
                .unwrap()
                .is_retryable()
        );
        assert!(
            ErrorCode::parse("robot.mission_stale_state")
                .unwrap()
                .is_retryable()
        );
        assert!(
            ErrorCode::parse("robot.mission_dispatch_error")
                .unwrap()
                .is_retryable()
        );
        assert!(
            ErrorCode::parse("robot.mission_approval_expired")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.mission_policy_denied")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.mission_approval_required")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.mission_approval_denied")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.mission_kill_switch_activated")
                .unwrap()
                .is_retryable()
        );
        // Data-format errors are NOT retryable (same bad data on retry)
        assert!(
            !ErrorCode::parse("robot.cass_invalid_json")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.cass_output_too_large")
                .unwrap()
                .is_retryable()
        );
        // [ft-mjaqp] Tx contention is transient — caller waits + retries.
        // Emit sites: mcp_tools.rs:188-244 (lock-acquire failures and
        // already-in-flight contracts).
        assert!(
            ErrorCode::parse("robot.tx_lock_failed")
                .unwrap()
                .is_retryable(),
            "tx_lock_failed must be retryable: emitted on Mutex poisoning \
             and lock-file errors that resolve after a backoff"
        );
        assert!(
            ErrorCode::parse("robot.tx_in_progress")
                .unwrap()
                .is_retryable(),
            "tx_in_progress must be retryable: emitted when another tx \
             holds the contract lock; caller is told to wait + retry"
        );
        // [ft-mjaqp] Sizing-class tx errors are NOT retryable — payload
        // doesn't shrink on retry. Documented separately to lock the
        // contract so a future bulk addition of all robot.tx_* codes to
        // the retry list is recognized as wrong.
        assert!(
            !ErrorCode::parse("robot.tx_oversize")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.tx_validation_failed")
                .unwrap()
                .is_retryable()
        );
        assert!(
            !ErrorCode::parse("robot.tx_rollback_proof_missing")
                .unwrap()
                .is_retryable(),
            "receipt-only rollback claims require authoritative commit proof, not blind retry"
        );
        assert!(
            !ErrorCode::parse("robot.tx_rollback_proof_conflict")
                .unwrap()
                .is_retryable(),
            "contradictory durable state requires reconciliation, not blind retry"
        );
    }

    /// Verify the current emitted robot error-code surface still maps to the
    /// expected public categories.
    #[test]
    fn all_emitted_codes_have_expected_category() {
        let emitted_codes = [
            ("robot.agent_detection_error", ErrorCategory::Internal),
            ("robot.approval_error", ErrorCategory::Policy),
            ("robot.assignment_not_found", ErrorCategory::Workflow),
            ("robot.cass_error", ErrorCategory::Network),
            ("robot.cass_invalid_json", ErrorCategory::Internal),
            ("robot.cass_not_installed", ErrorCategory::Config),
            ("robot.cass_output_too_large", ErrorCategory::Internal),
            ("robot.cass_timeout", ErrorCategory::Network),
            ("robot.caut_error", ErrorCategory::Network),
            ("robot.circuit_open", ErrorCategory::Wezterm),
            ("robot.code_not_found", ErrorCategory::Config),
            ("robot.config_error", ErrorCategory::Config),
            ("robot.cursor_discontinuity", ErrorCategory::Storage),
            ("robot.event_not_found", ErrorCategory::Storage),
            ("robot.feature_not_available", ErrorCategory::Config),
            ("robot.fts_query_error", ErrorCategory::Storage),
            ("robot.internal_error", ErrorCategory::Internal),
            ("robot.invalid_args", ErrorCategory::Config),
            ("robot.invalid_service", ErrorCategory::Config),
            ("robot.mission_approval_denied", ErrorCategory::Workflow),
            ("robot.mission_approval_expired", ErrorCategory::Workflow),
            ("robot.mission_approval_required", ErrorCategory::Workflow),
            ("robot.mission_contention", ErrorCategory::Workflow),
            ("robot.mission_dispatch_error", ErrorCategory::Workflow),
            ("robot.mission_error", ErrorCategory::Workflow),
            ("robot.mission_invalid_json", ErrorCategory::Workflow),
            (
                "robot.mission_kill_switch_activated",
                ErrorCategory::Workflow,
            ),
            ("robot.mission_not_found", ErrorCategory::Workflow),
            ("robot.mission_oversize", ErrorCategory::Workflow),
            ("robot.mission_policy_denied", ErrorCategory::Workflow),
            ("robot.mission_rate_limited", ErrorCategory::Workflow),
            ("robot.mission_read_failed", ErrorCategory::Workflow),
            (
                "robot.mission_reservation_conflict",
                ErrorCategory::Workflow,
            ),
            ("robot.mission_serialize_failed", ErrorCategory::Workflow),
            ("robot.mission_stale_state", ErrorCategory::Workflow),
            ("robot.mission_validation_failed", ErrorCategory::Workflow),
            ("robot.mission_write_failed", ErrorCategory::Workflow),
            ("robot.not_implemented", ErrorCategory::Config),
            ("robot.pane_not_found", ErrorCategory::Wezterm),
            ("robot.policy_denied", ErrorCategory::Policy),
            ("robot.rate_limited", ErrorCategory::Policy),
            ("robot.require_approval", ErrorCategory::Policy),
            ("robot.reservation_conflict", ErrorCategory::Storage),
            ("robot.rule_not_found", ErrorCategory::Pattern),
            ("robot.storage_error", ErrorCategory::Storage),
            ("robot.storage_effect_indeterminate", ErrorCategory::Storage),
            ("robot.timeout", ErrorCategory::Network),
            ("robot.tx_error", ErrorCategory::Workflow),
            ("robot.tx_execution_failed", ErrorCategory::Workflow),
            ("robot.tx_invalid_json", ErrorCategory::Workflow),
            ("robot.tx_in_progress", ErrorCategory::Workflow),
            ("robot.tx_lock_failed", ErrorCategory::Workflow),
            ("robot.tx_not_found", ErrorCategory::Workflow),
            ("robot.tx_oversize", ErrorCategory::Workflow),
            ("robot.tx_read_failed", ErrorCategory::Workflow),
            ("robot.tx_rollback_proof_conflict", ErrorCategory::Workflow),
            ("robot.tx_rollback_proof_missing", ErrorCategory::Workflow),
            ("robot.tx_serialize_failed", ErrorCategory::Workflow),
            ("robot.tx_validation_failed", ErrorCategory::Workflow),
            ("robot.tx_write_failed", ErrorCategory::Workflow),
            ("robot.unknown_subcommand", ErrorCategory::Config),
            ("robot.unsupported", ErrorCategory::Config),
            ("robot.wezterm_command_failed", ErrorCategory::Wezterm),
            ("robot.wezterm_error", ErrorCategory::Wezterm),
            ("robot.mux_version_skew", ErrorCategory::Wezterm),
            ("robot.wezterm_not_found", ErrorCategory::Wezterm),
            ("robot.wezterm_not_running", ErrorCategory::Wezterm),
            (
                "robot.wezterm_mutation_indeterminate",
                ErrorCategory::Wezterm,
            ),
            ("robot.wezterm_output_too_large", ErrorCategory::Wezterm),
            ("robot.wezterm_parse_error", ErrorCategory::Wezterm),
            ("robot.wezterm_socket_not_found", ErrorCategory::Wezterm),
            ("robot.workflow_aborted", ErrorCategory::Workflow),
            ("robot.workflow_error", ErrorCategory::Workflow),
            ("robot.workflow_not_found", ErrorCategory::Workflow),
        ];

        for (code, expected_category) in emitted_codes {
            let parsed = ErrorCode::parse(code).expect("emitted robot error code should parse");
            assert_eq!(
                parsed.category(),
                expected_category,
                "unexpected category for emitted robot code {code}"
            );
        }
    }

    #[test]
    fn mission_failure_retryability_matches_plan_contract() {
        use crate::plan::{MissionFailureCode, MissionFailureRetryability};

        let cases = [
            MissionFailureCode::PolicyDenied,
            MissionFailureCode::ReservationConflict,
            MissionFailureCode::RateLimited,
            MissionFailureCode::StaleState,
            MissionFailureCode::DispatchError,
            MissionFailureCode::ApprovalRequired,
            MissionFailureCode::ApprovalDenied,
            MissionFailureCode::ApprovalExpired,
            MissionFailureCode::KillSwitchActivated,
        ];

        for failure in cases {
            let code = ErrorCode::parse(failure.error_code())
                .expect("mission failure error code should parse");
            assert_eq!(
                code.is_retryable(),
                matches!(
                    failure.retryability(),
                    MissionFailureRetryability::Retryable
                ),
                "robot_types retryability drifted from MissionFailureCode for {}",
                failure.error_code()
            );
        }
    }

    #[test]
    fn parsed_error_code_from_response() {
        let json = json!({
            "ok": false,
            "error": "init failed",
            "error_code": "robot.storage_error",
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        assert_eq!(
            resp.parsed_error_code(),
            Some(ErrorCode::parse("robot.storage_error").unwrap())
        );
    }

    // -- Data type parsing --------------------------------------------------

    #[test]
    fn parse_get_text_with_truncation() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_id": 3,
                "text": "output...",
                "tail_lines": 50,
                "escapes_included": true,
                "truncated": true,
                "truncation_info": {
                    "original_bytes": 10000,
                    "returned_bytes": 5000,
                    "original_lines": 200,
                    "returned_lines": 50
                }
            },
            "elapsed_ms": 12,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.truncated);
        let info = data.truncation_info.unwrap();
        assert_eq!(info.original_bytes, Some(10000));
        assert_eq!(info.returned_lines, 50);
    }

    #[test]
    fn parse_get_text_with_truncation_without_original_bytes() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_id": 3,
                "text": "output...",
                "tail_lines": 50,
                "escapes_included": true,
                "truncated": true,
                "truncation_info": {
                    "returned_bytes": 5000,
                    "original_lines": 200,
                    "returned_lines": 50
                }
            },
            "elapsed_ms": 12,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.truncated);
        let info = data.truncation_info.unwrap();
        assert_eq!(info.original_bytes, None);
        assert_eq!(info.returned_bytes, 5000);
        assert_eq!(info.original_lines, 200);
        assert_eq!(info.returned_lines, 50);
    }

    #[test]
    fn parse_batch_get_text_data() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_ids": [0, 1],
                "tail_lines": 20,
                "escapes_included": false,
                "results": {
                    "0": {
                        "status": "ok",
                        "text": "ready",
                        "truncated": false
                    },
                    "1": {
                        "status": "error",
                        "code": "robot.pane_not_found",
                        "message": "Pane not found: 1",
                        "hint": "Use 'ft robot state' to list panes."
                    }
                }
            },
            "elapsed_ms": 4,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<BatchGetTextData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.pane_ids, vec![0, 1]);
        assert!(
            matches!(
                data.results.get(&0),
                Some(PaneTextResult::Ok { text, .. }) if text == "ready"
            ),
            "pane 0 should decode as ok text"
        );
        assert!(
            matches!(
                data.results.get(&1),
                Some(PaneTextResult::Error { code, .. }) if code == "robot.pane_not_found"
            ),
            "pane 1 should decode as pane-not-found error"
        );
    }

    #[test]
    fn parse_state_with_text_data() {
        let json = json!({
            "ok": true,
            "data": {
                "panes": [{
                    "pane_id": 2,
                    "pane_uuid": "abc-123",
                    "tab_id": 10,
                    "window_id": 11,
                    "domain": "local",
                    "title": "shell",
                    "cwd": "/tmp",
                    "observed": true
                }],
                "tail_lines": 10,
                "escapes_included": true,
                "pane_text": {
                    "2": {
                        "status": "ok",
                        "text": "line1\\nline2",
                        "truncated": true,
                        "truncation_info": {
                            "original_bytes": 1000,
                            "returned_bytes": 200,
                            "original_lines": 100,
                            "returned_lines": 10
                        }
                    }
                }
            },
            "elapsed_ms": 9,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<StateWithTextData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.panes.len(), 1);
        assert_eq!(data.panes[0].pane_id, 2);
        assert_eq!(data.tail_lines, 10);
        assert!(
            matches!(
                data.pane_text.get(&2),
                Some(PaneTextResult::Ok {
                    truncated: true,
                    ..
                })
            ),
            "pane 2 should decode as truncated ok text"
        );
    }

    #[test]
    fn parse_wait_for_data() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_id": 1,
                "pattern": "\\$",
                "matched": true,
                "elapsed_ms": 500,
                "polls": 10,
                "is_regex": true
            },
            "elapsed_ms": 510,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WaitForData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.matched);
        assert!(data.is_regex);
        assert_eq!(data.polls, 10);
    }

    #[test]
    fn parse_search_data() {
        let json = json!({
            "ok": true,
            "data": {
                "query": "error",
                "results": [{
                    "segment_id": 1,
                    "pane_id": 2,
                    "seq": 5,
                    "captured_at": 1700000000000i64,
                    "score": 1.5,
                    "snippet": "...error occurred..."
                }],
                "total_hits": 1,
                "limit": 20
            },
            "elapsed_ms": 3,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<SearchData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.total_hits, 1);
        assert!((data.results[0].score - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_events_data() {
        let json = json!({
            "ok": true,
            "data": {
                "events": [{
                    "id": 42,
                    "pane_id": 1,
                    "rule_id": "codex.build_error",
                    "pack_id": "codex",
                    "event_type": "error",
                    "severity": "high",
                    "confidence": 0.95,
                    "captured_at": 1700000000000i64
                }],
                "total_count": 1,
                "limit": 50,
                "unhandled_only": false
            },
            "elapsed_ms": 8,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<EventsData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.events.len(), 1);
        assert_eq!(data.events[0].rule_id, "codex.build_error");
        assert!((data.events[0].confidence - 0.95).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_workflow_run_data() {
        let json = json!({
            "ok": true,
            "data": {
                "workflow_name": "fix_build",
                "pane_id": 1,
                "execution_id": "exec-abc",
                "status": "running",
                "started_at": 1700000000000i64
            },
            "elapsed_ms": 15,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WorkflowRunData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.workflow_name, "fix_build");
        assert_eq!(data.status, "running");
    }

    #[test]
    fn parse_workflow_list_data() {
        let json = json!({
            "ok": true,
            "data": {
                "workflows": [
                    {"name": "fix_build", "enabled": true},
                    {"name": "notify", "enabled": false}
                ],
                "total": 2,
                "enabled_count": 1
            },
            "elapsed_ms": 2,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WorkflowListData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.total, 2);
        assert!(data.workflows[0].enabled);
        assert!(!data.workflows[1].enabled);
    }

    #[test]
    fn parse_rules_list_data() {
        let json = json!({
            "ok": true,
            "data": {
                "rules": [{
                    "id": "codex.build_error",
                    "agent_type": "codex",
                    "event_type": "error",
                    "severity": "high",
                    "description": "Build error detected",
                    "anchor_count": 3,
                    "has_regex": true
                }],
                "pack_filter": "codex"
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<RulesListData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.rules[0].id, "codex.build_error");
        assert!(data.rules[0].has_regex);
    }

    #[test]
    fn parse_rules_test_data() {
        let json = json!({
            "ok": true,
            "data": {
                "text_length": 500,
                "match_count": 2,
                "matches": [
                    {
                        "rule_id": "codex.build_error",
                        "start": 10,
                        "end": 30,
                        "matched_text": "error: cannot find",
                        "trace": {
                            "anchors_checked": true,
                            "regex_matched": true
                        }
                    }
                ]
            },
            "elapsed_ms": 5,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<RulesTestData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.match_count, 2);
        assert!(data.matches[0].trace.as_ref().unwrap().regex_matched);
    }

    #[test]
    fn parse_why_data() {
        let json = json!({
            "ok": true,
            "data": {
                "code": "robot.policy_denied",
                "category": "robot",
                "title": "Action denied by safety policy",
                "explanation": "The requested action was blocked by policy.",
                "suggestions": ["check workspace permissions", "run ft doctor"]
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WhyData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.code, "robot.policy_denied");
        assert_eq!(data.suggestions.unwrap().len(), 2);
    }

    #[test]
    fn parse_approve_data() {
        let json = json!({
            "ok": true,
            "data": {
                "code": "AP-abc123",
                "valid": true,
                "created_at": 1700000000000u64,
                "action_kind": "send_text",
                "pane_id": 1,
                "expires_at": 1700000060000u64
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<ApproveData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.valid);
        assert_eq!(data.action_kind.as_deref(), Some("send_text"));
    }

    #[test]
    fn parse_accounts_list_data() {
        let json = json!({
            "ok": true,
            "data": {
                "accounts": [{
                    "account_id": "acc-1",
                    "service": "anthropic",
                    "percent_remaining": 85.5,
                    "last_refreshed_at": 1700000000000i64
                }],
                "total": 1,
                "service": "anthropic",
                "pick_preview": {
                    "selected_account_id": "acc-1",
                    "selected_name": "Primary",
                    "selection_reason": "Highest percent_remaining (85.5%)",
                    "threshold_percent": 5.0,
                    "candidates_count": 1,
                    "filtered_count": 0,
                    "quota_advisory": {
                        "availability": "available",
                        "low_quota_threshold_percent": 10.0,
                        "selected_percent_remaining": 85.5,
                        "blocking": false
                    }
                }
            },
            "elapsed_ms": 3,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<AccountsListData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.accounts[0].percent_remaining, Some(85.5));
        let pick = data.pick_preview.expect("pick preview should parse");
        let advisory = pick.quota_advisory.expect("quota advisory should parse");
        assert_eq!(advisory.availability, "available");
        assert!(!advisory.blocking);
    }

    #[test]
    fn parse_reservations_list_data() {
        let json = json!({
            "ok": true,
            "data": {
                "reservations": [{
                    "id": 1,
                    "pane_id": 5,
                    "owner_kind": "agent",
                    "owner_id": "codex-1",
                    "reason": "build monitoring",
                    "created_at": 1700000000000i64,
                    "expires_at": 1700000060000i64,
                    "status": "active"
                }],
                "total": 1
            },
            "elapsed_ms": 2,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<ReservationsListData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.reservations[0].status, "active");
        assert_eq!(
            data.reservations[0].reason.as_deref(),
            Some("build monitoring")
        );
    }

    #[test]
    fn parse_untyped_response() {
        let raw = r#"{"ok":true,"data":{"foo":"bar"},"elapsed_ms":1,"version":"0.1.0","now":0}"#;
        let resp = parse_response_untyped(raw).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.data.unwrap()["foo"], "bar");
    }

    #[test]
    fn from_json_convenience() {
        let raw = r#"{"ok":true,"data":{"pane_id":1,"text":"hi","tail_lines":10,"escapes_included":false},"elapsed_ms":1,"version":"0.1.0","now":0}"#;
        let resp = RobotResponse::<GetTextData>::from_json(raw).unwrap();
        assert_eq!(resp.data.unwrap().text, "hi");
    }

    #[test]
    fn tolerant_of_missing_optional_fields() {
        // Minimal envelope with only required fields in data
        let json = json!({
            "ok": true,
            "data": {
                "events": [],
                "total_count": 0,
                "limit": 20
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<EventsData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.pane_filter.is_none());
        assert!(!data.unhandled_only);
        assert!(!data.would_handle);
    }

    #[test]
    fn robot_error_display() {
        let err = RobotError {
            code: Some("robot.pane_not_found".to_string()),
            message: "pane not found".to_string(),
            hint: Some("check pane id".to_string()),
        };
        assert_eq!(err.to_string(), "[robot.pane_not_found] pane not found");

        let err_no_code = RobotError {
            code: None,
            message: "something failed".to_string(),
            hint: None,
        };
        assert_eq!(err_no_code.to_string(), "something failed");
    }

    #[test]
    fn quick_start_data_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "description": "Quick start guide",
                "global_flags": [{"flag": "--pane", "env_var": "FT_PANE", "description": "target pane"}],
                "core_loop": [{"step": 1, "action": "get text", "command": "ft robot get-text"}],
                "commands": [{
                    "name": "get-text",
                    "args": "--pane <ID>",
                    "summary": "Get pane text",
                    "examples": ["ft robot get-text --pane 1"]
                }],
                "tips": ["use --format json"],
                "error_handling": {
                    "common_codes": [{"code": "robot.pane_not_found", "meaning": "pane not found", "recovery": "check id"}],
                    "safety_notes": ["always check ok field"]
                }
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<QuickStartData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.global_flags.len(), 1);
        assert_eq!(data.core_loop[0].step, 1);
        assert_eq!(data.commands[0].name, "get-text");
        assert_eq!(
            data.error_handling.common_codes[0].code,
            "robot.pane_not_found"
        );
    }

    #[test]
    fn workflow_abort_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "execution_id": "exec-xyz",
                "aborted": true,
                "forced": false,
                "workflow_name": "fix_build",
                "previous_status": "running"
            },
            "elapsed_ms": 5,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WorkflowAbortData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.aborted);
        assert!(!data.forced);
    }

    #[test]
    fn rules_lint_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "total_rules": 50,
                "rules_checked": 48,
                "errors": [],
                "warnings": [{"rule_id": "x.y", "category": "style", "message": "no desc"}],
                "passed": true
            },
            "elapsed_ms": 30,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<RulesLintData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.passed);
        assert_eq!(data.warnings.len(), 1);
    }

    #[test]
    fn event_mutation_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "event_id": 99,
                "changed": true,
                "annotations": {"triage_state": "resolved"}
            },
            "elapsed_ms": 2,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<EventMutationData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.event_id, 99);
        assert_eq!(data.changed, Some(true));
    }

    #[test]
    fn rule_detail_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "id": "codex.build_error",
                "agent_type": "codex",
                "event_type": "error",
                "severity": "high",
                "description": "Build error detected",
                "anchors": ["error:", "failed"],
                "regex": "error\\[E\\d+\\]",
                "workflow": "fix_build"
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<RuleDetailData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.anchors.len(), 2);
        assert!(data.regex.is_some());
    }

    #[test]
    fn workflow_status_list_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "executions": [{
                    "execution_id": "exec-1",
                    "workflow_name": "fix_build",
                    "status": "completed"
                }],
                "count": 1,
                "active_only": true
            },
            "elapsed_ms": 3,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WorkflowStatusListData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.count, 1);
        assert_eq!(data.executions[0].status, "completed");
    }

    #[test]
    fn send_data_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_id": 1,
                "injection": {"status": "allowed", "summary": "echo hello", "pane_id": 1, "action": "send_text", "decision": {"decision": "allow"}}
            },
            "elapsed_ms": 50,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<SendData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.pane_id, 1);
        assert!(data.injection.is_object());
        assert!(data.submit.is_none());
    }

    #[test]
    fn send_data_parses_submit_receipt() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_id": 1,
                "injection": {"status": "allowed", "summary": "echo hello", "pane_id": 1, "action": "send_text", "decision": {"decision": "allow"}},
                "submit": {
                    "state": "queued_behind_operation",
                    "agent_type": "codex",
                    "profile_id": "default",
                    "profile_version": "2026-06-07",
                    "attempts": 1,
                    "evidence_rule_ids": ["policy.allow"],
                    "elapsed_ms": 50,
                    "polls": 3,
                    "cursor_before": "pane:1:seq:10",
                    "cursor_after": "pane:1:seq:12",
                    "idempotency_key": "rk:0123456789abcdef"
                }
            },
            "elapsed_ms": 50,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<SendData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        let submit = data.submit.expect("submit receipt");

        assert_eq!(submit.state, SubmitReceiptState::QueuedBehindOperation);
        assert_eq!(submit.guarantee_level, SubmitGuaranteeLevel::Write);
        assert!(submit.guarantee_met);
        assert_eq!(submit.agent_type.as_deref(), Some("codex"));
        assert_eq!(submit.profile_id.as_deref(), Some("default"));
        assert_eq!(submit.profile_version.as_deref(), Some("2026-06-07"));
        assert_eq!(submit.attempts, 1);
        assert_eq!(submit.evidence_rule_ids, vec!["policy.allow"]);
        assert_eq!(submit.elapsed_ms, 50);
        assert_eq!(submit.polls, 3);
        assert_eq!(submit.cursor_before.as_deref(), Some("pane:1:seq:10"));
        assert_eq!(submit.cursor_after.as_deref(), Some("pane:1:seq:12"));
        assert_eq!(submit.idempotency_key, "rk:0123456789abcdef");
    }

    #[test]
    fn submit_receipt_round_trips_through_json_and_toon() {
        fn normalize_integral_toon_numbers(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Array(items) => {
                    for item in items {
                        normalize_integral_toon_numbers(item);
                    }
                }
                serde_json::Value::Object(map) => {
                    for value in map.values_mut() {
                        normalize_integral_toon_numbers(value);
                    }
                }
                serde_json::Value::Number(number) => {
                    if let Some(float) = number.as_f64() {
                        #[allow(clippy::cast_precision_loss)]
                        let max_u64 = u64::MAX as f64;
                        if float.fract() == 0.0 && float >= 0.0 && float <= max_u64 {
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            let integer = float as u64;
                            *value = serde_json::Value::Number(serde_json::Number::from(integer));
                        }
                    }
                }
                serde_json::Value::Bool(_)
                | serde_json::Value::Null
                | serde_json::Value::String(_) => {}
            }
        }

        let receipt = SubmitReceipt {
            state: SubmitReceiptState::Submitted,
            guarantee_level: SubmitGuaranteeLevel::Submitted,
            guarantee_met: true,
            agent_type: None,
            profile_id: None,
            profile_version: None,
            attempts: 1,
            evidence_rule_ids: vec!["policy.allow".to_string()],
            elapsed_ms: 9,
            polls: 0,
            cursor_before: None,
            cursor_after: None,
            idempotency_key: "rk:feedfacecafebeef".to_string(),
        };
        let json = serde_json::to_value(&receipt).unwrap();
        let back: SubmitReceipt = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, receipt);

        let toon = toon_rust::encode(json, None);
        let decoded = toon_rust::try_decode(&toon, None).expect("decode submit receipt toon");
        let decoded_json =
            toon_rust::cli::json_stringify::json_stringify_lines(&decoded, 0).join("\n");
        let mut decoded_value: serde_json::Value = serde_json::from_str(&decoded_json).unwrap();
        normalize_integral_toon_numbers(&mut decoded_value);
        let roundtripped: SubmitReceipt = serde_json::from_value(decoded_value).unwrap();
        assert_eq!(roundtripped, receipt);
    }

    #[test]
    fn reserve_data_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "reservation": {
                    "id": 7,
                    "pane_id": 3,
                    "owner_kind": "agent",
                    "owner_id": "codex-1",
                    "created_at": 1700000000000i64,
                    "expires_at": 1700000060000i64,
                    "status": "active"
                }
            },
            "elapsed_ms": 4,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<ReserveData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.reservation.id, 7);
        assert_eq!(data.reservation.status, "active");
    }

    #[test]
    fn release_data_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "reservation_id": 7,
                "released": true
            },
            "elapsed_ms": 2,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<ReleaseData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.released);
    }

    #[test]
    fn accounts_refresh_parses() {
        let json = json!({
            "ok": true,
            "data": {
                "service": "anthropic",
                "refreshed_count": 2,
                "refreshed_at": "2025-01-01T00:00:00Z",
                "accounts": [
                    {"account_id": "a1", "service": "anthropic", "percent_remaining": 90.0, "last_refreshed_at": 0},
                    {"account_id": "a2", "service": "anthropic", "percent_remaining": 50.0, "last_refreshed_at": 0}
                ]
            },
            "elapsed_ms": 100,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<AccountsRefreshData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.refreshed_count, 2);
        assert_eq!(data.accounts.len(), 2);
    }

    // -----------------------------------------------------------------------
    // Batch — RubyBeaver wa-1u90p.7.1
    // -----------------------------------------------------------------------

    #[test]
    fn from_json_bytes_convenience() {
        let raw = br#"{"ok":true,"data":{"pane_id":5,"text":"bytes","tail_lines":1,"escapes_included":true},"elapsed_ms":2,"version":"0.2.0","now":99}"#;
        let resp = RobotResponse::<GetTextData>::from_json_bytes(raw).unwrap();
        let data = resp.data.unwrap();
        assert_eq!(data.pane_id, 5);
        assert_eq!(data.text, "bytes");
        assert!(data.escapes_included);
    }

    #[test]
    fn into_result_err_no_message_uses_fallback() {
        // Error response with no `error` field should produce "unknown error".
        let json = json!({
            "ok": false,
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let err = resp.into_result().unwrap_err();
        assert_eq!(err.message, "unknown error");
        assert!(err.code.is_none());
        assert!(err.hint.is_none());
    }

    #[test]
    fn into_result_err_preserves_hint() {
        let json = json!({
            "ok": false,
            "error": "rate limited",
            "error_code": "robot.rate_limited",
            "hint": "wait 60 seconds",
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        let err = resp.into_result().unwrap_err();
        assert_eq!(err.hint.as_deref(), Some("wait 60 seconds"));
        assert_eq!(err.message, "rate limited");
    }

    #[test]
    fn parsed_error_code_returns_none_when_absent() {
        let json = json!({
            "ok": true,
            "data": {"pane_id": 1, "text": "ok", "tail_lines": 1, "escapes_included": false},
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        assert!(resp.parsed_error_code().is_none());
    }

    #[test]
    fn parsed_error_code_returns_none_for_invalid_prefix() {
        let json = json!({
            "ok": false,
            "error": "bad",
            "error_code": "FT-9999",
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<GetTextData> = serde_json::from_value(json).unwrap();
        assert!(resp.parsed_error_code().is_none());
    }

    #[test]
    fn error_code_parse_invalid_format() {
        assert!(ErrorCode::parse("FT-abc").is_none());
        assert!(ErrorCode::parse("robot.").is_none());
        assert!(ErrorCode::parse("robot.bad-code").is_none());
        assert!(ErrorCode::parse("robot.BAD").is_none());
    }

    #[test]
    fn error_code_display_trait() {
        assert_eq!(
            format!("{}", ErrorCode::parse("robot.pane_not_found").unwrap()),
            "robot.pane_not_found"
        );
        assert_eq!(
            format!("{}", ErrorCode::parse("robot.storage_error").unwrap()),
            "robot.storage_error"
        );
        assert_eq!(
            format!("{}", ErrorCode::parse("robot.future_error_code").unwrap()),
            "robot.future_error_code"
        );
    }

    #[test]
    fn error_code_unmapped_robot_code_is_internal() {
        let code = ErrorCode::parse("robot.unknown_surface").unwrap();
        assert_eq!(code.category(), ErrorCategory::Internal);
    }

    /// [ft-tzolj] Every code in the `hint_for` registry must resolve to
    /// a non-empty static string. The list mirrors the registry's
    /// match arms so a future bulk addition without a hint immediately
    /// stands out in the diff.
    #[test]
    fn hint_for_covers_recognized_codes_with_non_empty_strings() {
        let recognized = [
            "robot.pane_not_found",
            "robot.wezterm_not_found",
            "robot.wezterm_not_running",
            "robot.wezterm_socket_not_found",
            "robot.wezterm_command_failed",
            "robot.wezterm_error",
            "robot.wezterm_mutation_indeterminate",
            "robot.wezterm_parse_error",
            "robot.wezterm_output_too_large",
            "robot.mux_version_skew",
            "robot.circuit_open",
            "robot.timeout",
            "robot.cass_timeout",
            "robot.rate_limited",
            "robot.policy_denied",
            "robot.require_approval",
            "robot.approval_error",
            "robot.storage_error",
            "robot.storage_effect_indeterminate",
            "robot.fts_query_error",
            "robot.reservation_conflict",
            "robot.event_not_found",
            "robot.cursor_discontinuity",
            "robot.tx_lock_failed",
            "robot.tx_in_progress",
            "robot.tx_oversize",
            "robot.tx_rollback_proof_conflict",
            "robot.tx_rollback_proof_missing",
            "robot.mission_oversize",
            "robot.mission_kill_switch_activated",
            "robot.mission_reservation_conflict",
            "robot.mission_approval_expired",
            "robot.cass_not_installed",
            "robot.cass_invalid_json",
            "robot.cass_output_too_large",
            "robot.config_error",
            "robot.feature_not_available",
            "robot.unsupported",
            "robot.not_implemented",
            "robot.invalid_args",
            "robot.unknown_subcommand",
            "robot.internal_error",
            "robot.agent_detection_error",
        ];
        for raw in recognized {
            let code = ErrorCode::parse(raw).expect("recognized code parses");
            let hint = hint_for(&code);
            assert!(hint.is_some(), "missing hint for {raw}");
            if let Some(hint) = hint {
                assert!(!hint.is_empty(), "hint for {raw} must be non-empty");
            }
        }
    }

    /// [ft-tzolj] Unknown codes must return None — callers should NOT
    /// fabricate a generic hint. Absence is the signal that the code
    /// needs a registry entry.
    #[test]
    fn hint_for_returns_none_for_unknown_codes() {
        let code = ErrorCode::parse("robot.no_hint_here").unwrap();
        assert!(hint_for(&code).is_none());
    }

    /// [ft-tzolj] Anchor a few hints against their actual content so a
    /// careless edit (typo, wrong action) doesn't pass the
    /// non-empty-string check above.
    #[test]
    fn hint_for_anchors_high_traffic_codes() {
        let pane = ErrorCode::parse("robot.pane_not_found").unwrap();
        assert!(
            hint_for(&pane).unwrap().contains("ft robot state"),
            "pane_not_found hint must direct operator at ft robot state"
        );

        let policy = ErrorCode::parse("robot.policy_denied").unwrap();
        assert!(
            hint_for(&policy)
                .unwrap()
                .contains("ft why --recent denied"),
            "policy_denied hint must direct operator at ft why --recent denied"
        );

        let killswitch = ErrorCode::parse("robot.mission_kill_switch_activated").unwrap();
        assert!(
            hint_for(&killswitch).unwrap().contains("--kill-switch off"),
            "killswitch hint must direct operator at rerunning with --kill-switch off"
        );

        let mux_indeterminate = ErrorCode::parse("robot.wezterm_mutation_indeterminate").unwrap();
        let mux_hint = hint_for(&mux_indeterminate).unwrap();
        assert!(mux_hint.contains("Reconcile live mux state"));
        assert!(mux_hint.contains("do not blindly retry"));

        let storage_indeterminate = ErrorCode::parse("robot.storage_effect_indeterminate").unwrap();
        let storage_hint = hint_for(&storage_indeterminate).unwrap();
        assert!(storage_hint.contains("Reconcile the affected state"));
        assert!(storage_hint.contains("do not automatically retry"));

        let oversized = ErrorCode::parse("robot.wezterm_output_too_large").unwrap();
        assert!(
            hint_for(&oversized)
                .unwrap()
                .contains("retrying the same oversized response cannot succeed")
        );
    }

    #[test]
    fn error_code_retryable_exhaustive() {
        let retryable = [
            "robot.wezterm_not_running",
            "robot.wezterm_socket_not_found",
            "robot.wezterm_command_failed",
            "robot.timeout",
            "robot.rate_limited",
            "robot.circuit_open",
        ];
        for code in retryable {
            assert!(
                ErrorCode::parse(code).unwrap().is_retryable(),
                "expected retryable: {code}"
            );
        }

        let non_retryable = [
            "robot.wezterm_not_found",
            "robot.wezterm_mutation_indeterminate",
            "robot.wezterm_parse_error",
            "robot.wezterm_output_too_large",
            "robot.mux_version_skew",
            "robot.pane_not_found",
            "robot.storage_error",
            "robot.storage_effect_indeterminate",
            "robot.cursor_discontinuity",
            "robot.reservation_conflict",
            "robot.policy_denied",
            "robot.require_approval",
            "robot.workflow_aborted",
            "robot.workflow_error",
            "robot.workflow_not_found",
            "robot.config_error",
            "robot.internal_error",
            "robot.future_error_code",
        ];
        for code in non_retryable {
            assert!(
                !ErrorCode::parse(code).unwrap().is_retryable(),
                "expected non-retryable: {code}"
            );
        }
    }

    #[test]
    fn error_code_clone_copy_eq_hash() {
        let a = ErrorCode::parse("robot.storage_error").unwrap();
        let b = a.clone();
        let c = a.clone();
        assert_eq!(a, b);
        assert_eq!(b, c);

        // Verify Hash works by inserting into a HashSet
        let mut set = std::collections::HashSet::new();
        set.insert(a.clone());
        set.insert(b.clone());
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn robot_error_implements_std_error() {
        let err = RobotError {
            code: Some("robot.internal_error".to_string()),
            message: "internal".to_string(),
            hint: None,
        };
        // Verify the Error trait is implemented (source returns None by default)
        let as_error: &dyn std::error::Error = &err;
        assert!(as_error.source().is_none());
    }

    #[test]
    fn envelope_serialize_deserialize_roundtrip() {
        let original = RobotResponse {
            ok: true,
            data: Some(GetTextData {
                pane_id: 42,
                text: "roundtrip".to_string(),
                tail_lines: 200,
                escapes_included: true,
                truncated: false,
                truncation_info: None,
            }),
            error_data: None,
            error: None,
            error_code: None,
            hint: None,
            elapsed_ms: 7,
            version: "1.0.0".to_string(),
            now: 1700000000000,
            schema_version: RobotResponse::<GetTextData>::SCHEMA_VERSION,
        };
        let serialized = serde_json::to_string(&original).unwrap();
        let deserialized: RobotResponse<GetTextData> = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized.ok, original.ok);
        assert_eq!(deserialized.elapsed_ms, 7);
        assert_eq!(deserialized.version, "1.0.0");
        // br-ft-fpcvz: schema_version round-trips.
        assert_eq!(
            deserialized.schema_version,
            RobotResponse::<GetTextData>::SCHEMA_VERSION
        );
        let data = deserialized.data.unwrap();
        assert_eq!(data.pane_id, 42);
        assert_eq!(data.text, "roundtrip");
    }

    #[test]
    fn envelope_schema_version_constant_is_initial_value() {
        // br-ft-fpcvz: pin the initial schema version. When the
        // envelope shape changes, bump this constant + the
        // serde-default function in lockstep, and update this
        // test to assert the new value.
        assert_eq!(RobotResponse::<GetTextData>::SCHEMA_VERSION, 1);
    }

    #[test]
    fn envelope_success_carries_current_schema_version() {
        // br-ft-fpcvz: every outgoing success envelope carries
        // SCHEMA_VERSION. Client compat-checking gates rely on
        // this — without it, the field would default to 1 from
        // serde even on a newer server.
        let resp = RobotResponse::success(
            GetTextData {
                pane_id: 1,
                text: "x".to_string(),
                tail_lines: 1,
                escapes_included: false,
                truncated: false,
                truncation_info: None,
            },
            1,
        );
        assert_eq!(
            resp.schema_version,
            RobotResponse::<GetTextData>::SCHEMA_VERSION
        );
    }

    #[test]
    fn envelope_forward_compat_old_wire_json_without_schema_version_decodes() {
        // br-ft-fpcvz forward-compat acceptance: a wire envelope
        // emitted by a pre-fix server (no `schema_version` field)
        // must decode cleanly with `schema_version = 1` via the
        // serde default. Prevents the field's introduction from
        // breaking older clients reading older audit-table rows.
        let pre_fix_wire = serde_json::json!({
            "ok": true,
            "data": {
                "pane_id": 7,
                "text": "old wire",
                "tail_lines": 100,
                "escapes_included": false,
                "truncated": false,
            },
            "elapsed_ms": 12,
            "version": "0.9.0",
            "now": 1700000000000_u64,
        });
        let decoded: RobotResponse<GetTextData> =
            serde_json::from_value(pre_fix_wire).expect("forward-compat decode");
        assert_eq!(decoded.schema_version, 1);
        assert!(decoded.ok);
        assert_eq!(decoded.data.unwrap().pane_id, 7);
    }

    #[test]
    fn envelope_serialized_json_includes_schema_version_field() {
        // br-ft-fpcvz: outgoing JSON must include the
        // schema_version field literally. A client reading the
        // wire stream extracts it without needing to know the
        // serde-default fallback — round-trip-only assertions
        // would pass even if serialization omitted the field.
        let resp = RobotResponse::success(
            GetTextData {
                pane_id: 1,
                text: "x".to_string(),
                tail_lines: 1,
                escapes_included: false,
                truncated: false,
                truncation_info: None,
            },
            1,
        );
        let value = serde_json::to_value(&resp).unwrap();
        let object = value.as_object().expect("envelope is a JSON object");
        assert!(
            object.contains_key("schema_version"),
            "outgoing envelope must include schema_version: {object:?}"
        );
        assert_eq!(
            object.get("schema_version").and_then(|v| v.as_u64()),
            Some(u64::from(RobotResponse::<GetTextData>::SCHEMA_VERSION))
        );
    }

    #[test]
    fn success_envelope_omits_absent_error_fields() {
        let resp = RobotResponse::success(
            GetTextData {
                pane_id: 1,
                text: "ok".to_string(),
                tail_lines: 1,
                escapes_included: false,
                truncated: false,
                truncation_info: None,
            },
            5,
        );
        let value = serde_json::to_value(&resp).unwrap();
        let object = value.as_object().unwrap();
        assert!(object.contains_key("data"));
        assert!(!object.contains_key("error"));
        assert!(!object.contains_key("error_code"));
        assert!(!object.contains_key("hint"));
    }

    #[test]
    fn error_envelope_omits_absent_data_field() {
        let resp: RobotResponse<GetTextData> = RobotResponse {
            ok: false,
            data: None,
            error_data: None,
            error: Some("pane missing".to_string()),
            error_code: Some("robot.pane_not_found".to_string()),
            hint: None,
            elapsed_ms: 2,
            version: "0.1.0".to_string(),
            now: 1700000000000,
            schema_version: RobotResponse::<GetTextData>::SCHEMA_VERSION,
        };
        let value = serde_json::to_value(&resp).unwrap();
        let object = value.as_object().unwrap();
        assert!(!object.contains_key("data"));
        assert_eq!(
            object.get("error"),
            Some(&serde_json::json!("pane missing"))
        );
        assert_eq!(
            object.get("error_code"),
            Some(&serde_json::json!("robot.pane_not_found"))
        );
        assert!(!object.contains_key("hint"));
    }

    #[test]
    fn pane_state_data_minimal_optional_fields() {
        let json = json!({
            "pane_id": 10,
            "tab_id": 20,
            "window_id": 30,
            "domain": "ssh"
        });
        let psd: PaneStateData = serde_json::from_value(json).unwrap();
        assert_eq!(psd.pane_id, 10);
        assert_eq!(psd.domain, "ssh");
        assert!(psd.pane_uuid.is_none());
        assert!(psd.title.is_none());
        assert!(psd.cwd.is_none());
        assert!(!psd.observed);
        assert!(psd.ignore_reason.is_none());
    }

    #[test]
    fn search_hit_with_semantic_and_fusion_fields() {
        let json = json!({
            "ok": true,
            "data": {
                "query": "deploy",
                "results": [{
                    "segment_id": 10,
                    "pane_id": 3,
                    "seq": 100,
                    "captured_at": 1700000000000i64,
                    "score": 2.5,
                    "snippet": "deploying...",
                    "content": "full content here",
                    "semantic_score": 0.87,
                    "fusion_rank": 1
                }],
                "total_hits": 1,
                "limit": 10,
                "mode": "hybrid",
                "pane_filter": 3,
                "since_filter": 1699999000000i64,
                "until_filter": 1700001000000i64
            },
            "elapsed_ms": 15,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<SearchData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.mode.as_deref(), Some("hybrid"));
        assert_eq!(data.pane_filter, Some(3));
        assert_eq!(data.since_filter, Some(1699999000000));
        assert_eq!(data.until_filter, Some(1700001000000));
        let hit = &data.results[0];
        assert!((hit.semantic_score.unwrap() - 0.87).abs() < f64::EPSILON);
        assert_eq!(hit.fusion_rank, Some(1));
        assert_eq!(hit.content.as_deref(), Some("full content here"));
    }

    #[test]
    fn event_item_with_would_handle_with() {
        let json = json!({
            "ok": true,
            "data": {
                "events": [{
                    "id": 100,
                    "pane_id": 5,
                    "rule_id": "test.timeout",
                    "pack_id": "test",
                    "event_type": "warning",
                    "severity": "medium",
                    "confidence": 0.80,
                    "captured_at": 1700000000000i64,
                    "handled_at": 1700000010000i64,
                    "workflow_id": "wf-99",
                    "extracted": {"key": "val"},
                    "annotations": {"label": "timeout"},
                    "would_handle_with": {
                        "workflow": "restart_service",
                        "preview_command": "systemctl restart app",
                        "first_step": "check_health",
                        "estimated_duration_ms": 5000,
                        "would_run": true,
                        "reason": "auto policy"
                    }
                }],
                "total_count": 1,
                "limit": 10,
                "would_handle": true,
                "dry_run": true
            },
            "elapsed_ms": 20,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<EventsData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(data.would_handle);
        assert!(data.dry_run);
        let ev = &data.events[0];
        assert_eq!(ev.handled_at, Some(1700000010000));
        assert_eq!(ev.workflow_id.as_deref(), Some("wf-99"));
        let wh = ev.would_handle_with.as_ref().unwrap();
        assert_eq!(wh.workflow, "restart_service");
        assert_eq!(wh.first_step.as_deref(), Some("check_health"));
        assert_eq!(wh.estimated_duration_ms, Some(5000));
        assert_eq!(wh.would_run, Some(true));
    }

    #[test]
    fn workflow_info_with_trigger_event_types() {
        let json = json!({
            "name": "auto_fix",
            "enabled": true,
            "trigger_event_types": ["error", "warning"],
            "requires_pane": true
        });
        let info: WorkflowInfo = serde_json::from_value(json).unwrap();
        assert!(info.enabled);
        assert_eq!(
            info.trigger_event_types.as_ref().unwrap(),
            &["error", "warning"]
        );
        assert_eq!(info.requires_pane, Some(true));
    }

    #[test]
    fn workflow_status_data_full_parse() {
        let json = json!({
            "ok": true,
            "data": {
                "execution_id": "exec-full",
                "workflow_name": "deploy",
                "pane_id": 8,
                "trigger_event_id": 55,
                "status": "running",
                "message": "step 2 of 4",
                "started_at": 1700000000000i64,
                "completed_at": null,
                "current_step": 2,
                "total_steps": 4,
                "plan": {"steps": ["a", "b", "c", "d"]},
                "created_at": 1699999990000i64
            },
            "elapsed_ms": 5,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WorkflowStatusData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.execution_id, "exec-full");
        assert_eq!(data.pane_id, Some(8));
        assert_eq!(data.trigger_event_id, Some(55));
        assert_eq!(data.current_step, Some(2));
        assert_eq!(data.total_steps, Some(4));
        assert!(data.plan.is_some());
        assert!(data.completed_at.is_none());
        assert_eq!(data.created_at, Some(1699999990000));
    }

    #[test]
    fn account_info_with_all_optional_fields() {
        let json = json!({
            "account_id": "acc-full",
            "service": "openai",
            "name": "Work Account",
            "percent_remaining": 42.5,
            "reset_at": "2025-02-01T00:00:00Z",
            "tokens_used": 100000,
            "tokens_remaining": 400000,
            "tokens_limit": 500000,
            "last_refreshed_at": 1700000000000i64,
            "last_used_at": 1700000005000i64
        });
        let info: AccountInfo = serde_json::from_value(json).unwrap();
        assert_eq!(info.name.as_deref(), Some("Work Account"));
        assert_eq!(info.tokens_used, Some(100000));
        assert_eq!(info.tokens_remaining, Some(400000));
        assert_eq!(info.tokens_limit, Some(500000));
        assert_eq!(info.reset_at.as_deref(), Some("2025-02-01T00:00:00Z"));
        assert_eq!(info.last_used_at, Some(1700000005000));
    }

    #[test]
    fn rules_lint_with_fixture_coverage() {
        let json = json!({
            "ok": true,
            "data": {
                "total_rules": 10,
                "rules_checked": 10,
                "errors": [{"rule_id": "a.b", "category": "error", "message": "bad regex", "suggestion": "fix it"}],
                "warnings": [],
                "fixture_coverage": {
                    "rules_with_fixtures": 8,
                    "rules_without_fixtures": ["c.d", "e.f"],
                    "total_fixtures": 24
                },
                "passed": false
            },
            "elapsed_ms": 10,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<RulesLintData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(!data.passed);
        assert_eq!(data.errors.len(), 1);
        assert_eq!(data.errors[0].suggestion.as_deref(), Some("fix it"));
        let fc = data.fixture_coverage.unwrap();
        assert_eq!(fc.rules_with_fixtures, 8);
        assert_eq!(fc.rules_without_fixtures, vec!["c.d", "e.f"]);
        assert_eq!(fc.total_fixtures, 24);
    }

    #[test]
    fn parse_response_typed_convenience() {
        let raw = r#"{"ok":true,"data":{"pane_id":1,"pattern":"ok","matched":false,"elapsed_ms":100,"polls":5},"elapsed_ms":110,"version":"0.1.0","now":0}"#;
        let resp: RobotResponse<WaitForData> = parse_response(raw).unwrap();
        let data = resp.into_result().unwrap();
        assert!(!data.matched);
        assert_eq!(data.polls, 5);
        assert!(!data.is_regex);
    }

    #[test]
    fn events_data_with_all_filters_populated() {
        let json = json!({
            "ok": true,
            "data": {
                "events": [],
                "total_count": 0,
                "limit": 100,
                "pane_filter": 7,
                "rule_id_filter": "codex.panic",
                "event_type_filter": "error",
                "triage_state_filter": "open",
                "label_filter": "critical",
                "unhandled_only": true,
                "since_filter": 1699000000000i64
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<EventsData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.pane_filter, Some(7));
        assert_eq!(data.rule_id_filter.as_deref(), Some("codex.panic"));
        assert_eq!(data.event_type_filter.as_deref(), Some("error"));
        assert_eq!(data.triage_state_filter.as_deref(), Some("open"));
        assert_eq!(data.label_filter.as_deref(), Some("critical"));
        assert!(data.unhandled_only);
        assert_eq!(data.since_filter, Some(1699000000000));
    }

    #[test]
    fn error_code_roundtrip_for_representative_robot_codes() {
        let variants = [
            "robot.wezterm_not_found",
            "robot.wezterm_not_running",
            "robot.wezterm_socket_not_found",
            "robot.pane_not_found",
            "robot.wezterm_command_failed",
            "robot.wezterm_mutation_indeterminate",
            "robot.wezterm_parse_error",
            "robot.wezterm_output_too_large",
            "robot.mux_version_skew",
            "robot.circuit_open",
            "robot.rule_not_found",
            "robot.storage_error",
            "robot.storage_effect_indeterminate",
            "robot.event_not_found",
            "robot.fts_query_error",
            "robot.reservation_conflict",
            "robot.policy_denied",
            "robot.require_approval",
            "robot.rate_limited",
            "robot.workflow_aborted",
            "robot.workflow_error",
            "robot.workflow_not_found",
            "robot.mission_error",
            "robot.tx_error",
            "robot.timeout",
            "robot.cass_timeout",
            "robot.feature_not_available",
            "robot.config_error",
            "robot.internal_error",
        ];
        for code in variants {
            let parsed = ErrorCode::parse(code).unwrap();
            assert_eq!(parsed.as_str(), code);
            assert_eq!(ErrorCode::parse(parsed.as_str()).unwrap(), parsed);
        }
    }

    #[test]
    fn send_data_with_wait_for_and_verification_error() {
        let json = json!({
            "ok": true,
            "data": {
                "pane_id": 3,
                "injection": {"status": "allowed"},
                "wait_for": {
                    "pane_id": 3,
                    "pattern": "\\$",
                    "matched": false,
                    "elapsed_ms": 10000,
                    "polls": 50,
                    "is_regex": true
                },
                "verification_error": "timed out waiting for prompt"
            },
            "elapsed_ms": 10050,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<SendData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert_eq!(data.pane_id, 3);
        let wf = data.wait_for.unwrap();
        assert!(!wf.matched);
        assert_eq!(wf.polls, 50);
        assert!(wf.is_regex);
        assert_eq!(
            data.verification_error.as_deref(),
            Some("timed out waiting for prompt")
        );
    }

    #[test]
    fn truncation_info_serialize_roundtrip() {
        let info = TruncationInfo {
            original_bytes: Some(50000),
            returned_bytes: 8000,
            original_lines: 1000,
            returned_lines: 100,
        };
        let serialized = serde_json::to_string(&info).unwrap();
        let deserialized: TruncationInfo = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized.original_bytes, Some(50000));
        assert_eq!(deserialized.returned_bytes, 8000);
        assert_eq!(deserialized.original_lines, 1000);
        assert_eq!(deserialized.returned_lines, 100);

        let info_none = TruncationInfo {
            original_bytes: None,
            returned_bytes: 8000,
            original_lines: 1000,
            returned_lines: 100,
        };
        let serialized_none = serde_json::to_string(&info_none).unwrap();
        assert!(!serialized_none.contains("original_bytes"));
        let deserialized_none: TruncationInfo = serde_json::from_str(&serialized_none).unwrap();
        assert_eq!(deserialized_none.original_bytes, None);
    }

    #[test]
    fn approve_data_with_dry_run_and_fingerprint() {
        let json = json!({
            "ok": true,
            "data": {
                "code": "AP-dry",
                "valid": false,
                "dry_run": true,
                "action_fingerprint": "sha256:abc123def456"
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<ApproveData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        assert!(!data.valid);
        assert_eq!(data.dry_run, Some(true));
        assert_eq!(
            data.action_fingerprint.as_deref(),
            Some("sha256:abc123def456")
        );
        // Optional fields absent
        assert!(data.created_at.is_none());
        assert!(data.pane_id.is_none());
        assert!(data.expires_at.is_none());
    }

    #[test]
    fn why_data_with_see_also() {
        let json = json!({
            "ok": true,
            "data": {
                "code": "robot.wezterm_not_running",
                "category": "robot",
                "title": "Backend not running",
                "explanation": "The current terminal backend is not available.",
                "suggestions": ["install wezterm"],
                "see_also": ["robot.wezterm_not_found", "robot.wezterm_socket_not_found"]
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<WhyData> = serde_json::from_value(json).unwrap();
        let data = resp.into_result().unwrap();
        let see_also = data.see_also.unwrap();
        assert_eq!(see_also.len(), 2);
        assert_eq!(see_also[0], "robot.wezterm_not_found");
        assert_eq!(see_also[1], "robot.wezterm_socket_not_found");
    }

    #[test]
    fn quota_advisory_with_warning() {
        let json = json!({
            "availability": "low",
            "low_quota_threshold_percent": 15.0,
            "selected_percent_remaining": 12.0,
            "warning": "Account approaching quota limit",
            "blocking": true
        });
        let advisory: AccountQuotaAdvisoryInfo = serde_json::from_value(json).unwrap();
        assert_eq!(advisory.availability, "low");
        assert!(advisory.blocking);
        assert_eq!(
            advisory.warning.as_deref(),
            Some("Account approaching quota limit")
        );
        assert!((advisory.selected_percent_remaining.unwrap() - 12.0).abs() < f64::EPSILON);
    }

    #[test]
    fn reservation_info_with_released_at() {
        let json = json!({
            "id": 42,
            "pane_id": 10,
            "owner_kind": "human",
            "owner_id": "user-1",
            "reason": "debugging",
            "created_at": 1700000000000i64,
            "expires_at": 1700000060000i64,
            "released_at": 1700000030000i64,
            "status": "released"
        });
        let info: ReservationInfo = serde_json::from_value(json).unwrap();
        assert_eq!(info.status, "released");
        assert_eq!(info.released_at, Some(1700000030000));
        assert_eq!(info.owner_kind, "human");
    }

    // ========================================================================
    // Search API types (ft-dr6zv.1.6)
    // ========================================================================

    #[test]
    fn scoring_breakdown_full_roundtrip() {
        let breakdown = SearchScoringBreakdown {
            bm25_score: Some(8.42),
            matching_terms: vec!["cargo".to_string(), "build".to_string()],
            semantic_similarity: Some(0.87),
            embedder_tier: Some("fastembed".to_string()),
            rrf_rank: Some(3),
            rrf_score: Some(0.0156),
            reranker_score: Some(0.92),
            final_score: 0.92,
        };
        let json = serde_json::to_string(&breakdown).unwrap();
        let parsed: SearchScoringBreakdown = serde_json::from_str(&json).unwrap();
        assert!((parsed.bm25_score.unwrap() - 8.42).abs() < 1e-10);
        assert_eq!(parsed.matching_terms.len(), 2);
        assert!((parsed.semantic_similarity.unwrap() - 0.87).abs() < 1e-10);
        assert_eq!(parsed.embedder_tier.as_deref(), Some("fastembed"));
        assert_eq!(parsed.rrf_rank, Some(3));
        assert!((parsed.reranker_score.unwrap() - 0.92).abs() < 1e-10);
    }

    #[test]
    fn scoring_breakdown_minimal() {
        let json = json!({ "final_score": 5.0 });
        let parsed: SearchScoringBreakdown = serde_json::from_value(json).unwrap();
        assert!((parsed.final_score - 5.0).abs() < 1e-10);
        assert!(parsed.bm25_score.is_none());
        assert_eq!(parsed.matching_terms, [] as [std::string::String; 0]);
        assert!(parsed.semantic_similarity.is_none());
        assert!(parsed.reranker_score.is_none());
    }

    #[test]
    fn explained_search_hit_flattens_base_hit() {
        let json = json!({
            "segment_id": 100,
            "pane_id": 5,
            "seq": 42,
            "captured_at": 1700000000000i64,
            "score": 0.95,
            "snippet": "$ >>cargo build<<",
            "scoring": {
                "bm25_score": 7.5,
                "matching_terms": ["cargo"],
                "final_score": 0.95
            }
        });
        let hit: ExplainedSearchHit = serde_json::from_value(json).unwrap();
        assert_eq!(hit.hit.segment_id, 100);
        assert_eq!(hit.hit.pane_id, 5);
        assert_eq!(hit.hit.snippet.as_deref(), Some("$ >>cargo build<<"));
        assert!((hit.scoring.bm25_score.unwrap() - 7.5).abs() < 1e-10);
        assert_eq!(hit.scoring.matching_terms, vec!["cargo"]);
    }

    #[test]
    fn search_explain_data_roundtrip() {
        let data = SearchExplainData {
            query: "compile error".to_string(),
            results: vec![],
            total_hits: 0,
            limit: 20,
            pane_filter: Some(3),
            mode: "hybrid".to_string(),
            timing: Some(SearchPipelineTiming {
                total_us: 1500,
                lexical_us: Some(400),
                semantic_us: Some(800),
                fusion_us: Some(200),
                rerank_us: Some(100),
            }),
            tier_metrics: None,
        };
        let json = serde_json::to_string(&data).unwrap();
        let parsed: SearchExplainData = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.query, "compile error");
        assert_eq!(parsed.pane_filter, Some(3));
        assert_eq!(parsed.mode, "hybrid");
        let timing = parsed.timing.unwrap();
        assert_eq!(timing.total_us, 1500);
        assert_eq!(timing.lexical_us, Some(400));
        assert_eq!(timing.semantic_us, Some(800));
    }

    #[test]
    fn search_stream_phase_tags() {
        let fast = SearchStreamPhase::Fast { result_count: 10 };
        let json = serde_json::to_string(&fast).unwrap();
        assert!(json.contains("\"type\":\"phase_fast\""));
        let parsed: SearchStreamPhase = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(parsed, SearchStreamPhase::Fast { result_count: 10 }),
            "expected Fast variant"
        );

        let quality = SearchStreamPhase::Quality { result_count: 5 };
        let json = serde_json::to_string(&quality).unwrap();
        assert!(json.contains("\"type\":\"phase_quality\""));

        let done = SearchStreamPhase::Done {
            total_results: 15,
            total_us: 2500,
        };
        let json = serde_json::to_string(&done).unwrap();
        assert!(json.contains("\"type\":\"phase_done\""));
        let parsed: SearchStreamPhase = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(
                parsed,
                SearchStreamPhase::Done {
                    total_results: 15,
                    total_us: 2500,
                }
            ),
            "expected Done variant"
        );
    }

    #[test]
    fn pipeline_status_data_roundtrip() {
        let status = SearchPipelineStatusData {
            state: "running".to_string(),
            watermarks: vec![
                PipelineWatermarkInfo {
                    pane_id: 1,
                    last_indexed_at_ms: 1700000000000,
                    total_docs_indexed: 42,
                    session_id: Some("sess-a".to_string()),
                },
                PipelineWatermarkInfo {
                    pane_id: 2,
                    last_indexed_at_ms: 1700000005000,
                    total_docs_indexed: 18,
                    session_id: None,
                },
            ],
            total_ticks: 100,
            total_docs_indexed: 60,
            total_lines_consumed: 3000,
            index_stats: None,
        };
        let json = serde_json::to_string(&status).unwrap();
        let parsed: SearchPipelineStatusData = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.state, "running");
        assert_eq!(parsed.watermarks.len(), 2);
        assert_eq!(parsed.watermarks[0].pane_id, 1);
        assert_eq!(parsed.watermarks[0].total_docs_indexed, 42);
        assert_eq!(parsed.watermarks[0].session_id.as_deref(), Some("sess-a"));
        assert_eq!(parsed.total_ticks, 100);
        assert_eq!(parsed.total_docs_indexed, 60);
    }

    #[test]
    fn pipeline_control_result_roundtrip() {
        let result = SearchPipelineControlResult {
            action: "pause".to_string(),
            success: true,
            state_after: "paused".to_string(),
            message: Some("Pipeline paused successfully".to_string()),
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: SearchPipelineControlResult = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.action, "pause");
        assert!(parsed.success);
        assert_eq!(parsed.state_after, "paused");
        assert_eq!(
            parsed.message.as_deref(),
            Some("Pipeline paused successfully")
        );
    }

    #[test]
    fn pipeline_control_result_minimal() {
        let json = json!({
            "action": "resume",
            "success": true,
            "state_after": "running"
        });
        let parsed: SearchPipelineControlResult = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.action, "resume");
        assert!(parsed.message.is_none());
    }

    #[test]
    fn search_explain_in_robot_envelope() {
        let json = json!({
            "ok": true,
            "data": {
                "query": "error compiling",
                "results": [{
                    "segment_id": 1,
                    "pane_id": 5,
                    "seq": 10,
                    "captured_at": 1700000000000i64,
                    "score": 0.88,
                    "scoring": {
                        "bm25_score": 6.2,
                        "matching_terms": ["error", "compiling"],
                        "semantic_similarity": 0.85,
                        "embedder_tier": "fastembed",
                        "rrf_rank": 1,
                        "rrf_score": 0.0167,
                        "final_score": 0.88
                    }
                }],
                "total_hits": 1,
                "limit": 20,
                "mode": "hybrid"
            },
            "elapsed_ms": 42,
            "version": "0.1.0",
            "now": 1700000000000u64
        });
        let resp: RobotResponse<SearchExplainData> = serde_json::from_value(json).unwrap();
        assert!(resp.ok);
        let data = resp.into_result().unwrap();
        assert_eq!(data.results.len(), 1);
        let hit = &data.results[0];
        assert_eq!(hit.hit.pane_id, 5);
        assert_eq!(hit.scoring.matching_terms.len(), 2);
        assert_eq!(hit.scoring.embedder_tier.as_deref(), Some("fastembed"));
    }

    #[test]
    fn pipeline_status_in_robot_envelope() {
        let json = json!({
            "ok": true,
            "data": {
                "state": "paused",
                "watermarks": [],
                "total_ticks": 0,
                "total_docs_indexed": 0,
                "total_lines_consumed": 0
            },
            "elapsed_ms": 1,
            "version": "0.1.0",
            "now": 0
        });
        let resp: RobotResponse<SearchPipelineStatusData> = serde_json::from_value(json).unwrap();
        assert!(resp.ok);
        let data = resp.into_result().unwrap();
        assert_eq!(data.state, "paused");
        assert!(data.watermarks.is_empty());
    }

    // --- Agent Inventory ---

    #[test]
    fn installed_agent_info_serde_roundtrip() {
        let info = InstalledAgentInfo {
            slug: "claude".to_string(),
            display_name: Some("Claude Code".to_string()),
            detected: true,
            evidence: vec!["default root exists: ~/.claude".to_string()],
            root_paths: vec!["/home/user/.claude".to_string()],
            config_path: Some("/home/user/.claude/config.json".to_string()),
            binary_path: Some("/usr/local/bin/claude".to_string()),
            version: Some("1.2.3".to_string()),
        };
        let json = serde_json::to_string(&info).unwrap();
        let parsed: InstalledAgentInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.slug, "claude");
        assert_eq!(parsed.display_name.as_deref(), Some("Claude Code"));
        assert!(parsed.detected);
        assert_eq!(parsed.evidence.len(), 1);
        assert_eq!(parsed.root_paths.len(), 1);
        assert_eq!(
            parsed.config_path.as_deref(),
            Some("/home/user/.claude/config.json")
        );
        assert_eq!(parsed.binary_path.as_deref(), Some("/usr/local/bin/claude"));
        assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn installed_agent_info_skips_empty_fields() {
        let info = InstalledAgentInfo {
            slug: "codex".to_string(),
            display_name: None,
            detected: false,
            evidence: vec![],
            root_paths: vec![],
            config_path: None,
            binary_path: None,
            version: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("display_name"));
        assert!(!json.contains("evidence"));
        assert!(!json.contains("root_paths"));
        assert!(!json.contains("config_path"));
        assert!(!json.contains("binary_path"));
        assert!(!json.contains("version"));
    }

    #[test]
    fn running_agent_info_serde_roundtrip() {
        let info = RunningAgentInfo {
            slug: "gemini".to_string(),
            display_name: Some("Gemini".to_string()),
            state: "working".to_string(),
            session_id: Some("sess-123".to_string()),
            source: "pattern_engine".to_string(),
            pane_id: 42,
        };
        let json = serde_json::to_string(&info).unwrap();
        let parsed: RunningAgentInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.slug, "gemini");
        assert_eq!(parsed.state, "working");
        assert_eq!(parsed.session_id.as_deref(), Some("sess-123"));
        assert_eq!(parsed.source, "pattern_engine");
        assert_eq!(parsed.pane_id, 42);
    }

    #[test]
    fn agent_inventory_summary_default() {
        let summary = AgentInventorySummary::default();
        assert_eq!(summary.installed_count, 0);
        assert_eq!(summary.running_count, 0);
        assert_eq!(summary.configured_count, 0);
        assert_eq!(summary.installed_but_idle_count, 0);
    }

    #[test]
    fn agent_inventory_data_full_roundtrip() {
        let mut running = std::collections::BTreeMap::new();
        running.insert(
            42,
            RunningAgentInfo {
                slug: "claude".to_string(),
                display_name: None,
                state: "working".to_string(),
                session_id: None,
                source: "pattern_engine".to_string(),
                pane_id: 42,
            },
        );
        let data = AgentInventoryData {
            installed: vec![InstalledAgentInfo {
                slug: "claude".to_string(),
                display_name: None,
                detected: true,
                evidence: vec!["found ~/.claude".to_string()],
                root_paths: vec![],
                config_path: None,
                binary_path: None,
                version: None,
            }],
            running,
            summary: AgentInventorySummary {
                installed_count: 1,
                running_count: 1,
                configured_count: 0,
                installed_but_idle_count: 0,
            },
            filesystem_detection_available: true,
        };
        let json = serde_json::to_string(&data).unwrap();
        let parsed: AgentInventoryData = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.installed.len(), 1);
        assert_eq!(parsed.running.len(), 1);
        assert!(parsed.running.contains_key(&42));
        assert_eq!(parsed.summary.installed_count, 1);
        assert_eq!(parsed.summary.running_count, 1);
        assert!(parsed.filesystem_detection_available);
    }

    #[test]
    fn agent_inventory_data_in_robot_envelope() {
        let json = json!({
            "ok": true,
            "data": {
                "installed": [{
                    "slug": "claude",
                    "detected": true,
                    "evidence": ["found ~/.claude"]
                }],
                "running": {
                    "42": {
                        "slug": "claude",
                        "state": "working",
                        "source": "pattern_engine",
                        "pane_id": 42
                    }
                },
                "summary": {
                    "installed_count": 1,
                    "running_count": 1,
                    "configured_count": 0,
                    "installed_but_idle_count": 0
                },
                "filesystem_detection_available": true
            },
            "elapsed_ms": 5,
            "version": "0.1.0",
            "now": 1700000000000u64
        });
        let resp: RobotResponse<AgentInventoryData> = serde_json::from_value(json).unwrap();
        assert!(resp.ok);
        let data = resp.into_result().unwrap();
        assert_eq!(data.installed.len(), 1);
        assert_eq!(data.installed[0].slug, "claude");
        assert_eq!(data.running.len(), 1);
        let agent = data.running.get(&42).unwrap();
        assert_eq!(agent.state, "working");
    }

    #[test]
    fn agent_detect_refresh_result_roundtrip() {
        let result = AgentDetectRefreshResult {
            refreshed: true,
            detected_count: 3,
            total_probed: 12,
            message: None,
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: AgentDetectRefreshResult = serde_json::from_str(&json).unwrap();
        assert!(parsed.refreshed);
        assert_eq!(parsed.detected_count, 3);
        assert_eq!(parsed.total_probed, 12);
        assert!(parsed.message.is_none());
    }

    #[test]
    fn agent_detect_refresh_with_message() {
        let result = AgentDetectRefreshResult {
            refreshed: false,
            detected_count: 0,
            total_probed: 0,
            message: Some("agent-detection feature not available".to_string()),
        };
        let json = serde_json::to_string(&result).unwrap();
        let parsed: AgentDetectRefreshResult = serde_json::from_str(&json).unwrap();
        assert!(!parsed.refreshed);
        assert_eq!(
            parsed.message.as_deref(),
            Some("agent-detection feature not available")
        );
    }

    #[test]
    fn from_installed_inventory_entry() {
        let entry = crate::agent_correlator::InstalledAgentInventoryEntry {
            slug: "codex".to_string(),
            detected: true,
            evidence: vec!["binary found".to_string()],
            root_paths: vec!["/home/user/.codex".to_string()],
            config_path: Some("/home/user/.codex/config.toml".to_string()),
            binary_path: None,
            version: Some("0.5.0".to_string()),
        };
        let info = InstalledAgentInfo::from(&entry);
        assert_eq!(info.slug, "codex");
        assert!(info.detected);
        assert_eq!(info.evidence.len(), 1);
        assert_eq!(
            info.config_path.as_deref(),
            Some("/home/user/.codex/config.toml")
        );
        assert_eq!(info.version.as_deref(), Some("0.5.0"));
    }

    #[test]
    fn from_running_inventory_entry() {
        let entry = crate::agent_correlator::RunningAgentInventoryEntry {
            slug: "claude".to_string(),
            state: "working".to_string(),
            session_id: Some("abc-123".to_string()),
            source: crate::agent_correlator::DetectionSource::PatternEngine,
        };
        let info = RunningAgentInfo::from((7u64, &entry));
        assert_eq!(info.slug, "claude");
        assert_eq!(info.state, "working");
        assert_eq!(info.session_id.as_deref(), Some("abc-123"));
        assert_eq!(info.source, "pattern_engine");
        assert_eq!(info.pane_id, 7);
    }

    #[test]
    fn from_agent_inventory() {
        let mut running = std::collections::BTreeMap::new();
        running.insert(
            10,
            crate::agent_correlator::RunningAgentInventoryEntry {
                slug: "claude".to_string(),
                state: "idle".to_string(),
                session_id: None,
                source: crate::agent_correlator::DetectionSource::PaneTitle,
            },
        );
        let inv = crate::agent_correlator::AgentInventory {
            installed: vec![
                crate::agent_correlator::InstalledAgentInventoryEntry {
                    slug: "claude".to_string(),
                    detected: true,
                    evidence: vec![],
                    root_paths: vec![],
                    config_path: Some("/p/config".to_string()),
                    binary_path: None,
                    version: None,
                },
                crate::agent_correlator::InstalledAgentInventoryEntry {
                    slug: "codex".to_string(),
                    detected: true,
                    evidence: vec![],
                    root_paths: vec![],
                    config_path: None,
                    binary_path: None,
                    version: None,
                },
            ],
            running,
        };
        let data = AgentInventoryData::from(&inv);
        assert_eq!(data.installed.len(), 2);
        assert_eq!(data.running.len(), 1);
        assert_eq!(data.summary.installed_count, 2);
        assert_eq!(data.summary.running_count, 1);
        assert_eq!(data.summary.configured_count, 1); // claude has config_path
        assert_eq!(data.summary.installed_but_idle_count, 1); // codex is installed but not running
    }

    #[test]
    fn from_agent_inventory_root_only_entry_is_not_counted_as_configured() {
        let inv = crate::agent_correlator::AgentInventory {
            installed: vec![crate::agent_correlator::InstalledAgentInventoryEntry {
                slug: "codex".to_string(),
                detected: true,
                evidence: vec!["default root exists: /home/user/.codex".to_string()],
                root_paths: vec!["/home/user/.codex".to_string()],
                config_path: None,
                binary_path: None,
                version: None,
            }],
            running: std::collections::BTreeMap::new(),
        };

        let data = AgentInventoryData::from(&inv);
        assert_eq!(data.summary.installed_count, 1);
        assert_eq!(data.summary.configured_count, 0);
        assert_eq!(data.summary.installed_but_idle_count, 1);
        assert_eq!(data.installed[0].config_path, None);
    }

    fn sample_agent_subspace_rpc_data() -> AgentSubspaceRpcData {
        let payload = json!({
            "method": "bead.status",
            "params": {
                "bead": "ft-7h5da.11.11",
                "state": "in_progress"
            }
        });
        AgentSubspaceRpcData {
            schema_version: AGENT_SUBSPACE_RPC_SCHEMA_VERSION,
            route: AGENT_SUBSPACE_RPC_ROUTE.to_string(),
            rpc_id: "rpc-20260614-001".to_string(),
            idempotency_key: "subspace:ft-7h5da.11.11:rpc-001".to_string(),
            sender_agent: "cod_10".to_string(),
            recipient_agent: "reviewer_1".to_string(),
            serialization: AgentSubspaceRpcSerialization::Json,
            payload_bytes: agent_subspace_rpc_payload_bytes(&payload).unwrap(),
            payload_sha256: agent_subspace_rpc_payload_sha256(&payload).unwrap(),
            payload,
            policy: AgentSubspaceRpcPolicyReceipt {
                decision: AgentSubspaceRpcPolicyDecision::Allow,
                policy_id: "agent-subspace.default".to_string(),
                approval_code: None,
            },
            redaction: AgentSubspaceRpcRedactionReceipt {
                state: AgentSubspaceRpcRedactionState::NoSensitiveFields,
                sensitivity_tier: "t1".to_string(),
                redacted_field_count: 0,
            },
            audit: AgentSubspaceRpcAuditReceipt {
                audit_id: "audit-subspace-001".to_string(),
                recorded_at_ms: 1_718_384_400_000,
            },
            delivery: AgentSubspaceRpcDeliveryReceipt {
                mode: AgentSubspaceRpcDeliveryMode::TerminalBypass,
                terminal_render_buffer: false,
                delivery_queue: "agent-subspace-rpc".to_string(),
                delivered_at_ms: Some(1_718_384_400_005),
            },
        }
    }

    #[test]
    fn agent_subspace_rpc_contract_validates_terminal_bypass_receipt() {
        let data = sample_agent_subspace_rpc_data();
        data.validate_contract().unwrap();
        assert_eq!(data.route, AGENT_SUBSPACE_RPC_ROUTE);
        assert_eq!(
            data.delivery.mode,
            AgentSubspaceRpcDeliveryMode::TerminalBypass
        );
        assert!(!data.delivery.terminal_render_buffer);

        let resp = RobotResponse::success(data.clone(), 7);
        let json = serde_json::to_string(&resp).unwrap();
        let back: RobotResponse<AgentSubspaceRpcData> = serde_json::from_str(&json).unwrap();
        assert!(back.ok);
        back.data.unwrap().validate_contract().unwrap();
    }

    #[test]
    fn agent_subspace_rpc_contract_rejects_terminal_render_buffer_delivery() {
        let mut data = sample_agent_subspace_rpc_data();
        data.delivery.terminal_render_buffer = true;

        let err = data.validate_contract().unwrap_err();
        assert_eq!(
            err,
            AgentSubspaceRpcContractError::TerminalRenderBufferDelivery
        );
    }

    #[test]
    fn agent_subspace_rpc_contract_rejects_payload_metadata_drift() {
        let mut data = sample_agent_subspace_rpc_data();
        data.payload["params"]["state"] = json!("closed");

        let err = data.validate_contract().unwrap_err();
        assert!(matches!(
            err,
            AgentSubspaceRpcContractError::PayloadByteCountMismatch { .. }
                | AgentSubspaceRpcContractError::PayloadDigestMismatch { .. }
        ));
    }

    #[test]
    fn agent_subspace_rpc_contract_rejects_oversize_payload() {
        let payload = json!({ "blob": "x".repeat(AGENT_SUBSPACE_RPC_MAX_PAYLOAD_BYTES) });
        let mut data = sample_agent_subspace_rpc_data();
        data.payload_bytes = agent_subspace_rpc_payload_bytes(&payload).unwrap();
        data.payload_sha256 = agent_subspace_rpc_payload_sha256(&payload).unwrap();
        data.payload = payload;

        let err = data.validate_contract().unwrap_err();
        assert!(matches!(
            err,
            AgentSubspaceRpcContractError::PayloadTooLarge { .. }
        ));
    }

    // -----------------------------------------------------------------------
    // Mission types (ft-1i2ge.5.2)
    // -----------------------------------------------------------------------

    #[test]
    fn mission_run_state_serde_roundtrip() {
        for state in [
            MissionRunState::Pending,
            MissionRunState::Succeeded,
            MissionRunState::Failed,
            MissionRunState::Cancelled,
        ] {
            let json = serde_json::to_string(&state).unwrap();
            let back: MissionRunState = serde_json::from_str(&json).unwrap();
            assert_eq!(back, state);
        }
    }

    #[test]
    fn mission_agent_state_serde_roundtrip() {
        for state in [
            MissionAgentState::NotRequired,
            MissionAgentState::Pending,
            MissionAgentState::Approved,
            MissionAgentState::Denied,
            MissionAgentState::Expired,
        ] {
            let json = serde_json::to_string(&state).unwrap();
            let back: MissionAgentState = serde_json::from_str(&json).unwrap();
            assert_eq!(back, state);
        }
    }

    #[test]
    fn mission_action_state_serde_roundtrip() {
        for state in [
            MissionActionState::Ready,
            MissionActionState::Blocked,
            MissionActionState::Completed,
        ] {
            let json = serde_json::to_string(&state).unwrap();
            let back: MissionActionState = serde_json::from_str(&json).unwrap();
            assert_eq!(back, state);
        }
    }

    #[test]
    fn mission_run_state_uses_snake_case() {
        assert_eq!(
            serde_json::to_string(&MissionRunState::Succeeded).unwrap(),
            "\"succeeded\""
        );
        assert_eq!(
            serde_json::to_string(&MissionAgentState::NotRequired).unwrap(),
            "\"not_required\""
        );
    }

    #[test]
    fn mission_assignment_counters_default() {
        let c = MissionAssignmentCounters::default();
        assert_eq!(c.pending_approval, 0);
        assert_eq!(c.approved, 0);
        assert_eq!(c.succeeded, 0);
        assert_eq!(c.failed, 0);
        assert_eq!(c.unresolved, 0);
    }

    #[test]
    fn mission_state_filters_minimal_serde() {
        let filters = MissionStateFilters {
            mission_state: None,
            run_state: None,
            agent_state: None,
            action_state: None,
            assignment_id: None,
            assignee: None,
            limit: 50,
        };
        let json = serde_json::to_string(&filters).unwrap();
        assert!(json.contains("\"limit\":50"));
        assert!(!json.contains("mission_state"));
        assert!(!json.contains("assignment_id"));
    }

    #[test]
    fn mission_state_filters_with_values() {
        let filters = MissionStateFilters {
            mission_state: Some(crate::plan::MissionLifecycleState::Running),
            run_state: Some(MissionRunState::Pending),
            agent_state: Some(MissionAgentState::Approved),
            action_state: Some(MissionActionState::Ready),
            assignment_id: Some("assign-1".to_string()),
            assignee: Some("agent-a".to_string()),
            limit: 10,
        };
        let json = serde_json::to_string(&filters).unwrap();
        let back: MissionStateFilters = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.mission_state,
            Some(crate::plan::MissionLifecycleState::Running)
        );
        assert_eq!(back.run_state, Some(MissionRunState::Pending));
        assert_eq!(back.agent_state, Some(MissionAgentState::Approved));
        assert_eq!(back.limit, 10);
    }

    #[test]
    fn mission_transition_info_serde() {
        let info = MissionTransitionInfo {
            kind: "approve".to_string(),
            to: "running".to_string(),
        };
        let json = serde_json::to_string(&info).unwrap();
        let back: MissionTransitionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind, "approve");
        assert_eq!(back.to, "running");
    }

    #[test]
    fn mission_assignment_data_serde_roundtrip() {
        let data = MissionAssignmentData {
            assignment_id: "a-1".to_string(),
            candidate_id: "c-1".to_string(),
            assignee: "agent-x".to_string(),
            depends_on: vec!["a-0".to_string()],
            preconditions: vec![crate::tx_plan_compiler::Precondition {
                kind: crate::tx_plan_compiler::PreconditionKind::TargetReachable {
                    target_id: "pane:7".to_string(),
                },
                description: "Observe the target before dispatch".to_string(),
                required: true,
            }],
            assigned_by: crate::plan::MissionActorRole::Planner,
            action_type: "send_text".to_string(),
            run_state: MissionRunState::Pending,
            agent_state: MissionAgentState::Approved,
            action_state: MissionActionState::Ready,
            approval_state: crate::plan::ApprovalState::NotRequired,
            outcome: None,
            reason_code: None,
            error_code: None,
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: MissionAssignmentData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.assignment_id, "a-1");
        assert_eq!(back.depends_on, vec!["a-0".to_string()]);
        assert_eq!(
            serde_json::to_value(&back.preconditions).unwrap(),
            serde_json::to_value(&data.preconditions).unwrap()
        );
        assert_eq!(back.run_state, MissionRunState::Pending);
        assert_eq!(back.agent_state, MissionAgentState::Approved);
    }

    #[test]
    fn mission_state_data_serde_roundtrip() {
        let data = MissionStateData {
            mission_file: "mission.json".to_string(),
            mission_id: "m-1".to_string(),
            title: "Test Mission".to_string(),
            mission_hash: "abc123".to_string(),
            lifecycle_state: crate::plan::MissionLifecycleState::Running,
            mission_matches_filter: true,
            candidate_count: 5,
            assignment_count: 3,
            matched_assignment_count: 2,
            returned_assignment_count: 2,
            filters: MissionStateFilters {
                mission_state: None,
                run_state: None,
                agent_state: None,
                action_state: None,
                assignment_id: None,
                assignee: None,
                limit: 50,
            },
            assignment_counters: MissionAssignmentCounters::default(),
            available_transitions: vec![MissionTransitionInfo {
                kind: "complete".to_string(),
                to: "completed".to_string(),
            }],
            assignments: vec![],
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: MissionStateData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mission_id, "m-1");
        assert_eq!(
            back.lifecycle_state,
            crate::plan::MissionLifecycleState::Running
        );
        assert_eq!(back.candidate_count, 5);
        assert_eq!(back.available_transitions.len(), 1);
    }

    #[test]
    fn mission_failure_catalog_entry_serde() {
        let entry = MissionFailureCatalogEntry {
            reason_code: "timeout".to_string(),
            error_code: "E-1001".to_string(),
            terminality: "non_terminal".to_string(),
            retryability: "retryable".to_string(),
            human_hint: "Retry after cooldown".to_string(),
            machine_hint: "retry_with_backoff".to_string(),
        };
        let json = serde_json::to_string(&entry).unwrap();
        let back: MissionFailureCatalogEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.reason_code, "timeout");
        assert_eq!(back.error_code, "E-1001");
    }

    #[test]
    fn mission_decision_data_serde_minimal() {
        let data = MissionDecisionData {
            assignment: MissionAssignmentData {
                assignment_id: "a-1".to_string(),
                candidate_id: "c-1".to_string(),
                assignee: "x".to_string(),
                depends_on: Vec::new(),
                preconditions: Vec::new(),
                assigned_by: crate::plan::MissionActorRole::Dispatcher,
                action_type: "send_text".to_string(),
                run_state: MissionRunState::Pending,
                agent_state: MissionAgentState::NotRequired,
                action_state: MissionActionState::Ready,
                approval_state: crate::plan::ApprovalState::NotRequired,
                outcome: None,
                reason_code: None,
                error_code: None,
            },
            candidate_action: None,
            dispatch_contract: None,
            dispatch_target: None,
            dry_run_execution: None,
            decision_error: None,
        };
        let json = serde_json::to_string(&data).unwrap();
        // Optional fields should be omitted.
        assert!(!json.contains("candidate_action"));
        assert!(!json.contains("dispatch_contract"));
        assert!(!json.contains("decision_error"));
    }

    #[test]
    fn mission_decisions_data_serde_roundtrip() {
        let data = MissionDecisionsData {
            mission_file: "m.json".to_string(),
            mission_id: "m-1".to_string(),
            title: "Test".to_string(),
            mission_hash: "hash".to_string(),
            lifecycle_state: crate::plan::MissionLifecycleState::Planned,
            mission_matches_filter: true,
            candidate_count: 1,
            assignment_count: 1,
            matched_assignment_count: 1,
            returned_assignment_count: 1,
            filters: MissionStateFilters {
                mission_state: None,
                run_state: None,
                agent_state: None,
                action_state: None,
                assignment_id: None,
                assignee: None,
                limit: 10,
            },
            available_transitions: vec![],
            failure_catalog: vec![],
            decisions: vec![],
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: MissionDecisionsData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mission_id, "m-1");
        assert_eq!(
            back.lifecycle_state,
            crate::plan::MissionLifecycleState::Planned
        );
    }

    #[test]
    fn mission_state_data_in_robot_envelope() {
        let data = MissionStateData {
            mission_file: "active.json".to_string(),
            mission_id: "m-test".to_string(),
            title: "Envelope Test".to_string(),
            mission_hash: "def456".to_string(),
            lifecycle_state: crate::plan::MissionLifecycleState::Completed,
            mission_matches_filter: true,
            candidate_count: 0,
            assignment_count: 0,
            matched_assignment_count: 0,
            returned_assignment_count: 0,
            filters: MissionStateFilters {
                mission_state: None,
                run_state: None,
                agent_state: None,
                action_state: None,
                assignment_id: None,
                assignee: None,
                limit: 50,
            },
            assignment_counters: MissionAssignmentCounters::default(),
            available_transitions: vec![],
            assignments: vec![],
        };
        let resp = RobotResponse::success(data, 5);
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"ok\":true"));
        assert!(json.contains("m-test"));
    }

    // ================================================================
    // Transactional Execution types
    // ================================================================

    #[test]
    fn tx_step_risk_serde_roundtrip() {
        for risk in [
            TxStepRisk::Low,
            TxStepRisk::Medium,
            TxStepRisk::High,
            TxStepRisk::Critical,
        ] {
            let json = serde_json::to_string(&risk).unwrap();
            let back: TxStepRisk = serde_json::from_str(&json).unwrap();
            assert_eq!(back, risk);
        }
    }

    #[test]
    fn tx_step_risk_uses_snake_case() {
        assert_eq!(
            serde_json::to_string(&TxStepRisk::Critical).unwrap(),
            "\"critical\""
        );
        assert_eq!(serde_json::to_string(&TxStepRisk::Low).unwrap(), "\"low\"");
    }

    #[test]
    fn tx_phase_state_serde_roundtrip() {
        for phase in [
            TxPhaseState::Planned,
            TxPhaseState::Preparing,
            TxPhaseState::Committing,
            TxPhaseState::Compensating,
            TxPhaseState::Completed,
            TxPhaseState::Aborted,
        ] {
            let json = serde_json::to_string(&phase).unwrap();
            let back: TxPhaseState = serde_json::from_str(&json).unwrap();
            assert_eq!(back, phase);
        }
    }

    #[test]
    fn tx_precondition_kind_tagged_serde() {
        let kind = TxPreconditionKind::ReservationHeld {
            paths: vec!["src/main.rs".to_string()],
        };
        let json = serde_json::to_string(&kind).unwrap();
        assert!(json.contains("\"kind\":\"reservation_held\""));
        let back: TxPreconditionKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, kind);
    }

    #[test]
    fn tx_compensation_kind_tagged_serde() {
        let kind = TxCompensationKind::RetryWithBackoff { max_retries: 3 };
        let json = serde_json::to_string(&kind).unwrap();
        assert!(json.contains("\"kind\":\"retry_with_backoff\""));
        let back: TxCompensationKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, kind);
    }

    #[test]
    fn tx_risk_summary_serde() {
        let summary = TxRiskSummaryData {
            total_steps: 5,
            high_risk_count: 1,
            critical_risk_count: 0,
            uncompensated_steps: 0,
            overall_risk: TxStepRisk::Medium,
        };
        let json = serde_json::to_string(&summary).unwrap();
        let back: TxRiskSummaryData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.total_steps, 5);
        assert_eq!(back.overall_risk, TxStepRisk::Medium);
    }

    #[test]
    fn tx_plan_data_serde_roundtrip() {
        let plan = TxPlanData {
            plan_id: "plan-001".to_string(),
            plan_hash: 0xdeadbeef,
            steps: vec![TxStepData {
                id: "s1".to_string(),
                bead_id: "b1".to_string(),
                agent_id: "agent-a".to_string(),
                description: "Deploy service".to_string(),
                depends_on: vec![],
                preconditions: vec![TxPreconditionData {
                    kind: TxPreconditionKind::PolicyApproved,
                    description: "Policy check".to_string(),
                    required: true,
                }],
                compensations: vec![TxCompensatingActionData {
                    step_id: "s1".to_string(),
                    description: "Rollback deploy".to_string(),
                    action_type: TxCompensationKind::Rollback,
                }],
                risk: TxStepRisk::Medium,
                score: 0.85,
            }],
            execution_order: vec!["s1".to_string()],
            parallel_levels: vec![vec!["s1".to_string()]],
            risk_summary: TxRiskSummaryData {
                total_steps: 1,
                high_risk_count: 0,
                critical_risk_count: 0,
                uncompensated_steps: 0,
                overall_risk: TxStepRisk::Medium,
            },
            rejected_edges: vec![],
        };
        let json = serde_json::to_string(&plan).unwrap();
        let back: TxPlanData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.plan_id, "plan-001");
        assert_eq!(back.plan_hash, 0xdeadbeef);
        assert_eq!(back.steps.len(), 1);
        assert_eq!(back.steps[0].preconditions.len(), 1);
        assert_eq!(back.steps[0].compensations.len(), 1);
    }

    #[test]
    fn tx_step_outcome_variants_serde() {
        let outcomes = vec![
            TxStepOutcome::Success {
                result: Some("ok".to_string()),
            },
            TxStepOutcome::Failed {
                error_code: "FT-5001".to_string(),
                error_message: "timeout".to_string(),
                compensated: true,
            },
            TxStepOutcome::Skipped {
                reason: "precondition unmet".to_string(),
            },
            TxStepOutcome::Compensated {
                compensation_result: "rolled back".to_string(),
            },
            TxStepOutcome::Pending,
        ];
        for outcome in &outcomes {
            let json = serde_json::to_string(outcome).unwrap();
            let back: TxStepOutcome = serde_json::from_str(&json).unwrap();
            assert_eq!(&back, outcome);
        }
    }

    #[test]
    fn tx_resume_recommendation_serde() {
        for rec in [
            TxResumeRecommendation::ContinueFromCheckpoint,
            TxResumeRecommendation::RestartFresh,
            TxResumeRecommendation::CompensateAndAbort,
            TxResumeRecommendation::AlreadyComplete,
        ] {
            let json = serde_json::to_string(&rec).unwrap();
            let back: TxResumeRecommendation = serde_json::from_str(&json).unwrap();
            assert_eq!(back, rec);
        }
    }

    #[test]
    fn tx_run_data_serde() {
        let data = TxRunData {
            execution_id: "exec-001".to_string(),
            plan_id: "plan-001".to_string(),
            plan_hash: 0xbeef,
            phase: TxPhaseState::Completed,
            step_count: 2,
            completed_count: 2,
            failed_count: 0,
            skipped_count: 0,
            records: vec![TxStepRecordData {
                ordinal: 0,
                step_id: "s1".to_string(),
                idem_key: "txk:abc123".to_string(),
                execution_id: "exec-001".to_string(),
                timestamp_ms: 1700000000000,
                outcome: TxStepOutcome::Success { result: None },
                risk: TxStepRisk::Low,
                prev_hash: "genesis".to_string(),
                agent_id: "agent-a".to_string(),
            }],
            chain_verification: TxChainVerificationData {
                chain_intact: true,
                first_break_at: None,
                missing_ordinals: vec![],
                total_records: 1,
            },
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: TxRunData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.execution_id, "exec-001");
        assert_eq!(back.phase, TxPhaseState::Completed);
        assert_eq!(back.records.len(), 1);
        assert!(back.chain_verification.chain_intact);
    }

    #[test]
    fn tx_rollback_data_serde() {
        let data = TxRollbackData {
            execution_id: "exec-002".to_string(),
            plan_id: "plan-002".to_string(),
            phase: TxPhaseState::Compensating,
            compensated_steps: vec!["s1".to_string(), "s2".to_string()],
            failed_compensations: vec![],
            total_compensated: 2,
            total_failed: 0,
            chain_verification: TxChainVerificationData {
                chain_intact: true,
                first_break_at: None,
                missing_ordinals: vec![],
                total_records: 4,
            },
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: TxRollbackData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.compensated_steps.len(), 2);
        assert_eq!(back.total_compensated, 2);
    }

    #[test]
    fn tx_show_data_serde() {
        let data = TxShowData {
            execution_id: "exec-003".to_string(),
            plan_id: "plan-003".to_string(),
            plan_hash: 0xcafe,
            phase: TxPhaseState::Completed,
            classification: TxBundleClassification::TeamReview,
            step_count: 3,
            record_count: 3,
            high_risk_count: 1,
            critical_risk_count: 0,
            overall_risk: TxStepRisk::High,
            chain_intact: true,
            timeline: vec![TxTimelineEntryData {
                timestamp_ms: 1700000000000,
                phase: "commit".to_string(),
                step_id: "s1".to_string(),
                kind: "step_committed".to_string(),
                reason_code: "ok".to_string(),
                summary: "Step s1 committed".to_string(),
                agent_id: "agent-a".to_string(),
                ordinal: Some(0),
                record_hash: "h123".to_string(),
            }],
            resume: None,
            records: vec![],
            redacted_field_count: 0,
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: TxShowData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.execution_id, "exec-003");
        assert_eq!(back.classification, TxBundleClassification::TeamReview);
        assert_eq!(back.timeline.len(), 1);
    }

    #[test]
    fn tx_show_data_in_robot_envelope() {
        let data = TxShowData {
            execution_id: "exec-env".to_string(),
            plan_id: "plan-env".to_string(),
            plan_hash: 42,
            phase: TxPhaseState::Completed,
            classification: TxBundleClassification::Internal,
            step_count: 1,
            record_count: 1,
            high_risk_count: 0,
            critical_risk_count: 0,
            overall_risk: TxStepRisk::Low,
            chain_intact: true,
            timeline: vec![],
            resume: None,
            records: vec![],
            redacted_field_count: 0,
        };
        let resp = RobotResponse::success(data, 3);
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"ok\":true"));
        assert!(json.contains("exec-env"));
        let back: RobotResponse<TxShowData> = serde_json::from_str(&json).unwrap();
        assert!(back.ok);
        assert_eq!(back.data.unwrap().execution_id, "exec-env");
    }

    #[test]
    fn tx_chain_verification_omits_empty_fields() {
        let cv = TxChainVerificationData {
            chain_intact: true,
            first_break_at: None,
            missing_ordinals: vec![],
            total_records: 10,
        };
        let json = serde_json::to_string(&cv).unwrap();
        assert!(!json.contains("first_break_at"));
        assert!(!json.contains("missing_ordinals"));
    }

    #[test]
    fn tx_resume_data_serde() {
        let data = TxResumeData {
            execution_id: "exec-resume".to_string(),
            plan_id: "plan-resume".to_string(),
            interrupted_phase: TxPhaseState::Committing,
            completed_steps: vec!["s1".to_string()],
            failed_steps: vec!["s2".to_string()],
            remaining_steps: vec!["s3".to_string()],
            compensated_steps: vec![],
            chain_intact: true,
            last_hash: "h456".to_string(),
            recommendation: TxResumeRecommendation::ContinueFromCheckpoint,
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: TxResumeData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.interrupted_phase, TxPhaseState::Committing);
        assert_eq!(
            back.recommendation,
            TxResumeRecommendation::ContinueFromCheckpoint
        );
    }

    #[test]
    fn tx_bundle_classification_serde() {
        for cls in [
            TxBundleClassification::Internal,
            TxBundleClassification::TeamReview,
            TxBundleClassification::ExternalAudit,
        ] {
            let json = serde_json::to_string(&cls).unwrap();
            let back: TxBundleClassification = serde_json::from_str(&json).unwrap();
            assert_eq!(back, cls);
        }
    }

    // ================================================================
    // Search Metrics & Reindex types
    // ================================================================

    #[test]
    fn search_metrics_serde_roundtrip() {
        let metrics = SearchMetricsData {
            requested_mode: "hybrid".to_string(),
            effective_mode: "hybrid".to_string(),
            fallback_reason: None,
            rrf_k: 60,
            lexical_weight: 0.4,
            semantic_weight: 0.6,
            fusion_backend: "frankensearch_rrf".to_string(),
            lexical_candidates: 25,
            semantic_candidates: 30,
            semantic_cache_hit: false,
            semantic_latency_ms: 143,
            semantic_rows_scanned: 500,
            semantic_budget_state: "nominal".to_string(),
            semantic_backoff_until_ms: None,
        };
        let json = serde_json::to_string(&metrics).unwrap();
        let back: SearchMetricsData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.requested_mode, "hybrid");
        assert_eq!(back.rrf_k, 60);
        assert_eq!(back.semantic_candidates, 30);
        assert!(!json.contains("fallback_reason"));
        assert!(!json.contains("semantic_backoff_until_ms"));
    }

    #[test]
    fn search_metrics_with_fallback() {
        let metrics = SearchMetricsData {
            requested_mode: "semantic".to_string(),
            effective_mode: "lexical".to_string(),
            fallback_reason: Some("embedder unavailable".to_string()),
            rrf_k: 60,
            lexical_weight: 1.0,
            semantic_weight: 0.0,
            fusion_backend: "lexical_only".to_string(),
            lexical_candidates: 10,
            semantic_candidates: 0,
            semantic_cache_hit: false,
            semantic_latency_ms: 0,
            semantic_rows_scanned: 0,
            semantic_budget_state: "degraded".to_string(),
            semantic_backoff_until_ms: Some(1700000060000),
        };
        let json = serde_json::to_string(&metrics).unwrap();
        assert!(json.contains("fallback_reason"));
        assert!(json.contains("embedder unavailable"));
        let back: SearchMetricsData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.effective_mode, "lexical");
        assert!(back.fallback_reason.is_some());
    }

    #[test]
    fn search_metrics_in_robot_envelope() {
        let metrics = SearchMetricsData {
            requested_mode: "hybrid".to_string(),
            effective_mode: "hybrid".to_string(),
            fallback_reason: None,
            rrf_k: 60,
            lexical_weight: 0.5,
            semantic_weight: 0.5,
            fusion_backend: "rrf".to_string(),
            lexical_candidates: 5,
            semantic_candidates: 5,
            semantic_cache_hit: true,
            semantic_latency_ms: 12,
            semantic_rows_scanned: 100,
            semantic_budget_state: "nominal".to_string(),
            semantic_backoff_until_ms: None,
        };
        let resp = RobotResponse::success(metrics, 15);
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"ok\":true"));
        assert!(json.contains("\"semantic_cache_hit\":true"));
    }

    #[test]
    fn search_index_reindex_serde_roundtrip() {
        let data = SearchIndexReindexData {
            batch_size: 100,
            pane_filter: Some(42),
            since_filter: None,
            until_filter: None,
            scanned_segments: 500,
            submitted_docs: 450,
            accepted_docs: 400,
            skipped_empty_docs: 20,
            skipped_duplicate_docs: 15,
            skipped_cass_docs: 5,
            skipped_resize_pause_docs: 0,
            deferred_rate_limited_docs: 10,
            flushed_docs: 400,
            expired_docs: 3,
            evicted_docs: 1,
            pane_metadata_docs: 42,
            flush_operations: 4,
            final_document_count: 396,
            final_index_size_bytes: 1024000,
            source_counts: BTreeMap::from([
                ("pane_output".to_string(), 350),
                ("pane_metadata".to_string(), 46),
            ]),
        };
        let json = serde_json::to_string(&data).unwrap();
        let back: SearchIndexReindexData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.batch_size, 100);
        assert_eq!(back.pane_filter, Some(42));
        assert_eq!(back.accepted_docs, 400);
        assert_eq!(back.final_document_count, 396);
        assert_eq!(back.source_counts.len(), 2);
    }

    #[test]
    fn search_index_reindex_omits_none_filters() {
        let data = SearchIndexReindexData {
            batch_size: 50,
            pane_filter: None,
            since_filter: None,
            until_filter: None,
            scanned_segments: 0,
            submitted_docs: 0,
            accepted_docs: 0,
            skipped_empty_docs: 0,
            skipped_duplicate_docs: 0,
            skipped_cass_docs: 0,
            skipped_resize_pause_docs: 0,
            deferred_rate_limited_docs: 0,
            flushed_docs: 0,
            expired_docs: 0,
            evicted_docs: 0,
            pane_metadata_docs: 0,
            flush_operations: 0,
            final_document_count: 0,
            final_index_size_bytes: 0,
            source_counts: BTreeMap::new(),
        };
        let json = serde_json::to_string(&data).unwrap();
        assert!(!json.contains("pane_filter"));
        assert!(!json.contains("since_filter"));
        assert!(!json.contains("until_filter"));
    }

    // ================================================================
    // Workflow Step Log & Action Plan types
    // ================================================================

    #[test]
    fn workflow_step_log_serde_roundtrip() {
        let log = WorkflowStepLog {
            step_index: 0,
            step_name: "send_text".to_string(),
            result_type: "success".to_string(),
            step_id: Some("step-001".to_string()),
            step_kind: Some("send_text".to_string()),
            result_data: Some(serde_json::json!({"sent": true})),
            policy_summary: None,
            verification_refs: None,
            error_code: None,
            started_at: 1700000000000,
            completed_at: Some(1700000000100),
            duration_ms: Some(100),
        };
        let json = serde_json::to_string(&log).unwrap();
        let back: WorkflowStepLog = serde_json::from_str(&json).unwrap();
        assert_eq!(back.step_index, 0);
        assert_eq!(back.step_name, "send_text");
        assert_eq!(back.duration_ms, Some(100));
        // None fields omitted
        assert!(!json.contains("policy_summary"));
        assert!(!json.contains("error_code"));
    }

    #[test]
    fn workflow_action_plan_serde() {
        let plan = WorkflowActionPlan {
            plan_id: "wf-plan-001".to_string(),
            plan_hash: "abc123".to_string(),
            plan: Some(serde_json::json!({"steps": []})),
            created_at: Some(1700000000000),
        };
        let json = serde_json::to_string(&plan).unwrap();
        let back: WorkflowActionPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(back.plan_id, "wf-plan-001");
        assert!(back.plan.is_some());
    }

    #[test]
    fn workflow_status_detail_serde() {
        let detail = WorkflowStatusDetailData {
            execution_id: "exec-wf-1".to_string(),
            workflow_name: "deploy".to_string(),
            pane_id: Some(42),
            trigger_event_id: Some(100),
            status: "running".to_string(),
            step_name: Some("wait_for_prompt".to_string()),
            elapsed_ms: Some(5000),
            last_step_result: Some("success".to_string()),
            current_step: Some(2),
            total_steps: Some(5),
            wait_condition: None,
            context: None,
            result: None,
            error: None,
            started_at: Some(1700000000000),
            updated_at: Some(1700000005000),
            completed_at: None,
            step_logs: Some(vec![WorkflowStepLog {
                step_index: 0,
                step_name: "init".to_string(),
                result_type: "success".to_string(),
                step_id: None,
                step_kind: None,
                result_data: None,
                policy_summary: None,
                verification_refs: None,
                error_code: None,
                started_at: 1700000000000,
                completed_at: Some(1700000000050),
                duration_ms: Some(50),
            }]),
            action_plan: None,
        };
        let json = serde_json::to_string(&detail).unwrap();
        let back: WorkflowStatusDetailData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.execution_id, "exec-wf-1");
        assert_eq!(back.current_step, Some(2));
        assert_eq!(back.step_logs.as_ref().unwrap().len(), 1);
        // None fields omitted
        assert!(!json.contains("wait_condition"));
        assert!(!json.contains("\"error\""));
    }

    #[test]
    fn workflow_status_detail_in_envelope() {
        let detail = WorkflowStatusDetailData {
            execution_id: "exec-env".to_string(),
            workflow_name: "test-wf".to_string(),
            pane_id: None,
            trigger_event_id: None,
            status: "completed".to_string(),
            step_name: None,
            elapsed_ms: Some(200),
            last_step_result: None,
            current_step: None,
            total_steps: None,
            wait_condition: None,
            context: None,
            result: Some(serde_json::json!({"ok": true})),
            error: None,
            started_at: None,
            updated_at: None,
            completed_at: Some(1700000000200),
            step_logs: None,
            action_plan: None,
        };
        let resp = RobotResponse::success(detail, 200);
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"ok\":true"));
        let back: RobotResponse<WorkflowStatusDetailData> = serde_json::from_str(&json).unwrap();
        assert!(back.ok);
        assert_eq!(back.data.unwrap().status, "completed");
    }

    // -- HealthDiagnosticsData -----------------------------------------------

    fn make_test_health_snapshot() -> crate::crash::HealthSnapshot {
        crate::crash::HealthSnapshot {
            timestamp: 1700000000000,
            observed_panes: 42,
            capture_queue_depth: 3,
            write_queue_depth: 1,
            last_seq_by_pane: vec![(0, 100), (1, 200)],
            warnings: vec![],
            ingest_lag_avg_ms: 12.5,
            ingest_lag_max_ms: 50,
            db_writable: true,
            db_last_write_at: Some(1700000000000),
            pane_priority_overrides: vec![],
            scheduler: None,
            backpressure_tier: Some("Green".to_string()),
            last_activity_by_pane: vec![],
            restart_count: 0,
            last_crash_at: None,
            consecutive_crashes: 0,
            current_backoff_ms: 0,
            in_crash_loop: false,
            fleet_pressure_tier: Some("Normal".to_string()),
            fleet_scrollback_telemetry: None,
            swarm_capacity: None,
            leak_risk_inventory: Default::default(),
            governor_advisories: Vec::new(),
        }
    }

    #[test]
    fn health_diagnostics_green_state() {
        let snap = make_test_health_snapshot();
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "green");
        assert!(data.summary.contains("Healthy"));
        assert_eq!(data.observed_panes, 42);
        assert_eq!(data.capture_queue_depth, 3);
        assert!(data.db_writable);
        assert!(!data.in_crash_loop);
        assert_eq!(data.guidance.len(), 1);
        assert_eq!(data.guidance[0].code, "nominal");
    }

    #[test]
    fn health_diagnostics_crash_loop_is_black() {
        let mut snap = make_test_health_snapshot();
        snap.in_crash_loop = true;
        snap.consecutive_crashes = 5;
        snap.current_backoff_ms = 30000;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "black");
        assert!(data.summary.contains("Crash loop"));
        let crash_guide = data.guidance.iter().find(|g| g.code == "crash_loop");
        assert!(crash_guide.is_some());
        assert_eq!(crash_guide.unwrap().severity, "critical");
    }

    #[test]
    fn health_diagnostics_db_not_writable_is_black() {
        let mut snap = make_test_health_snapshot();
        snap.db_writable = false;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "black");
        assert!(data.summary.contains("Database is not writable"));
        let db_guide = data.guidance.iter().find(|g| g.code == "db_not_writable");
        assert!(db_guide.is_some());
    }

    #[test]
    fn health_diagnostics_backpressure_red_is_red() {
        let mut snap = make_test_health_snapshot();
        snap.backpressure_tier = Some("Red".to_string());
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "red");
        assert!(data.summary.contains("backpressure Red"));
        let bp_guide = data.guidance.iter().find(|g| g.code == "backpressure_high");
        assert!(bp_guide.is_some());
    }

    #[test]
    fn health_diagnostics_backpressure_black_is_red() {
        let mut snap = make_test_health_snapshot();
        snap.backpressure_tier = Some("Black".to_string());
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "red");
    }

    #[test]
    fn health_diagnostics_fleet_critical_is_red() {
        let mut snap = make_test_health_snapshot();
        snap.fleet_pressure_tier = Some("Critical".to_string());
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "red");
        assert!(data.summary.contains("fleet pressure Critical"));
    }

    #[test]
    fn health_diagnostics_fleet_emergency_is_red() {
        let mut snap = make_test_health_snapshot();
        snap.fleet_pressure_tier = Some("Emergency".to_string());
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "red");
    }

    #[test]
    fn health_diagnostics_consecutive_crashes_is_red() {
        let mut snap = make_test_health_snapshot();
        snap.consecutive_crashes = 3;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "red");
        assert!(data.summary.contains("3 consecutive crashes"));
    }

    #[test]
    fn health_diagnostics_warnings_is_yellow() {
        let mut snap = make_test_health_snapshot();
        snap.warnings = vec!["something weird".to_string()];
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "yellow");
        assert!(data.summary.contains("1 warnings"));
    }

    #[test]
    fn health_diagnostics_backpressure_yellow_is_yellow() {
        let mut snap = make_test_health_snapshot();
        snap.backpressure_tier = Some("Yellow".to_string());
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "yellow");
    }

    #[test]
    fn health_diagnostics_fleet_elevated_is_yellow() {
        let mut snap = make_test_health_snapshot();
        snap.fleet_pressure_tier = Some("Elevated".to_string());
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "yellow");
    }

    #[test]
    fn health_diagnostics_high_ingest_lag_is_yellow() {
        let mut snap = make_test_health_snapshot();
        snap.ingest_lag_max_ms = 1500;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "yellow");
    }

    #[test]
    fn health_diagnostics_very_high_ingest_lag_guidance() {
        let mut snap = make_test_health_snapshot();
        snap.ingest_lag_max_ms = 6000;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        let lag_guide = data.guidance.iter().find(|g| g.code == "ingest_lag_high");
        assert!(lag_guide.is_some());
        assert!(lag_guide.unwrap().message.contains("6000ms"));
    }

    #[test]
    fn health_diagnostics_lock_contention_guidance() {
        let mut snap = make_test_health_snapshot();
        snap.leak_risk_inventory.storage_lock_contention_events = 200;
        snap.leak_risk_inventory.storage_lock_wait_max_ms = 50.0;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        let lock_guide = data.guidance.iter().find(|g| g.code == "lock_contention");
        assert!(lock_guide.is_some());
        assert!(lock_guide.unwrap().message.contains("200 events"));
    }

    #[test]
    fn health_diagnostics_serde_roundtrip() {
        let snap = make_test_health_snapshot();
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        let json = serde_json::to_string(&data).unwrap();
        let back: HealthDiagnosticsData = serde_json::from_str(&json).unwrap();
        assert_eq!(back.health_level, data.health_level);
        assert_eq!(back.observed_panes, data.observed_panes);
        assert_eq!(
            back.leak_risk.tracked_pane_entries,
            data.leak_risk.tracked_pane_entries
        );
        assert_eq!(back.guidance.len(), data.guidance.len());
    }

    #[test]
    fn health_diagnostics_envelope_roundtrip() {
        let snap = make_test_health_snapshot();
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        let resp = RobotResponse::success(data, 5);
        let json = serde_json::to_string(&resp).unwrap();
        let back: RobotResponse<HealthDiagnosticsData> = serde_json::from_str(&json).unwrap();
        assert!(back.ok);
        let inner = back.data.unwrap();
        assert_eq!(inner.health_level, "green");
        assert_eq!(inner.observed_panes, 42);
    }

    #[test]
    fn health_diagnostics_leak_risk_fields() {
        let mut snap = make_test_health_snapshot();
        snap.leak_risk_inventory.tracked_pane_entries = 10;
        snap.leak_risk_inventory.pane_arena_count = 8;
        snap.leak_risk_inventory.pane_arena_tracked_bytes = 1024 * 1024;
        snap.leak_risk_inventory.pane_arena_peak_tracked_bytes = 2 * 1024 * 1024;
        snap.leak_risk_inventory.storage_lock_contention_events = 5;
        snap.leak_risk_inventory.storage_lock_wait_max_ms = 10.5;
        snap.leak_risk_inventory.storage_lock_hold_max_ms = 3.2;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.leak_risk.tracked_pane_entries, 10);
        assert_eq!(data.leak_risk.pane_arena_count, 8);
        assert_eq!(data.leak_risk.pane_arena_tracked_bytes, 1024 * 1024);
        assert_eq!(data.leak_risk.pane_arena_peak_bytes, 2 * 1024 * 1024);
        assert_eq!(data.leak_risk.storage_lock_contention_events, 5);
        assert!(!data.leak_risk.watchdog_unhealthy);
        assert_eq!(
            data.leak_risk.unhealthy_components,
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn health_diagnostics_multiple_red_signals() {
        let mut snap = make_test_health_snapshot();
        snap.backpressure_tier = Some("Red".to_string());
        snap.fleet_pressure_tier = Some("Emergency".to_string());
        snap.consecutive_crashes = 4;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.health_level, "red");
        // Summary should contain multiple degradation signals
        assert!(data.summary.contains("backpressure Red"));
        assert!(data.summary.contains("fleet pressure Emergency"));
        assert!(data.summary.contains("4 consecutive crashes"));
        // Should have guidance for both backpressure and fleet pressure
        assert!(data.guidance.iter().any(|g| g.code == "backpressure_high"));
        assert!(
            data.guidance
                .iter()
                .any(|g| g.code == "fleet_pressure_high")
        );
    }

    #[test]
    fn health_diagnostics_black_takes_priority_over_red() {
        let mut snap = make_test_health_snapshot();
        snap.in_crash_loop = true;
        snap.backpressure_tier = Some("Red".to_string());
        snap.consecutive_crashes = 5;
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        // Black trumps red
        assert_eq!(data.health_level, "black");
    }

    #[test]
    fn health_diagnostics_timestamp_preserved() {
        let snap = make_test_health_snapshot();
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.snapshot_at, 1700000000000);
    }

    #[test]
    fn health_diagnostics_backpressure_and_fleet_preserved() {
        let mut snap = make_test_health_snapshot();
        snap.backpressure_tier = Some("Yellow".to_string());
        snap.fleet_pressure_tier = Some("Elevated".to_string());
        snap.fleet_scrollback_telemetry = Some(crate::crash::FleetScrollbackTelemetrySnapshot {
            observed_panes: 42,
            sampled_panes: 42,
            observed_pane_ids: (1..=42).collect(),
            sampled_pane_ids: (1..=42).collect(),
            telemetry_blind: false,
            telemetry_partial: false,
            tiering_enabled_panes: 42,
            configured_hot_lines_min: Some(1_000),
            configured_hot_lines_max: Some(1_000),
            warm_spill_lines_total: 12,
            warm_spill_bytes_total: 1_024,
        });
        let data = HealthDiagnosticsData::from_health_snapshot(&snap);
        assert_eq!(data.backpressure_tier.as_deref(), Some("Yellow"));
        assert_eq!(data.fleet_pressure_tier.as_deref(), Some("Elevated"));
        assert_eq!(
            data.fleet_scrollback_telemetry,
            snap.fleet_scrollback_telemetry
        );
    }
}
