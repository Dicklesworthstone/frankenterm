//! MCP server bridge/wiring for the legacy MCP module.
//!
//! This stays as a thin extraction-only layer to reduce `mcp.rs` size while
//! preserving behavior and registration order.

use super::mcp_middleware::McpOutputPolicy;
use super::mcp_tools::{
    MCP_AWAIT_EVENT_DELIVERY_FINALIZE_GRACE_SECS, MCP_AWAIT_EVENT_TIMEOUT_SECS_MAX,
};
use super::{
    Config, Result, WaAccountsByServiceTemplateResource, WaAccountsRefreshTool, WaAccountsResource,
    WaAccountsTool, WaAgentMailOutboxResource, WaAttentionCurrentResource,
    WaAttentionItemTemplateResource, WaAttentionTool, WaAttestationRetractionsResource,
    WaAwaitEventTool, WaCassSearchTool, WaCassStatusTool, WaCassViewTool, WaContextHorizonResource,
    WaDomTool, WaEventsAnnotateTool, WaEventsLabelTool, WaEventsResource, WaEventsTemplateResource,
    WaEventsTool, WaEventsTriageTool, WaEventsUnhandledTemplateResource, WaGetTextTool,
    WaHerdWaveResource, WaMissionAbortTool, WaMissionExplainTool,
    WaMissionObjectivePlanTemplateResource, WaMissionObjectivePlanTool, WaMissionPauseTool,
    WaMissionResumeTool, WaMissionStateTool, WaOperatingEnvelopeCurrentResource,
    WaOperatingEnvelopeRunTemplateResource, WaOperatingEnvelopeTool, WaPanesResource,
    WaProofHistoryReleaseBlockingResource, WaProofHistoryResource, WaProofHistoryTemplateResource,
    WaRecorderQueryTool, WaRehearsalScoreCurrentResource, WaRehearsalScoreSurfaceTemplateResource,
    WaRehearsalScoreTool, WaReleaseTool, WaRendererInputToPhotonResource,
    WaRendererSsimParityResource, WaReservationsByPaneTemplateResource, WaReservationsResource,
    WaReservationsTool, WaReserveTool, WaRulesByAgentTemplateResource, WaRulesListTool,
    WaRulesResource, WaRulesTestTool, WaSearchTool, WaSendTool, WaStateTool, WaSteerPlanTool,
    WaSwarmCapacityCurrentResource, WaSwarmCapacityRunTemplateResource, WaSwarmScentResource,
    WaTxPlanTool, WaTxRollbackTool, WaTxRunTool, WaTxShowTool, WaWaitForTool, WaWorkflowRunTool,
    WaWorkflowStatusTool, WaWorkflowsResource, build_mcp_shared_rate_limiter,
};
use crate::mcp_framework::{
    FrameworkDeliveryServer as Server, FrameworkProtocolPolicy,
    FrameworkResponseDeliveryCoordinator, framework_server_builder, run_framework_stdio_server,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// FastMCP's per-request budget must exceed the longest advertised
/// `wa.await_event` poll (300s) and leave bounded time for final formatting and
/// response delivery. The default 30s budget would violate the public schema.
const MCP_FULL_SERVER_REQUEST_TIMEOUT_SECS: u64 =
    MCP_AWAIT_EVENT_TIMEOUT_SECS_MAX + MCP_AWAIT_EVENT_DELIVERY_FINALIZE_GRACE_SECS;
const MCP_DEGRADED_SERVER_REQUEST_TIMEOUT_SECS: u64 = 30;

const fn mcp_server_request_timeout_secs(storage_backed: bool) -> u64 {
    if storage_backed {
        MCP_FULL_SERVER_REQUEST_TIMEOUT_SECS
    } else {
        MCP_DEGRADED_SERVER_REQUEST_TIMEOUT_SECS
    }
}

/// br-ft-p4y8d: tool names exposed by the degraded MCP server.
/// These are read-only diagnostics or use no storage at all. The
/// `wa.get_text` route is also exposed in degraded mode, but through
/// a no-db handler rather than the storage-backed audited handler.
/// This list is the authoritative degraded-mode tool catalog; the
/// regression tests below pin that no db-gated mutation surface leaks
/// into the degraded build.
pub const DEGRADED_MODE_BASE_TOOL_NAMES: &[&str] = &[
    "wa.state",
    "wa.wait_for",
    "wa.rules_list",
    "wa.rules_test",
    "wa.cass_search",
    "wa.cass_view",
    "wa.cass_status",
    "wa.tx_plan",
    "wa.tx_show",
    "wa.attention",
    "wa.rehearsal_score",
    "wa.mission_objective_plan",
    "wa.steer_plan",
    "wa.operating_envelope",
    "wa.mission_state",
    "wa.mission_explain",
    "wa.get_text",
];

/// br-ft-jb5l7: full-mode tool registrations that require a database
/// path and an AuditedToolHandler wrapper. The degraded server omits
/// these storage-backed registrations. `wa.get_text` is intentionally
/// listed here even though the degraded catalog still exposes the same
/// tool name, because the skipped registration is the audited/db-backed
/// handler and degraded mode replaces it with a no-db handler.
pub const DB_GATED_AUDITED_TOOL_NAMES: &[&str] = &[
    "wa.dom",
    "wa.get_text",
    "wa.search",
    "wa.events",
    "wa.await_event",
    "wa.events_annotate",
    "wa.events_triage",
    "wa.events_label",
    "wa.recorder_query",
    "wa.reservations",
    "wa.reserve",
    "wa.release",
    "wa.send",
    "wa.workflow_run",
    "wa.workflow_status",
    "wa.accounts",
    "wa.accounts_refresh",
    "wa.tx_run",
    "wa.tx_rollback",
    "wa.mission_pause",
    "wa.mission_resume",
    "wa.mission_abort",
];

/// br-ft-p4y8d: mutation-capable tools that REQUIRE storage +
/// AuditedToolHandler. Pre-fix these were registered unconditionally
/// in the base catalog with NO audit wrapper — a degraded (no-db)
/// bridge would advertise/execute them while the audit trail was
/// unavailable, violating the br-ft-647cj degraded-mode expectation.
/// Now gated to the `db_path = Some(_)` branch and wrapped in
/// AuditedToolHandler so every mutation call is audit-recorded.
pub const DB_GATED_MUTATING_TOOL_NAMES: &[&str] = &[
    "wa.tx_run",
    "wa.tx_rollback",
    "wa.mission_pause",
    "wa.mission_resume",
    "wa.mission_abort",
];

/// br-ft-jb5l7: storage-backed resource/template registrations added
/// only in full mode. Keep this manifest in lockstep with the resource
/// branch in `build_server_inner`; the skipped-entry counter derives
/// from this list plus [`DB_GATED_AUDITED_TOOL_NAMES`].
pub const DB_GATED_RESOURCE_URIS: &[&str] = &[
    "wa://events",
    "wa://events/{limit}",
    "wa://events/unhandled/{limit}",
    "wa://accounts",
    "wa://accounts/{service}",
    "wa://context/horizon",
    "wa://reservations",
    "wa://reservations/{pane_id}",
];

#[must_use]
pub fn mcp_bridge_degraded_mode_skipped_entries() -> u64 {
    (DB_GATED_AUDITED_TOOL_NAMES.len() + DB_GATED_RESOURCE_URIS.len()) as u64
}

/// br-ft-647cj: cumulative count of tool + resource registrations
/// skipped across all `build_server_with_db(_, None)` calls in
/// this process. Bumps by
/// [`mcp_bridge_degraded_mode_skipped_entries`] on every degraded-mode
/// startup.
///
/// Operators reading `mcp_bridge_tools_skipped_no_db_count()`
/// can detect that the running MCP server is in degraded mode
/// (db_path=None) without scraping `tracing::warn` output.
/// `0` means every build call had a `db_path` and the full
/// surface is registered; non-zero is the count of skipped
/// entries (in multiples of the current db-gated registration manifest).
///
/// Same defect family as ft-luav8 (MCP audit-failure counter)
/// and ft-8na0z (mcp_proxy tool-mount-failure counter): make
/// degraded-startup observable instead of implicit.
static MCP_BRIDGE_TOOLS_SKIPPED_NO_DB: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static TEST_DEGRADED_COUNTER: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Cumulative count of MCP tool + resource registrations skipped
/// because `build_server_with_db` was called with `db_path=None`.
/// See [`MCP_BRIDGE_TOOLS_SKIPPED_NO_DB`].
#[must_use]
pub fn mcp_bridge_tools_skipped_no_db_count() -> u64 {
    #[cfg(test)]
    if let Some(value) = TEST_DEGRADED_COUNTER.get() {
        return value;
    }
    MCP_BRIDGE_TOOLS_SKIPPED_NO_DB.load(Ordering::Relaxed)
}

/// Test helper: reset the counter so tests that exercise the
/// degraded-mode path can assert the post-increment value
/// without state leakage from sibling tests.
#[cfg(test)]
fn reset_mcp_bridge_tools_skipped_no_db_count_for_test() {
    assert!(
        TEST_DEGRADED_COUNTER.get().is_some(),
        "counter fixture required"
    );
    TEST_DEGRADED_COUNTER.set(Some(0));
}

fn record_mcp_bridge_degraded_startup() {
    #[cfg(test)]
    if let Some(value) = TEST_DEGRADED_COUNTER.get() {
        TEST_DEGRADED_COUNTER.set(Some(
            value.wrapping_add(mcp_bridge_degraded_mode_skipped_entries()),
        ));
        return;
    }
    MCP_BRIDGE_TOOLS_SKIPPED_NO_DB.fetch_add(
        mcp_bridge_degraded_mode_skipped_entries(),
        Ordering::Relaxed,
    );
}

/// Build the MCP server in degraded (no-database) mode.
///
/// br-ft-647cj: this is the EXPLICIT opt-in for the silent
/// degradation path that previously triggered when callers
/// passed `db_path=None` to [`build_server_with_db`]. Operators
/// who genuinely want a database-less server must now call this
/// function by name; the API can no longer be hit by accident.
///
/// Same base surface as [`build_server_with_db`] but with the
/// storage-backed audited tool/resource catalog stripped. Bumps
/// [`MCP_BRIDGE_TOOLS_SKIPPED_NO_DB`] by
/// [`mcp_bridge_degraded_mode_skipped_entries`] and emits a structured
/// `tracing::warn!` listing the absent registrations.
pub async fn build_server_degraded(cx: &crate::cx::Cx, config: &Config) -> Result<Server> {
    build_server_inner(cx, config, None, None).await
}

/// Build the MCP server with tools that have robot parity.
///
/// Defaults to the **degraded (no-db) mode** — historically the
/// only path `build_server` exercised. Callers wanting the full
/// surface should use [`build_server_with_db`] with an explicit
/// `Some(path)`.
pub async fn build_server(cx: &crate::cx::Cx, config: &Config) -> Result<Server> {
    build_server_degraded(cx, config).await
}

/// Build the MCP server with an explicit `db_path` for tools
/// that need storage access.
///
/// br-ft-647cj: passing `None` here used to silently degrade
/// the tool catalog with no telemetry. After this fix, `None`
/// is an **explicit error**: callers must either supply a real
/// path OR call [`build_server_degraded`] by name to acknowledge
/// the missing-storage shape. The silent-strip path no longer
/// exists in the public API.
pub async fn build_server_with_db(
    cx: &crate::cx::Cx,
    config: &Config,
    db_path: Option<PathBuf>,
) -> Result<Server> {
    if db_path.is_none() {
        let skipped_entries = mcp_bridge_degraded_mode_skipped_entries();
        return Err(crate::error::Error::RuntimeOperation {
            operation: "mcp_bridge.build_server_with_db",
            source: crate::error::RuntimeOperationSource::Backend(format!(
                "br-ft-647cj: build_server_with_db called with db_path=None, \
                 which used to silently strip {skipped_entries} \
                 tool + resource registrations from the server surface. The \
                 silent-degradation path was removed; if a database-less \
                 server is genuinely required, call build_server_degraded(config) \
                 by name to opt in to the stripped catalog (which still bumps \
                 MCP_BRIDGE_TOOLS_SKIPPED_NO_DB and warn-logs the absent tools)."
            )),
        });
    }
    build_server_inner(cx, config, db_path, None).await
}

/// Internal implementation shared by [`build_server_with_db`]
/// and [`build_server_degraded`].
///
/// Public API enforces the rule that `db_path=None` is only
/// reachable via the explicit `build_server_degraded` entry —
/// this private helper does NOT enforce that invariant
/// (callers above are responsible for gating).
/// The workspace whose git status and ready beads `wa.attention` reads on a
/// live run: the one this server resolves, and only when that workspace's
/// database is the one the server serves. A caller never chooses it.
fn mcp_attention_workspace_root(
    config: &Config,
    db_path: Option<&std::path::Path>,
) -> Option<Arc<PathBuf>> {
    let served = std::fs::canonicalize(db_path?).ok()?;
    let layout = config.workspace_layout(None).ok()?;
    let resolved = std::fs::canonicalize(&layout.db_path).ok()?;
    (resolved == served).then(|| Arc::new(layout.root))
}

async fn build_server_inner(
    cx: &crate::cx::Cx,
    config: &Config,
    db_path: Option<PathBuf>,
    patterns_root: Option<&std::path::Path>,
) -> Result<Server> {
    cx.checkpoint()
        .map_err(|_| crate::error::Error::RuntimeOperation {
            operation: "mcp_bridge.build_server",
            source: crate::error::RuntimeOperationSource::Backend(
                "MCP startup cancelled".to_string(),
            ),
        })?;
    let output = McpOutputPolicy::new(&config.safety.redaction)?;
    let filter = config.ingest.panes.clone();
    let config = Arc::new(config.clone());
    let shared_rate_limiter = build_mcp_shared_rate_limiter(config.as_ref());
    let request_timeout_secs = mcp_server_request_timeout_secs(db_path.is_some());
    let db_path = db_path.map(Arc::new);
    let response_delivery = Arc::new(FrameworkResponseDeliveryCoordinator::default());

    // Resource registration is explicitly legacy-only as well as dispatch:
    // dual-era registration rejects overlapping routes permitted by the
    // existing 2024 resource specificity rules.
    let mut builder = framework_server_builder("wezterm-automata", crate::VERSION)
        .middleware(response_delivery.middleware())
        // The split reader handles cancellation while legacy tools remain
        // serial. Modern concurrent tools need separate per-request slots.
        .protocol_policy(FrameworkProtocolPolicy::LegacyOnly)
        .map_err(|_| crate::error::Error::RuntimeOperation {
            operation: "mcp_bridge.protocol_policy",
            source: crate::error::RuntimeOperationSource::Backend(
                "MCP 2024 protocol adapter unavailable".to_string(),
            ),
        })?
        .request_timeout(request_timeout_secs)
        .instructions("ft MCP server (robot parity). See docs/mcp-api-spec.md.")
        .on_startup(|| -> std::result::Result<(), std::io::Error> {
            tracing::info!("MCP server starting");
            Ok(())
        })
        .on_shutdown(|| {
            tracing::info!("MCP server shutting down");
        })
        .tool(output.tool(WaStateTool::new(
            Arc::clone(&config),
            filter,
            db_path.clone(),
        )))
        .tool(output.tool(WaWaitForTool::new_with_shared_rate_limiter(
            Arc::clone(&config),
            db_path.clone(),
            Arc::clone(&shared_rate_limiter),
        )))
        .tool(output.tool(WaRulesListTool))
        .tool(output.tool(WaSteerPlanTool::new(Arc::clone(&config))))
        .tool(output.tool(WaRulesTestTool))
        .tool(output.tool(WaCassSearchTool))
        .tool(output.tool(WaCassViewTool))
        .tool(output.tool(WaCassStatusTool))
        .tool(output.tool(WaTxPlanTool::new(Arc::clone(&config))))
        // br-ft-p4y8d: WaTxRunTool, WaTxRollbackTool, WaMissionPauseTool,
        // WaMissionResumeTool, WaMissionAbortTool moved to the
        // `if let Some(ref db_path)` branch below and wrapped in
        // AuditedToolHandler. Pre-fix they were registered here
        // unconditionally with no audit wrapper, so a degraded
        // (no-db) bridge would advertise mutation controls while
        // the audit stream was unavailable — violating the
        // br-ft-647cj degraded-mode contract. See
        // `DB_GATED_MUTATING_TOOL_NAMES` above.
        .tool(output.tool(WaTxShowTool::new(Arc::clone(&config))))
        .tool(output.tool(WaMissionObjectivePlanTool))
        .tool(output.tool(WaOperatingEnvelopeTool))
        .tool(
            output.tool(WaAttentionTool::new(db_path.clone()).with_workspace_root(
                mcp_attention_workspace_root(
                    config.as_ref(),
                    db_path.as_deref().map(PathBuf::as_path),
                ),
            )),
        )
        .tool(output.tool(WaRehearsalScoreTool::new(Arc::clone(&config))))
        .tool(output.tool(WaMissionStateTool::new(Arc::clone(&config))))
        .tool(output.tool(WaMissionExplainTool::new(Arc::clone(&config))))
        .legacy_resource(output.resource(WaPanesResource::new(
            Arc::clone(&config),
            config.ingest.panes.clone(),
            db_path.clone(),
        )))
        .legacy_resource(output.resource(WaWorkflowsResource::new(Arc::clone(&config))))
        .legacy_resource(output.resource(WaAgentMailOutboxResource::new(Arc::clone(&config))))
        .legacy_resource(output.resource(WaHerdWaveResource))
        .legacy_resource(output.resource(WaMissionObjectivePlanTemplateResource))
        .legacy_resource(output.resource(WaOperatingEnvelopeCurrentResource))
        .legacy_resource(output.resource(WaOperatingEnvelopeRunTemplateResource))
        .legacy_resource(output.resource(WaAttentionCurrentResource))
        .legacy_resource(output.resource(WaAttentionItemTemplateResource))
        .legacy_resource(output.resource(WaSwarmScentResource::new(
            Arc::clone(&config),
            db_path.clone(),
        )))
        .legacy_resource(output.resource(WaRehearsalScoreCurrentResource::new(Arc::clone(&config))))
        .legacy_resource(
            output.resource(WaRehearsalScoreSurfaceTemplateResource::new(Arc::clone(
                &config,
            ))),
        )
        .legacy_resource(output.resource(WaSwarmCapacityCurrentResource))
        .legacy_resource(output.resource(WaSwarmCapacityRunTemplateResource))
        .legacy_resource(output.resource(WaRendererInputToPhotonResource))
        .legacy_resource(output.resource(WaRendererSsimParityResource))
        .legacy_resource(output.resource(WaProofHistoryResource::new(Arc::clone(&config))))
        .legacy_resource(
            output.resource(WaProofHistoryReleaseBlockingResource::new(Arc::clone(
                &config,
            ))),
        )
        .legacy_resource(output.resource(WaProofHistoryTemplateResource::new(Arc::clone(&config))))
        .legacy_resource(
            output.resource(WaAttestationRetractionsResource::new(Arc::clone(&config))),
        )
        .legacy_resource(output.resource(WaRulesResource))
        .legacy_resource(output.resource(WaRulesByAgentTemplateResource));

    if let Some(ref db_path) = db_path {
        builder = builder
            .tool(output.tool(output.audited_tool(
                WaGetTextTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Some(Arc::clone(db_path)),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.get_text",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaDomTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Some(Arc::clone(db_path)),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.dom",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaSearchTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.search",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaEventsTool::new(Arc::clone(db_path)),
                "wa.events",
                Arc::clone(db_path),
            )))
            .tool(output.tool_with_response_delivery(
                output.audited_tool(
                    WaAwaitEventTool::new_with_response_delivery(
                        Arc::clone(db_path),
                        Arc::clone(&response_delivery),
                    ),
                    "wa.await_event",
                    Arc::clone(db_path),
                ),
                Arc::clone(&response_delivery),
            ))
            .tool(output.tool(output.audited_tool(
                WaEventsAnnotateTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.events_annotate",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaEventsTriageTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.events_triage",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaEventsLabelTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.events_label",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaRecorderQueryTool::new(Arc::clone(&config), Arc::clone(db_path)),
                "wa.recorder_query",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaReservationsTool::new(Arc::clone(db_path)),
                "wa.reservations",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaReserveTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.reserve",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaReleaseTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.release",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaSendTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.send",
                Arc::clone(db_path),
            )))
            .tool(
                output.tool(
                    output.audited_tool(
                        WaWorkflowRunTool::new_with_shared_rate_limiter(
                            Arc::clone(&config),
                            Arc::clone(db_path),
                            Arc::clone(&shared_rate_limiter),
                        )
                        .with_patterns_root(patterns_root.map(std::path::Path::to_path_buf)),
                        "wa.workflow_run",
                        Arc::clone(db_path),
                    ),
                ),
            )
            .tool(output.tool(output.audited_tool(
                WaWorkflowStatusTool::new(Arc::clone(db_path)),
                "wa.workflow_status",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaAccountsTool::new(Arc::clone(db_path)),
                "wa.accounts",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaAccountsRefreshTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(db_path),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.accounts_refresh",
                Arc::clone(db_path),
            )))
            // br-ft-p4y8d: mutation-capable mission/tx tools — moved
            // here from the unconditional base catalog so they're
            // (a) only registered when storage is available and
            // (b) wrapped in AuditedToolHandler so every call lands
            // in the audit stream. The tools themselves don't read
            // `db_path` (their constructors take Config + rate
            // limiter), but AuditedToolHandler needs it to write
            // the audit records. See DB_GATED_MUTATING_TOOL_NAMES.
            .tool(output.tool(output.audited_tool(
                WaTxRunTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.tx_run",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaTxRollbackTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.tx_rollback",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaMissionPauseTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.mission_pause",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaMissionResumeTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.mission_resume",
                Arc::clone(db_path),
            )))
            .tool(output.tool(output.audited_tool(
                WaMissionAbortTool::new_with_shared_rate_limiter(
                    Arc::clone(&config),
                    Arc::clone(&shared_rate_limiter),
                ),
                "wa.mission_abort",
                Arc::clone(db_path),
            )))
            .legacy_resource(output.resource(WaEventsResource::new(Arc::clone(db_path))))
            .legacy_resource(output.resource(WaEventsTemplateResource::new(Arc::clone(db_path))))
            .legacy_resource(
                output.resource(WaEventsUnhandledTemplateResource::new(Arc::clone(db_path))),
            )
            .legacy_resource(output.resource(WaAccountsResource::new(Arc::clone(db_path))))
            .legacy_resource(
                output.resource(WaAccountsByServiceTemplateResource::new(Arc::clone(
                    db_path,
                ))),
            )
            .legacy_resource(output.resource(WaContextHorizonResource::new(Arc::clone(db_path))))
            .legacy_resource(output.resource(WaReservationsResource::new(Arc::clone(db_path))))
            .legacy_resource(output.resource(WaReservationsByPaneTemplateResource::new(
                Arc::clone(db_path),
            )));
    } else {
        // br-ft-647cj: db_path=None is the degraded-mode startup
        // path. The storage-backed AuditedToolHandler tools and
        // DB-backed resource/template registrations from the if-branch
        // above are skipped; `wa.get_text` is replaced with a no-db
        // handler. Bump the cumulative counter and emit a structured
        // warn (NOT info) from the manifests so operators see the gap
        // without stale hand-maintained counts.
        let skipped_entries = mcp_bridge_degraded_mode_skipped_entries();
        let retained_tool_registrations = DEGRADED_MODE_BASE_TOOL_NAMES.join(", ");
        let skipped_tool_registrations = DB_GATED_AUDITED_TOOL_NAMES.join(", ");
        let withheld_mutating_tool_registrations = DB_GATED_MUTATING_TOOL_NAMES.join(", ");
        let skipped_resource_registrations = DB_GATED_RESOURCE_URIS.join(", ");
        record_mcp_bridge_degraded_startup();
        tracing::warn!(
            skipped_entries = skipped_entries,
            retained_tool_registrations = %retained_tool_registrations,
            skipped_tool_registrations = %skipped_tool_registrations,
            withheld_mutating_tool_registrations = %withheld_mutating_tool_registrations,
            skipped_resource_registrations = %skipped_resource_registrations,
            degraded_replacement_tools = "wa.get_text",
            "br-ft-647cj + br-ft-p4y8d: MCP server starting in degraded mode \
             (db_path=None) — storage-backed tool surface absent AND mutation- \
             capable mission/tx tools withheld (no audit stream available). \
             Only the read-only/no-storage base catalog is registered. \
             Configure a database path to enable the full audited catalog."
        );
        builder = builder.tool(output.tool(WaGetTextTool::new_with_shared_rate_limiter(
            Arc::clone(&config),
            None,
            Arc::clone(&shared_rate_limiter),
        )));
    }

    #[cfg(feature = "mcp-client")]
    {
        // Keep the remote connection/catalog state machine out of every
        // enclosing startup future while polling it under the same owner.
        builder = Box::pin(super::mcp_proxy::compose_proxy_tools(
            cx,
            builder,
            config.as_ref(),
            db_path.clone(),
        ))
        .await?;
    }

    let framework_server =
        builder
            .try_build()
            .map_err(|_| crate::error::Error::RuntimeOperation {
                operation: "mcp_bridge.build_server",
                source: crate::error::RuntimeOperationSource::Backend(
                    "MCP server configuration was rejected".to_string(),
                ),
            })?;
    // FastMCP launch policy can take precedence over builder selection. Never
    // install sequential response authority around a different dispatch policy.
    if framework_server.protocol_policy() != FrameworkProtocolPolicy::LegacyOnly {
        return Err(crate::error::Error::RuntimeOperation {
            operation: "mcp_bridge.protocol_policy",
            source: crate::error::RuntimeOperationSource::Backend(
                "MCP response delivery requires the 2024 sequential protocol".to_string(),
            ),
        });
    }
    let server = Server::new(framework_server, response_delivery);

    // Startup can yield while composing remote catalogs. Recheck the owner
    // before publishing the assembled server, including local-only fallback.
    cx.checkpoint()
        .map_err(|_| crate::error::Error::RuntimeOperation {
            operation: "mcp_bridge.build_server",
            source: crate::error::RuntimeOperationSource::Backend(
                "MCP startup cancelled".to_string(),
            ),
        })?;
    Ok(server)
}

/// Build and run the MCP server over stdio transport.
///
/// This keeps transport details inside `frankenterm-core` so callers don't
/// need a direct `fastmcp` dependency.
pub async fn run_stdio_server(
    cx: &crate::cx::Cx,
    config: &Config,
    db_path: Option<PathBuf>,
) -> Result<()> {
    run_stdio_server_with_patterns_root(cx, config, db_path, None).await
}

/// Run stdio with the same config-relative pack resolution and discovery root
/// as the CLI workflow runner. The path is the resolved config file's parent.
pub async fn run_stdio_server_with_patterns_root(
    cx: &crate::cx::Cx,
    config: &Config,
    db_path: Option<PathBuf>,
    patterns_root: Option<&std::path::Path>,
) -> Result<()> {
    // br-ft-647cj: route db_path=None through the explicit
    // degraded-mode entry rather than the now-erroring
    // build_server_with_db(_, None) path. Operators invoking
    // `ft mcp` without --db get the same legacy behavior; the
    // build_server_with_db surface stays strict.
    let server = match db_path {
        Some(path) => build_server_inner(cx, config, Some(path), patterns_root).await?,
        None => build_server_inner(cx, config, None, patterns_root).await?,
    };
    run_framework_stdio_server(cx, server).await.map_err(|err| {
        crate::error::Error::RuntimeOperation {
            operation: "mcp_bridge.run_stdio_server",
            source: crate::error::RuntimeOperationSource::Backend(format!(
                "MCP stdio server failed: {err}"
            )),
        }
    })
}

/// Counter fixture for synchronous test-thread startup. Its local counter
/// prevents unrelated unguarded server builds from contaminating assertions;
/// the retained lock also preserves existing test serialization contracts.
#[cfg(test)]
pub struct McpBridgeCounterTestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous: Option<u64>,
}

#[cfg(test)]
impl Drop for McpBridgeCounterTestGuard {
    fn drop(&mut self) {
        TEST_DEGRADED_COUNTER.set(self.previous);
    }
}

#[cfg(test)]
pub fn mcp_bridge_counter_test_lock() -> McpBridgeCounterTestGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    McpBridgeCounterTestGuard {
        _lock: lock,
        previous: TEST_DEGRADED_COUNTER.replace(Some(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_async::CompatRuntime;

    // These catalog tests own a runtime for construction; no proxy subprocess
    // survives this boundary. Transport tests retain their runtime through EOF.
    fn build_server_with_db(config: &Config, db_path: Option<PathBuf>) -> Result<Server> {
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .expect("MCP catalog test runtime");
        runtime.block_on(async {
            let cx = crate::cx::Cx::current().expect("runtime-owned catalog context");
            super::build_server_with_db(&cx, config, db_path).await
        })
    }

    fn build_server_degraded(config: &Config) -> Result<Server> {
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .expect("MCP catalog test runtime");
        runtime.block_on(async {
            let cx = crate::cx::Cx::current().expect("runtime-owned catalog context");
            super::build_server_degraded(&cx, config).await
        })
    }

    fn build_server(config: &Config) -> Result<Server> {
        build_server_degraded(config)
    }

    /// The API schema registry (and the docs generated from it) may only name
    /// MCP tools this server registers; it once advertised wa.rules_show and
    /// wa.approve, which never existed.
    #[test]
    fn api_schema_mcp_tools_are_registered_tools() {
        let registered: std::collections::BTreeSet<&str> = DEGRADED_MODE_BASE_TOOL_NAMES
            .iter()
            .chain(DB_GATED_AUDITED_TOOL_NAMES)
            .copied()
            .collect();
        let unregistered: Vec<String> = crate::api_schema::SchemaRegistry::canonical()
            .endpoints
            .iter()
            .filter_map(|endpoint| endpoint.mcp_tool.clone())
            .filter(|tool| !registered.contains(tool.as_str()))
            .collect();
        assert!(
            unregistered.is_empty(),
            "API schema names MCP tools the server does not register: {unregistered:?}"
        );
    }

    #[test]
    fn cancelled_owner_rejects_startup_before_catalog_registration() {
        let _guard = mcp_bridge_counter_test_lock();
        let before = mcp_bridge_tools_skipped_no_db_count();
        let runtime = crate::runtime_async::RuntimeBuilder::current_thread()
            .build()
            .expect("MCP cancellation test runtime");
        runtime.block_on(async {
            let cx = crate::cx::Cx::current().expect("runtime-owned startup context");
            cx.cancel_with(crate::outcome::CancelKind::User, Some("MCP startup test"));
            assert!(matches!(
                super::build_server_degraded(&cx, &Config::default()).await,
                Err(crate::error::Error::RuntimeOperation {
                    operation: "mcp_bridge.build_server",
                    ..
                })
            ));
        });
        assert_eq!(mcp_bridge_tools_skipped_no_db_count(), before);
    }

    #[test]
    fn configured_mcp_rejects_invalid_redaction_before_catalog_registration() {
        let _guard = mcp_bridge_counter_test_lock();
        let before = mcp_bridge_tools_skipped_no_db_count();
        let mut invalid_regex = Config::default();
        invalid_regex.safety.redaction.patterns = vec!["orchid-private-value[".to_string()];
        let mut blank_placeholder = Config::default();
        blank_placeholder.safety.redaction.placeholder = " \t ".to_string();
        let mut disabled = Config::default();
        disabled.safety.redaction.enabled = false;
        let mut disabled_audit = Config::default();
        disabled_audit.safety.redaction.redact_audit = false;
        let mut disabled_segments = Config::default();
        disabled_segments.safety.redaction.redact_segments = false;

        for config in [
            invalid_regex,
            blank_placeholder,
            disabled,
            disabled_audit,
            disabled_segments,
        ] {
            for result in [
                build_server_degraded(&config),
                build_server_with_db(&config, Some(PathBuf::from("/unused/mcp-redaction.db"))),
            ] {
                let message = match result {
                    Ok(_) => panic!("invalid redaction policy must prevent MCP startup"),
                    Err(error) => error.to_string(),
                };
                assert!(message.contains("safety.redaction"));
                assert!(!message.contains("orchid-private-value"));
            }
        }
        assert_eq!(
            mcp_bridge_tools_skipped_no_db_count(),
            before,
            "invalid safety policy must fail before registering the degraded catalog"
        );
    }

    #[test]
    fn storage_backed_request_budget_exceeds_the_longest_await_and_degraded_stays_bounded() {
        assert!(
            mcp_server_request_timeout_secs(true)
                >= MCP_AWAIT_EVENT_TIMEOUT_SECS_MAX + MCP_AWAIT_EVENT_DELIVERY_FINALIZE_GRACE_SECS,
            "full MCP mode must leave response-delivery margin after the longest advertised await"
        );
        assert!(
            mcp_server_request_timeout_secs(true) > MCP_AWAIT_EVENT_TIMEOUT_SECS_MAX,
            "the framework deadline starts before wa.await_event's tool-local clock"
        );
        assert_eq!(
            mcp_server_request_timeout_secs(false),
            MCP_DEGRADED_SERVER_REQUEST_TIMEOUT_SECS,
            "degraded mode has no wa.await_event and must retain the tighter DoS bound"
        );
    }

    /// br-ft-647cj: passing `db_path=None` to `build_server_with_db`
    /// is now an explicit error. The silent-degradation path was
    /// removed; callers must use `build_server_degraded` to opt
    /// in by name.
    #[test]
    fn build_server_with_db_rejects_none_db_path() {
        let config = Config::default();
        let result = build_server_with_db(&config, None);
        assert!(
            result.is_err(),
            "None db_path must produce explicit error after ft-647cj"
        );
        let msg = result.err().map_or_else(String::new, |err| err.to_string());
        assert!(
            msg.contains("br-ft-647cj"),
            "error must reference the bead: {msg}"
        );
        assert!(
            msg.contains("build_server_degraded"),
            "error must point operators at the explicit-degraded entry: {msg}"
        );
    }

    /// br-ft-p0ni1: rejection error message stability pin. The strict
    /// `build_server_with_db(_, None)` error message is operator-
    /// facing and consumed verbatim by integration tests in
    /// crates/frankenterm-core/tests/mcp_proxy_integration.rs +
    /// crates/frankenterm-core/tests/mcp_conformance_rules_test.rs
    /// that assert on substring match. A casual reword of the error
    /// (e.g., dropping "called with db_path=None" or removing the
    /// migration-pointer language) would silently break those
    /// downstream tests without tripping the existing
    /// `build_server_with_db_rejects_none_db_path` smoke check
    /// (which only verifies "br-ft-647cj" and "build_server_degraded"
    /// appear). This test pins the FULL contract every downstream
    /// consumer depends on so a future error-message edit must
    /// either preserve all four invariants or update this test
    /// alongside the downstream consumers.
    #[test]
    fn build_server_with_db_none_error_contract_is_stable_ft_p0ni1() {
        let config = Config::default();
        let result = build_server_with_db(&config, None);
        assert!(result.is_err(), "ft-p0ni1: None db_path must error");
        let msg = result.err().map_or_else(String::new, |err| err.to_string());

        // Invariant 1: bead breadcrumb present (existing smoke test
        // pins this; re-asserted here for the contract bundle).
        assert!(
            msg.contains("br-ft-647cj"),
            "ft-p0ni1: rejection message must reference the originating bead breadcrumb; got: {msg}"
        );
        // Invariant 2: the literal substring `db_path=None` so
        // error-grep tools and downstream test fixtures can match
        // without parsing.
        assert!(
            msg.contains("db_path=None"),
            "ft-p0ni1: rejection message must include the literal `db_path=None` substring \
             (consumed by tests/mcp_proxy_integration.rs:489 + similar grep-style consumers); got: {msg}"
        );
        // Invariant 3: explicit migration pointer at the recommended
        // replacement API. Operators and downstream tests rely on
        // this string to discover the replacement.
        assert!(
            msg.contains("build_server_degraded(config)"),
            "ft-p0ni1: rejection message must point operators at `build_server_degraded(config)` \
             explicitly (not just `build_server_degraded`); got: {msg}"
        );
        // Invariant 4: the message includes the skipped-entry count
        // so operators can diff against the bridge's documented
        // contract (mcp_bridge_degraded_mode_skipped_entries() is
        // derived at message-build time).
        let expected_count = mcp_bridge_degraded_mode_skipped_entries();
        assert!(
            msg.contains(&expected_count.to_string()),
            "ft-p0ni1: rejection message must include the manifest-derived skipped-entry count \
             (got count={expected_count}); got: {msg}"
        );
    }

    /// br-ft-p0ni1: every test/conformance call site that previously
    /// used the soft-degraded path (`build_server_with_db(_, None)`
    /// returning Ok) must now route through one of two explicit
    /// surfaces:
    ///   1. `build_server_degraded(&config)` for the stripped catalog
    ///   2. `build_server_with_db(&config, Some(tempdir_path))` for
    ///      the full audited surface.
    ///
    /// This test exercises BOTH replacement surfaces successfully so
    /// a future API change that breaks one of them trips here. Pre-
    /// fix this contract was implicit and split across multiple
    /// integration test files; the bead's acceptance asks for the
    /// bridge-level pin.
    #[test]
    fn replacement_apis_for_no_db_callers_both_succeed_ft_p0ni1() {
        let config = Config::default();

        // Surface 1: explicit degraded.
        let degraded =
            build_server_degraded(&config).expect("ft-p0ni1: build_server_degraded must succeed");
        assert!(
            !degraded.tools().is_empty(),
            "ft-p0ni1: degraded server must register at least one tool"
        );

        // Surface 2: full with tempdir db_path.
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ft-p0ni1-test.db");
        let full = build_server_with_db(&config, Some(db_path))
            .expect("ft-p0ni1: build_server_with_db(Some(tempdir)) must succeed");
        // Full surface must register MORE tools than degraded
        // (the storage-backed audited tools plus the db-gated
        // mutating tools).
        assert!(
            full.tools().len() > degraded.tools().len(),
            "ft-p0ni1: full surface must register more tools than degraded (full={} vs degraded={})",
            full.tools().len(),
            degraded.tools().len()
        );
    }

    /// br-ft-647cj: explicit `build_server_degraded` opt-in
    /// produces a server AND bumps the cumulative counter by the
    /// manifest-derived skipped-registration count.
    #[test]
    fn build_server_degraded_bumps_counter() {
        // br-ft-kske1: hold the module-local lock so a sibling
        // test cannot race the reset → build → read window.
        let _guard = mcp_bridge_counter_test_lock();
        reset_mcp_bridge_tools_skipped_no_db_count_for_test();
        let before = mcp_bridge_tools_skipped_no_db_count();
        let config = Config::default();
        let _server = build_server_degraded(&config).expect("explicit degraded build must succeed");
        let after = mcp_bridge_tools_skipped_no_db_count();
        let skipped_entries = mcp_bridge_degraded_mode_skipped_entries();
        assert_eq!(
            after - before,
            skipped_entries,
            "br-ft-647cj: explicit degraded startup must bump counter by {}",
            skipped_entries
        );
    }

    /// An unrelated startup must not change the fixture's measured counter.
    #[test]
    fn degraded_counter_fixture_excludes_unguarded_parallel_startup() {
        let _guard = mcp_bridge_counter_test_lock();
        reset_mcp_bridge_tools_skipped_no_db_count_for_test();
        std::thread::spawn(|| {
            // Intentionally no fixture/lock: this models another test module
            // constructing a server while the current test measures a delta.
            let _server = build_server_degraded(&Config::default()).expect("unrelated startup");
        })
        .join()
        .expect("unrelated startup completed");
        assert_eq!(mcp_bridge_tools_skipped_no_db_count(), 0);
        let _server = build_server_degraded(&Config::default()).expect("measured startup");
        assert_eq!(
            mcp_bridge_tools_skipped_no_db_count(),
            mcp_bridge_degraded_mode_skipped_entries()
        );
    }

    /// br-ft-647cj: `build_server_with_db(_, Some(path))` does
    /// NOT bump the degraded counter — full surface is registered.
    #[test]
    fn build_server_with_db_does_not_bump_degraded_counter() {
        let _guard = mcp_bridge_counter_test_lock();
        reset_mcp_bridge_tools_skipped_no_db_count_for_test();
        let before = mcp_bridge_tools_skipped_no_db_count();
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ft-647cj-test.db");
        let config = Config::default();
        let _server = build_server_with_db(&config, Some(db_path)).expect("build server with db");
        let after = mcp_bridge_tools_skipped_no_db_count();
        assert_eq!(
            after, before,
            "br-ft-647cj: full-surface startup must NOT bump degraded counter"
        );
    }

    /// br-ft-647cj: legacy `build_server(config)` continues to
    /// route through the explicit-degraded path so existing
    /// callers don't see the new Err variant. Behavior preserved.
    #[test]
    fn build_server_routes_through_explicit_degraded() {
        let _guard = mcp_bridge_counter_test_lock();
        reset_mcp_bridge_tools_skipped_no_db_count_for_test();
        let before = mcp_bridge_tools_skipped_no_db_count();
        let config = Config::default();
        let _server = build_server(&config).expect("legacy build_server preserved");
        let after = mcp_bridge_tools_skipped_no_db_count();
        let skipped_entries = mcp_bridge_degraded_mode_skipped_entries();
        assert_eq!(
            after - before,
            skipped_entries,
            "legacy build_server must continue to bump degraded counter"
        );
    }

    fn tool_names(server: &Server) -> Vec<String> {
        server.tools().into_iter().map(|tool| tool.name).collect()
    }

    fn resource_registration_uris(server: &Server) -> Vec<String> {
        let mut uris: Vec<String> = server
            .resources()
            .into_iter()
            .map(|resource| resource.uri)
            .collect();
        uris.extend(
            server
                .resource_templates()
                .into_iter()
                .map(|template| template.uri_template),
        );
        uris
    }

    fn assert_unique_manifest(name: &str, entries: &[&str]) {
        let unique: std::collections::BTreeSet<&str> = entries.iter().copied().collect();
        assert_eq!(
            unique.len(),
            entries.len(),
            "ft-jb5l7: manifest `{name}` contains duplicate entries: {entries:?}"
        );
    }

    /// br-ft-jb5l7: the degraded counter derives from the audited
    /// tool and resource manifests instead of a hand-maintained
    /// literal. This keeps telemetry in lockstep with catalog edits.
    #[test]
    fn degraded_skipped_entries_derive_from_registration_manifests_ft_jb5l7() {
        assert_unique_manifest("DB_GATED_AUDITED_TOOL_NAMES", DB_GATED_AUDITED_TOOL_NAMES);
        assert_unique_manifest("DB_GATED_RESOURCE_URIS", DB_GATED_RESOURCE_URIS);
        assert_eq!(
            mcp_bridge_degraded_mode_skipped_entries(),
            (DB_GATED_AUDITED_TOOL_NAMES.len() + DB_GATED_RESOURCE_URIS.len()) as u64,
            "ft-jb5l7: skipped-entry telemetry must be manifest-derived"
        );
    }

    /// br-ft-jb5l7: the narrower mutating manifest used by the
    /// degraded-mode safety tests must remain a subset of the full
    /// db-gated audited tool manifest used for telemetry.
    #[test]
    fn db_gated_audited_tools_cover_mutating_subset_ft_jb5l7() {
        for mutating in DB_GATED_MUTATING_TOOL_NAMES {
            assert!(
                DB_GATED_AUDITED_TOOL_NAMES.contains(mutating),
                "ft-jb5l7: mutating tool `{mutating}` missing from \
                 DB_GATED_AUDITED_TOOL_NAMES"
            );
        }
    }

    /// br-ft-jb5l7: full-mode server must expose every db-gated
    /// audited tool registration named in the telemetry manifest.
    #[test]
    fn full_server_exposes_db_gated_tool_manifest_ft_jb5l7() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ft-jb5l7-test.db");
        let config = Config::default();
        let server =
            build_server_with_db(&config, Some(db_path)).expect("full build with db must succeed");
        let tool_names = tool_names(&server);

        for expected in DB_GATED_AUDITED_TOOL_NAMES {
            assert!(
                tool_names.iter().any(|name| name == expected),
                "ft-jb5l7: full server must expose db-gated tool `{expected}`; \
                 found in catalog: {tool_names:?}"
            );
        }
    }

    /// br-ft-jb5l7: degraded server must omit db-gated tool
    /// registrations except explicit degraded replacements like
    /// `wa.get_text`, which keeps the tool name but loses the
    /// storage-backed audited handler.
    #[test]
    fn degraded_server_omits_db_gated_tool_manifest_except_replacements_ft_jb5l7() {
        let _guard = mcp_bridge_counter_test_lock();
        let config = Config::default();
        let server = build_server_degraded(&config).expect("degraded build must succeed");
        let tool_names = tool_names(&server);

        for db_gated in DB_GATED_AUDITED_TOOL_NAMES {
            if DEGRADED_MODE_BASE_TOOL_NAMES.contains(db_gated) {
                continue;
            }
            assert!(
                !tool_names.iter().any(|name| name == db_gated),
                "ft-jb5l7: degraded server must omit db-gated tool `{db_gated}`; \
                 found in catalog: {tool_names:?}"
            );
        }
    }

    /// br-ft-jb5l7: full-mode server must expose every storage-backed
    /// resource/template URI named in the telemetry manifest.
    #[test]
    fn full_server_exposes_db_gated_resource_manifest_ft_jb5l7() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ft-jb5l7-test.db");
        let config = Config::default();
        let server =
            build_server_with_db(&config, Some(db_path)).expect("full build with db must succeed");
        let uris = resource_registration_uris(&server);

        for expected in DB_GATED_RESOURCE_URIS {
            assert!(
                uris.iter().any(|uri| uri == expected),
                "ft-jb5l7: full server must expose db-gated resource `{expected}`; \
                 found in catalog: {uris:?}"
            );
        }
    }

    /// br-ft-jb5l7: degraded server must omit every storage-backed
    /// resource/template URI named in the telemetry manifest.
    #[test]
    fn degraded_server_omits_db_gated_resource_manifest_ft_jb5l7() {
        let _guard = mcp_bridge_counter_test_lock();
        let config = Config::default();
        let server = build_server_degraded(&config).expect("degraded build must succeed");
        let uris = resource_registration_uris(&server);

        for db_gated in DB_GATED_RESOURCE_URIS {
            assert!(
                !uris.iter().any(|uri| uri == db_gated),
                "ft-jb5l7: degraded server must omit db-gated resource `{db_gated}`; \
                 found in catalog: {uris:?}"
            );
        }
    }

    // ── br-ft-p4y8d: degraded-mode tool catalog regressions ────────────

    /// br-ft-p4y8d: NO mutation-capable mission/tx tool may appear
    /// in the degraded (no-db) MCP server catalog. Pre-fix
    /// WaTxRunTool, WaTxRollbackTool, WaMissionPauseTool,
    /// WaMissionResumeTool, and WaMissionAbortTool were registered
    /// unconditionally with no AuditedToolHandler wrapper, so a
    /// db-less bridge advertised mutation controls while the audit
    /// stream was unavailable. This test introspects the actual
    /// built Server via `Server::tools()` and asserts the contract.
    #[test]
    fn degraded_server_does_not_expose_mutating_tools_ft_p4y8d() {
        let _guard = mcp_bridge_counter_test_lock();
        let config = Config::default();
        let server = build_server_degraded(&config).expect("degraded build must succeed");
        let tool_names = tool_names(&server);

        for mutating in DB_GATED_MUTATING_TOOL_NAMES {
            assert!(
                !tool_names.iter().any(|n| n == mutating),
                "ft-p4y8d: degraded server must NOT expose mutating tool `{mutating}`; \
                 found in catalog: {tool_names:?}"
            );
        }
    }

    /// br-ft-p4y8d: degraded server exposes EXACTLY the documented
    /// safe base catalog (DEGRADED_MODE_BASE_TOOL_NAMES). Pins the
    /// authoritative list against accidental additions.
    #[test]
    fn degraded_server_exposes_exactly_base_catalog_ft_p4y8d() {
        let _guard = mcp_bridge_counter_test_lock();
        let config = Config::default();
        let server = build_server_degraded(&config).expect("degraded build must succeed");
        let tool_names = tool_names(&server);

        // Every documented base tool must be present.
        for expected in DEGRADED_MODE_BASE_TOOL_NAMES {
            assert!(
                tool_names.iter().any(|n| n == expected),
                "ft-p4y8d: degraded server must expose `{expected}`; \
                 found in catalog: {tool_names:?}"
            );
        }
        // No tool name beyond the documented base catalog should
        // appear (mcp-client proxy tools may be present under their
        // own feature gate, so we only assert this when that
        // feature is off).
        #[cfg(not(feature = "mcp-client"))]
        {
            assert_eq!(
                tool_names.len(),
                DEGRADED_MODE_BASE_TOOL_NAMES.len(),
                "ft-p4y8d: degraded catalog size must match documented base \
                 (got {}, expected {}): {tool_names:?}",
                tool_names.len(),
                DEGRADED_MODE_BASE_TOOL_NAMES.len()
            );
        }
    }

    /// br-ft-p4y8d: full-mode server (with db_path) exposes the
    /// base catalog PLUS the mutating tools. Pins the round-trip:
    /// what's withheld in degraded mode IS exposed when storage
    /// is configured.
    #[test]
    fn full_server_exposes_mutating_tools_when_db_path_set_ft_p4y8d() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ft-p4y8d-test.db");
        let config = Config::default();
        let server =
            build_server_with_db(&config, Some(db_path)).expect("full build with db must succeed");
        let tool_names = tool_names(&server);

        for mutating in DB_GATED_MUTATING_TOOL_NAMES {
            assert!(
                tool_names.iter().any(|n| n == mutating),
                "ft-p4y8d: full server (with db_path) must expose mutating tool \
                 `{mutating}`; found in catalog: {tool_names:?}"
            );
        }
    }

    /// br-ft-p4y8d: contract-level invariant — the degraded base
    /// catalog and the db-gated mutating list must be disjoint.
    /// This pins the data-driven contract independently of any
    /// runtime build, catching const-list edits that would
    /// re-introduce the bypass.
    #[test]
    fn degraded_and_mutating_catalogs_are_disjoint_ft_p4y8d() {
        for mutating in DB_GATED_MUTATING_TOOL_NAMES {
            assert!(
                !DEGRADED_MODE_BASE_TOOL_NAMES.contains(mutating),
                "ft-p4y8d: mutating tool `{mutating}` must not appear in \
                 DEGRADED_MODE_BASE_TOOL_NAMES (would re-introduce the bypass)"
            );
        }
    }

    /// br-ft-p4y8d: property-style sweep — for every tool name the
    /// degraded server actually exposes, that name MUST be in the
    /// documented DEGRADED_MODE_BASE_TOOL_NAMES list. Catches
    /// silent additions that drift the runtime away from the
    /// documented contract.
    #[test]
    fn every_degraded_tool_appears_in_documented_catalog_ft_p4y8d() {
        let _guard = mcp_bridge_counter_test_lock();
        let config = Config::default();
        let server = build_server_degraded(&config).expect("degraded build must succeed");

        for tool in server.tools() {
            // mcp-client proxy may register tools under its own
            // feature gate; skip names that don't match `wa.*`.
            if !tool.name.starts_with("wa.") {
                continue;
            }
            assert!(
                DEGRADED_MODE_BASE_TOOL_NAMES.contains(&tool.name.as_str()),
                "ft-p4y8d: tool `{}` exposed in degraded mode but missing from \
                 documented DEGRADED_MODE_BASE_TOOL_NAMES — either add it to \
                 the const (if intentional) or move it to the db-gated branch",
                tool.name
            );
        }
    }

    /// br-ft-kske1: serialized concurrent-build test. Each thread
    /// holds the module-local lock, resets the counter, builds a
    /// degraded server, and asserts the post-build delta equals
    /// the manifest-derived skipped-entries constant. Pre-fix
    /// (no lock) this test would race with sibling tests calling
    /// `build_server_degraded` and produce off-by-N deltas. Post-
    /// fix the lock guarantees serialized reset → build → read so
    /// the exact delta assertion holds.
    #[test]
    fn concurrent_degraded_builds_each_observe_exact_delta_ft_kske1() {
        use std::sync::Arc;
        use std::thread;

        let skipped = mcp_bridge_degraded_mode_skipped_entries();
        let observed = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let observed = Arc::clone(&observed);
                thread::spawn(move || {
                    let _guard = mcp_bridge_counter_test_lock();
                    reset_mcp_bridge_tools_skipped_no_db_count_for_test();
                    let before = mcp_bridge_tools_skipped_no_db_count();
                    let config = Config::default();
                    let _server = build_server_degraded(&config)
                        .expect("explicit degraded build must succeed");
                    let after = mcp_bridge_tools_skipped_no_db_count();
                    observed
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(after - before);
                })
            })
            .collect();
        for h in handles {
            h.join().expect("worker thread must not panic");
        }

        let deltas = observed.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(deltas.len(), 4);
        for delta in &deltas {
            assert_eq!(
                *delta, skipped,
                "br-ft-kske1: each serialized worker must see the exact skipped-entries delta; got {delta} expected {skipped}"
            );
        }
    }
}
