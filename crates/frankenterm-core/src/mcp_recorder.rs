//! MCP tool handler for policy-gated live flight-recorder queries (`wa.recorder_query`).
//!
//! Routes MCP recorder reads through the single authoritative
//! [`crate::recorder_query::AuthorizedRecorderService`] policy boundary backed
//! by the workspace's selected storage reader (`AppendLogEventReader` or
//! `RusqliteEventReader`) and durable policy/audit store under `.ft/recorder-policy/`.
//! Bulk recorder export is intentionally not exposed over MCP.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::mcp_error::{
    MCP_ERR_CONFIG, MCP_ERR_INTERNAL, MCP_ERR_INVALID_ARGS, MCP_ERR_NOT_IMPLEMENTED,
    MCP_ERR_POLICY, MCP_ERR_STORAGE,
};
use crate::mcp_framework::{
    FrameworkContent as Content, FrameworkMcpContext as McpContext,
    FrameworkMcpResult as McpResult, FrameworkTool as Tool, FrameworkToolHandler as ToolHandler,
};
use crate::policy::ActorKind;
use crate::recorder_audit::{AccessTier, ActorIdentity};
use crate::recorder_query::{
    AuthorizedRecorderConfig, AuthorizedRecorderService, PrincipalScope, QueryError,
    RecorderQueryRequest, RecorderQueryResponse, TimeRange,
};
use crate::recorder_retention::SensitivityTier;

use super::{McpEnvelope, elapsed_ms, envelope_to_content, now_ms};

/// Input parameters for `wa.recorder_query`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RecorderQueryParams {
    /// Requesting principal identifier (defaults to `"mcp.client"`).
    #[serde(default)]
    pub principal: Option<String>,
    /// Allowed pane IDs enforced for this principal (`None` = unrestricted).
    #[serde(default)]
    pub allowed_pane_ids: Option<Vec<u64>>,
    /// When true, restricts the principal to metadata-only (`A0`) unless
    /// `allow_elevation` is explicitly enabled and an active grant exists.
    #[serde(default)]
    pub metadata_only: bool,
    /// Explicit base tier cap (`a0`, `a1`, `a2`, `a3`, `a4`).
    #[serde(default)]
    pub base_tier: Option<String>,
    /// Whether persisted elevation grants may elevate this principal (default: true,
    /// or false when `metadata_only` is true and this field is omitted).
    #[serde(default)]
    pub allow_elevation: Option<bool>,
    /// Filter by pane IDs.
    #[serde(default)]
    pub pane_ids: Vec<u64>,
    /// Inclusive start timestamp filter (ms since epoch).
    #[serde(default)]
    pub start_ms: Option<u64>,
    /// Inclusive end timestamp filter (ms since epoch).
    #[serde(default)]
    pub end_ms: Option<u64>,
    /// Free-text search pattern (requires A2).
    #[serde(default)]
    pub text_pattern: Option<String>,
    /// Maximum number of events to return (default: 100, capped at 1000).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Pagination offset (default: 0).
    #[serde(default)]
    pub offset: usize,
    /// Whether to include event text (default: true, or false when `metadata_only` is true and omitted).
    #[serde(default)]
    pub include_text: Option<bool>,
    /// Maximum sensitivity tier filter (`t1`, `t2`, `t3`).
    #[serde(default)]
    pub max_sensitivity: Option<String>,
    /// Explicit evaluation timestamp in ms since epoch (defaults to current clock).
    #[serde(default)]
    pub now_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct McpRecorderQueryData {
    backend: String,
    principal: String,
    surface: String,
    response: RecorderQueryResponse,
}

fn parse_access_tier(raw: &str) -> Option<AccessTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "a0" | "a0_public_metadata" | "metadata" => Some(AccessTier::A0PublicMetadata),
        "a1" | "a1_redacted_query" | "redacted" => Some(AccessTier::A1RedactedQuery),
        "a2" | "a2_full_query" | "full" => Some(AccessTier::A2FullQuery),
        "a3" | "a3_privileged_raw" | "raw" => Some(AccessTier::A3PrivilegedRaw),
        "a4" | "a4_admin" | "admin" => Some(AccessTier::A4Admin),
        _ => None,
    }
}

fn parse_sensitivity(raw: &str) -> Option<SensitivityTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "t1" | "t1_standard" | "standard" => Some(SensitivityTier::T1Standard),
        "t2" | "t2_sensitive" | "sensitive" => Some(SensitivityTier::T2Sensitive),
        "t3" | "t3_restricted" | "restricted" => Some(SensitivityTier::T3Restricted),
        _ => None,
    }
}

fn map_query_error_to_mcp(err: &QueryError) -> (&'static str, String, Option<String>) {
    let code = match err {
        QueryError::AccessDenied { .. }
        | QueryError::ElevationRequired { .. }
        | QueryError::ScopeDenied { .. }
        | QueryError::PolicyUnavailable(_) => MCP_ERR_POLICY,
        QueryError::StorageDisabled(_) => MCP_ERR_CONFIG,
        QueryError::ReaderFailed(_) => MCP_ERR_STORAGE,
        QueryError::ExportSurfaceDisabled { .. } => MCP_ERR_NOT_IMPLEMENTED,
        QueryError::InvalidRequest(_) => MCP_ERR_INVALID_ARGS,
        QueryError::Internal(_) => MCP_ERR_INTERNAL,
    };
    let message = format!("{}: {}", err.error_code(), err.content_free_message());
    let hint = match err {
        QueryError::ElevationRequired { .. } => {
            Some("Grant a time-bounded elevation via `ft record grant` and retry.".to_string())
        }
        QueryError::ScopeDenied { .. } => {
            Some("Request only panes within the principal's allowed_pane_ids scope.".to_string())
        }
        QueryError::StorageDisabled(_) => Some(
            "Configure a supported recorder backend (append_log or rusqlite) and enable storage."
                .to_string(),
        ),
        QueryError::PolicyUnavailable(_) => {
            Some("Verify .ft/recorder-policy grants.json and audit.jsonl health.".to_string())
        }
        QueryError::ReaderFailed(_) => {
            Some("Verify the selected recorder store exists and is readable.".to_string())
        }
        _ => None,
    };
    (code, message, hint)
}

/// MCP handler for `wa.recorder_query`.
pub(super) struct WaRecorderQueryTool {
    config: Arc<Config>,
    db_path: Arc<PathBuf>,
}

impl WaRecorderQueryTool {
    #[must_use]
    pub(super) fn new(config: Arc<Config>, db_path: Arc<PathBuf>) -> Self {
        Self { config, db_path }
    }
}

impl ToolHandler for WaRecorderQueryTool {
    fn definition(&self) -> Tool {
        Tool {
            name: "wa.recorder_query".to_string(),
            description: Some(
                "Query the workspace flight recorder through the authoritative authorization, pane-scope, redaction, and durable hash-chained audit boundary backed by the selected recorder storage reader."
                    .to_string(),
            ),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "principal": { "type": "string", "description": "Stable principal identifier recorded in audit and matched against elevation grants" },
                    "allowed_pane_ids": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "description": "Optional explicit pane-scope restriction for this principal" },
                    "metadata_only": { "type": "boolean", "default": false, "description": "Restrict principal to A0 metadata-only access" },
                    "base_tier": { "type": "string", "enum": ["a0", "a1", "a2", "a3", "a4"], "description": "Optional base tier cap for this principal" },
                    "allow_elevation": { "type": "boolean", "description": "Whether persisted elevation grants apply to this principal" },
                    "pane_ids": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "description": "Filter by pane IDs" },
                    "start_ms": { "type": "integer", "minimum": 0, "description": "Inclusive start timestamp (ms since epoch)" },
                    "end_ms": { "type": "integer", "minimum": 0, "description": "Inclusive end timestamp (ms since epoch)" },
                    "text_pattern": { "type": "string", "description": "Substring text search pattern (requires A2)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "include_text": { "type": "boolean", "description": "Whether to return event text (false for metadata-only queries)" },
                    "max_sensitivity": { "type": "string", "enum": ["t1", "t2", "t3"] },
                    "now_ms": { "type": "integer", "minimum": 0, "description": "Optional evaluation clock timestamp (ms since epoch)" }
                },
                "additionalProperties": false
            }),
            output_schema: None,
            icon: None,
            version: Some(crate::VERSION.to_string()),
            tags: vec![
                "wa".to_string(),
                "recorder".to_string(),
                "policy".to_string(),
            ],
            annotations: None,
        }
    }

    fn call(&self, _ctx: &McpContext, arguments: serde_json::Value) -> McpResult<Vec<Content>> {
        let start = Instant::now();
        let params: RecorderQueryParams = if arguments.is_null() {
            RecorderQueryParams::default()
        } else {
            match serde_json::from_value(arguments) {
                Ok(p) => p,
                Err(_) => {
                    return envelope_to_content(McpEnvelope::<()>::error(
                        MCP_ERR_INVALID_ARGS,
                        "Invalid arguments for wa.recorder_query",
                        Some("Provide valid recorder query fields with no unknown keys.".into()),
                        elapsed_ms(start),
                    ));
                }
            }
        };

        let base_tier = if let Some(ref tier_raw) = params.base_tier {
            match parse_access_tier(tier_raw) {
                Some(tier) => Some(tier),
                None => {
                    return envelope_to_content(McpEnvelope::<()>::error(
                        MCP_ERR_INVALID_ARGS,
                        "Invalid base_tier value",
                        Some("Use one of: a0, a1, a2, a3, a4.".into()),
                        elapsed_ms(start),
                    ));
                }
            }
        } else if params.metadata_only {
            Some(AccessTier::A0PublicMetadata)
        } else {
            None
        };

        let max_sensitivity = if let Some(ref sens_raw) = params.max_sensitivity {
            match parse_sensitivity(sens_raw) {
                Some(s) => Some(s),
                None => {
                    return envelope_to_content(McpEnvelope::<()>::error(
                        MCP_ERR_INVALID_ARGS,
                        "Invalid max_sensitivity value",
                        Some("Use one of: t1, t2, t3.".into()),
                        elapsed_ms(start),
                    ));
                }
            }
        } else {
            None
        };

        let time_range = match (params.start_ms, params.end_ms) {
            (Some(start_ms), Some(end_ms)) => Some(TimeRange { start_ms, end_ms }),
            (Some(start_ms), None) => Some(TimeRange {
                start_ms,
                end_ms: u64::MAX,
            }),
            (None, Some(end_ms)) => Some(TimeRange {
                start_ms: 0,
                end_ms,
            }),
            (None, None) => None,
        };

        let principal_id = params
            .principal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mcp.client")
            .to_string();

        let allow_elevation = params.allow_elevation.unwrap_or(!params.metadata_only);
        let include_text = params.include_text.unwrap_or(!params.metadata_only);
        let limit = params.limit.unwrap_or(100).clamp(1, 1000);

        let mut principal = PrincipalScope::new(
            ActorIdentity::new(ActorKind::Mcp, principal_id.clone()),
            "mcp",
        )
        .with_allow_elevation(allow_elevation);
        if let Some(tier) = base_tier {
            principal = principal.with_base_tier(tier);
        }
        if let Some(allowed) = params.allowed_pane_ids {
            principal = principal.with_allowed_panes(allowed);
        }

        let ft_dir = self
            .db_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(".ft"));
        let mut svc_cfg =
            AuthorizedRecorderConfig::from_ft_dir(&ft_dir, self.config.storage.recorder_backend);
        svc_cfg
            .extra_redaction_patterns
            .clone_from(&self.config.safety.redaction.patterns);
        let service = AuthorizedRecorderService::new(svc_cfg);

        let request = RecorderQueryRequest {
            time_range,
            pane_ids: params.pane_ids,
            sources: Vec::new(),
            text_pattern: params.text_pattern,
            limit,
            offset: params.offset,
            include_text,
            min_sensitivity: None,
            max_sensitivity,
        };
        let eval_now_ms = params.now_ms.unwrap_or_else(now_ms);

        match service.query(&principal, &request, eval_now_ms) {
            Ok(response) => envelope_to_content(McpEnvelope::success(
                McpRecorderQueryData {
                    backend: self.config.storage.recorder_backend.to_string(),
                    principal: principal_id,
                    surface: "mcp".to_string(),
                    response,
                },
                elapsed_ms(start),
            )),
            Err(err) => {
                let (code, message, hint) = map_query_error_to_mcp(&err);
                envelope_to_content(McpEnvelope::<()>::error(
                    code,
                    message,
                    hint,
                    elapsed_ms(start),
                ))
            }
        }
    }
}
