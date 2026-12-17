//! Wire-compatible `ft robot` response envelopes and payload contracts.
//!
//! Field ordering, optional-field omission, and `schema_version = 1` match
//! `frankenterm_core::robot_types::RobotResponse<T>` and
//! `docs/json-schema/wa-robot-*.json` byte for byte.

use serde::de::Error as _;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Current robot response envelope schema version (`wa-robot-envelope.json`).
pub const ROBOT_ENVELOPE_SCHEMA_VERSION: u32 = 1;

/// Canonical version string reported by `frankenterm-robot-contracts` envelopes.
pub const CONTRACT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Well-known machine-readable error codes matching `wa-robot-envelope.json`.
pub mod error_codes {
    pub const INVALID_ARGS: &str = "robot.invalid_args";
    pub const PANE_NOT_FOUND: &str = "robot.pane_not_found";
    pub const POLICY_DENIED: &str = "robot.policy_denied";
    pub const REQUIRE_APPROVAL: &str = "robot.require_approval";
    pub const STORAGE_ERROR: &str = "robot.storage_error";
    pub const FTS_QUERY_ERROR: &str = "robot.fts_query_error";
    pub const WAIT_TIMEOUT: &str = "robot.timeout";
}

/// Canonical `ft robot` JSON envelope matching `wa-robot-envelope.json` and
/// `frankenterm_core::robot_types::RobotResponse<T>` byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RobotResponseEnvelope<T> {
    pub ok: bool,
    pub data: Option<T>,
    pub error_data: Option<serde_json::Value>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub hint: Option<String>,
    pub elapsed_ms: u64,
    pub version: String,
    pub now: u64,
    pub schema_version: u32,
}

impl<T> RobotResponseEnvelope<T> {
    /// Construct a deterministic success envelope stamped with caller-supplied clock `now`.
    #[must_use]
    pub fn ok(data: T, elapsed_ms: u64, now: u64, version: impl Into<String>) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error_data: None,
            error: None,
            error_code: None,
            hint: None,
            elapsed_ms,
            version: version.into(),
            now,
            schema_version: ROBOT_ENVELOPE_SCHEMA_VERSION,
        }
    }

    /// Construct a deterministic error envelope stamped with caller-supplied clock `now`.
    #[must_use]
    pub fn err(
        error_code: impl Into<String>,
        error: impl Into<String>,
        hint: Option<String>,
        error_data: Option<serde_json::Value>,
        elapsed_ms: u64,
        now: u64,
        version: impl Into<String>,
    ) -> Self {
        Self {
            ok: false,
            data: None,
            error_data,
            error: Some(error.into()),
            error_code: Some(error_code.into()),
            hint,
            elapsed_ms,
            version: version.into(),
            now,
            schema_version: ROBOT_ENVELOPE_SCHEMA_VERSION,
        }
    }
}

impl<T> Serialize for RobotResponseEnvelope<T>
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

const fn default_schema_version() -> u32 {
    ROBOT_ENVELOPE_SCHEMA_VERSION
}

impl<'de, T> Deserialize<'de> for RobotResponseEnvelope<T>
where
    T: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WireEnvelope {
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
            #[serde(default = "default_schema_version")]
            schema_version: u32,
        }

        let wire = WireEnvelope::deserialize(deserializer)?;
        let (data, error_data) = if wire.ok {
            let parsed = match wire.data {
                Some(v) => Some(T::deserialize(v).map_err(D::Error::custom)?),
                None => None,
            };
            (parsed, None)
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

/// Payload for `ft robot state` (`wa-robot-state.json` `$defs/pane_state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneStateData {
    pub pane_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_uuid: Option<String>,
    pub tab_id: u64,
    pub window_id: u64,
    pub domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub observed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ignore_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<u64>,
}

/// Payload for `ft robot get-text` (`wa-robot-get-text.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetTextData {
    pub pane_id: u64,
    pub text: String,
    pub tail_lines: usize,
    pub escapes_included: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// Leak-free structured wait-evidence attachment (`wa-robot-wait-for.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitEvidence {
    pub disposition: String,
    pub authority: String,
    pub matched_ordinal: Option<u64>,
    pub visible_records_scanned: usize,
    pub hidden_records_excluded: usize,
    pub redaction_applied: bool,
}

/// Payload for `ft robot wait-for` (`wa-robot-wait-for.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitForData {
    pub pane_id: u64,
    pub pattern: String,
    pub matched: bool,
    pub elapsed_ms: u64,
    pub polls: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_regex: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<WaitEvidence>,
}

/// Embedded wait summary for `ft robot send --wait-for` (`wa-robot-send.json` `$defs/wait_for`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendWaitSummary {
    pub pane_id: u64,
    pub pattern: String,
    pub matched: bool,
    pub elapsed_ms: u64,
    pub polls: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_regex: Option<bool>,
}

/// Payload for `ft robot send` (`wa-robot-send.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendData {
    pub pane_id: u64,
    pub injection: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<SendWaitSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
}

/// Single hit for `ft robot search` (`wa-robot-search.json` `$defs/search_hit`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHitData {
    pub segment_id: u64,
    pub pane_id: u64,
    pub seq: u64,
    pub captured_at: u64,
    pub score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Payload for `ft robot search` (`wa-robot-search.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchData {
    pub query: String,
    pub results: Vec<SearchHitData>,
    pub total_hits: usize,
    pub limit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_filter: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}
