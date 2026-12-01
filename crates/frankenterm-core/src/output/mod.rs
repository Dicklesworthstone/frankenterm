//! Output layer for CLI commands
//!
//! This module provides consistent output formatting across all CLI commands,
//! with support for multiple output modes (auto/rich, plain, json).
//!
//! # Architecture
//!
//! ```text
//! Command Handler → Data → Renderer → String
//!                          ↓
//!               OutputFormat (auto/plain/json)
//! ```
//!
//! # Output Modes
//!
//! - `auto`: Rich formatting if TTY, plain if not (default)
//! - `plain`: No ANSI codes, stable for piping
//! - `json`: Machine-readable JSON output
//!
//! # Usage
//!
//! ```no_run
//! use frankenterm_core::output::{detect_format, Style};
//!
//! let format = detect_format();
//! let style = Style::from_format(format);
//! println!("{}", style.bold("FrankenTerm"));
//! ```

mod error_renderer;
mod format;
mod renderers;
mod table;

pub use error_renderer::{ErrorRenderer, get_code_for_error, render_error};
pub use format::{EffectiveFormat, OutputFormat, Style, colors, detect_format};
pub use renderers::{
    AccountListRenderer, ActionHistoryRenderer, AnalyticsAgentRenderer, AnalyticsDailyRenderer,
    AnalyticsExportRenderer, AnalyticsSummaryData, AnalyticsSummaryRenderer, AuditListRenderer,
    EventListRenderer, HealthDiagnostic, HealthDiagnosticStatus, HealthSnapshotRenderer,
    PaneTableRenderer, Render, RenderContext, ResizeDashboardSnapshot, RuleDetail,
    RuleDetailRenderer, RuleListItem, RuleTestMatch, RulesListRenderer, RulesTestRenderer,
    SearchResultRenderer, SearchSuggestRenderer, Summary, TimelineRenderer, WorkflowResult,
    WorkflowResultRenderer, WorkflowStepResult, sanitize_redact_truncate_bounded, truncate,
    truncate_bounded,
};
pub use table::{
    Alignment, Column, Table, normalize_terminal_text_for_redaction, sanitize_terminal_text,
    strip_ansi,
};

/// Text projection for detecting secrets that readers can reconstruct by
/// ignoring invisible Unicode formatting and non-layout control characters.
/// Keep the recording bytes unchanged unless the caller finds a secret.
pub(crate) fn terminal_text_without_invisible_controls(text: &str) -> String {
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Default_Ignorable_Code_Point}\p{Cc}&&[^\n\t]]")
            .expect("Unicode invisible-control expression is valid")
    });
    let stripped = strip_ansi(text);
    match INVISIBLE.replace_all(&stripped, "") {
        std::borrow::Cow::Borrowed(_) => stripped,
        std::borrow::Cow::Owned(visible) => visible,
    }
}
