//! ft-ja9i1 / GH #171: lock in that `recorder_query.rs` accurately documents
//! the live authoritative policy boundary (`AuthorizedRecorderService`) and
//! that production CLI, Robot, and MCP surfaces genuinely wire into it while
//! keeping unsupported backends/export surfaces explicitly disabled.

use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn read_workspace(rel: &str) -> String {
    let path = workspace_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn recorder_query_module_doc_reflects_live_authoritative_wiring() {
    let src = read_workspace("crates/frankenterm-core/src/recorder_query.rs");
    assert!(
        src.contains("AuthorizedRecorderService"),
        "recorder_query.rs must document and implement AuthorizedRecorderService"
    );
    assert!(
        src.contains("ft record query")
            && src.contains("ft robot recorder")
            && src.contains("wa.recorder_query"),
        "recorder_query.rs module doc must name the wired CLI, Robot, and MCP surfaces"
    );
    assert!(
        src.contains("remain explicitly disabled"),
        "recorder_query.rs module doc must document that unsupported backends/export surfaces stay explicitly disabled"
    );
    assert!(
        !src.contains("Any interface surface (CLI, robot mode, MCP) calls this module"),
        "blanket overpromise must stay removed in favor of exact per-surface wiring"
    );
}

#[test]
fn production_cli_robot_and_mcp_surfaces_wire_authorized_recorder_service() {
    let main_src = read_workspace("crates/frankenterm/src/main.rs");
    assert!(
        main_src.contains("AuthorizedRecorderService"),
        "CLI/Robot entrypoints in main.rs must route through AuthorizedRecorderService"
    );
    assert!(
        main_src.contains("export_authorized("),
        "CLI/Robot structured export must route through recorder_export::export_authorized"
    );

    let mcp_recorder_src = read_workspace("crates/frankenterm-core/src/mcp_recorder.rs");
    assert!(
        mcp_recorder_src.contains("AuthorizedRecorderService::new")
            && mcp_recorder_src.contains("wa.recorder_query"),
        "MCP wa.recorder_query must route through AuthorizedRecorderService"
    );

    let mcp_bridge_src = read_workspace("crates/frankenterm-core/src/mcp_bridge.rs");
    assert!(
        mcp_bridge_src.contains("WaRecorderQueryTool::new"),
        "mcp_bridge.rs must register WaRecorderQueryTool on the storage-backed MCP server"
    );
}
