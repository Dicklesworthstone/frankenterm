//! Configuration management for ft
//!
//! Handles loading and validation of ft.toml configuration files.
//!
//! # Schema Overview
//!
//! The configuration is structured into sections:
//! - `general`: Log level, workspace/data directory
//! - `ingest`: Poll interval, concurrency, gap detection, pane filters/priorities, budgets
//! - `storage`: DB path, retention, flush intervals
//! - `gc`: Periodic cache compaction and SQLite vacuum policy
//! - `backup`: Scheduled backup configuration
//! - `sync`: Asupersync targets, allow/deny rules, safety defaults
//! - `patterns`: Enabled packs, per-pack overrides
//! - `workflows`: Enable/disable, allowlist/denylist, concurrency
//! - `safety`: Capability gates, rate limits, approval, redaction, reservations
//! - `agent_detection`: Agent pane state thresholds and pane chrome hints
//! - `metrics`: Enable, bind address
//! - `fleet_scrollback`: Mux-owned per-pane resident scrollback budget thresholds
//! - `mcp_client`: Outbound MCP client discovery/selection settings
//!
//! # Forward Compatibility
//!
//! All sections use `#[serde(default)]` to allow missing fields. Unknown
//! fields are generally ignored for forward compatibility, while explicitly
//! retired or unsupported settings use presence tombstones and fail closed so
//! configuration cannot claim behavior that the runtime does not provide.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

// =============================================================================
// Main Config
// =============================================================================

/// Per-pane resident scrollback budget used by the fleet pressure controller.
///
/// The runtime classifies mux-owned hot/warm scrollback estimates against this
/// budget. This is intentionally separate from [`crate::memory_budget`], whose
/// cgroup and OOM policy is not installed by the observation runtime.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct FleetScrollbackBudgetConfig {
    /// Enable mux scrollback budget pressure in the compound fleet tier.
    pub enabled: bool,
    /// Per-pane resident scrollback budget in bytes.
    pub per_pane_budget_bytes: u64,
    /// Fraction of the budget that raises the pane to throttled pressure.
    pub high_ratio: f64,
}

impl Default for FleetScrollbackBudgetConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            per_pane_budget_bytes: 1024 * 1024 * 1024,
            high_ratio: 0.8,
        }
    }
}

impl FleetScrollbackBudgetConfig {
    fn validate(&self) -> Result<(), String> {
        if self.enabled && self.per_pane_budget_bytes == 0 {
            return Err(
                "fleet_scrollback.per_pane_budget_bytes must be >= 1 when enabled".to_string(),
            );
        }
        if !self.high_ratio.is_finite() || self.high_ratio <= 0.0 || self.high_ratio >= 1.0 {
            return Err("fleet_scrollback.high_ratio must be finite and in (0, 1)".to_string());
        }
        Ok(())
    }
}

/// Main configuration structure for ft
///
/// This struct represents the complete ft.toml configuration file.
/// All sections are optional with sensible defaults.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
// This private field is a serde rejection sentinel for an unsupported input
// table, not a manual attempt to make the public type non-exhaustive.
#[allow(clippy::manual_non_exhaustive)]
pub struct Config {
    /// General settings (log level, data directory)
    pub general: GeneralConfig,

    /// Ingest settings (polling, gap detection)
    pub ingest: IngestConfig,

    /// Storage settings (database, retention)
    pub storage: StorageConfig,

    /// Periodic cache compaction and vacuum settings
    pub gc: crate::gc::CacheGcSettings,

    /// Backup settings (scheduled backups)
    pub backup: BackupConfig,

    /// Sync settings (asupersync)
    pub sync: SyncConfig,

    /// Distributed mode settings (agent ↔ aggregator)
    pub distributed: DistributedConfig,

    /// Pattern detection settings
    pub patterns: PatternsConfig,

    /// Workflow execution settings
    pub workflows: WorkflowsConfig,

    /// Safety and policy settings
    pub safety: SafetyConfig,

    /// Agent pane state detection thresholds and pane chrome hints
    pub agent_detection: crate::agent_pane_state::AgentDetectionConfig,

    /// Vendored WezTerm settings
    pub vendored: VendoredConfig,

    /// IPC (local RPC socket) settings
    pub ipc: IpcConfig,

    /// Native WezTerm event listener settings
    pub native: NativeEventsConfig,

    /// Metrics/telemetry settings
    pub metrics: MetricsConfig,

    /// Notification filtering and throttling settings
    pub notifications: NotificationConfig,

    /// Pane-scoped usage and account-budget alerts emitted by the watcher.
    /// Changes require a watcher restart.
    pub alerts: crate::alerts::WatcherAlertConfig,

    /// Outbound MCP client settings (feature-gated consumers)
    pub mcp_client: McpClientConfig,

    /// Queue-pressure enablement, thresholds and recovery hysteresis.
    /// Captured at watcher startup; changing them requires a restart.
    /// Action/sampling knobs without runtime consumers reject customization.
    pub backpressure: crate::backpressure::BackpressureConfig,

    /// Mux-owned per-pane resident scrollback budget used by runtime
    /// fleet-pressure classification.
    pub fleet_scrollback: FleetScrollbackBudgetConfig,

    /// CLI subprocess settings (owned-child timeouts and reserved cleanup policy)
    pub cli: CliConfig,

    /// Session snapshot settings (periodic capture, retention)
    pub snapshots: SnapshotConfig,

    /// Presence sentinel for the unsupported top-level `[session]` table.
    /// Automatic startup restore and historical scrollback replay are not
    /// wired configuration surfaces, so accepting that table would silently
    /// describe behavior that does not exist.
    #[doc(hidden)]
    #[serde(
        rename = "session",
        default,
        skip_serializing,
        deserialize_with = "reject_unsupported_session_table"
    )]
    _unsupported_session_table: (),

    /// Semantic search settings (embedding models, fusion, daemon)
    pub search: SearchConfig,

    /// Kitty graphics protocol rollout settings.
    pub kitty_graphics: KittyGraphicsConfig,

    /// Operator-tunable constants (timeouts, buffer sizes, thresholds).
    /// All fields default to the original hard-coded values when omitted.
    pub tuning: crate::tuning_config::TuningConfig,

    /// User-extensible smart-selection patterns (ft-cnil8.3).
    /// Operators can add custom regexes that participate in
    /// double/triple-click smart selection alongside the 12 built-in
    /// `SelectionPatternKind` variants.
    pub smart_selection: SmartSelectionConfig,
}

// =============================================================================
// Smart-Selection Config
// =============================================================================

/// User-extensible smart-selection pattern catalog (ft-cnil8.3).
///
/// `[[smart_selection.patterns]]` array in `frankenterm.toml`.
/// Built-in [`crate::smart_selection::SelectionPatternKind`] variants
/// (Url / HttpUrl / UnixPath / WindowsPath / ShellQuoted / Email /
/// Ipv4 / Ipv6 / GitRef / PhoneNumber / HexColor / NumericLiteral) are
/// always active; user entries here add to that set.
///
/// ## Example
///
/// ```toml
/// [[smart_selection.patterns]]
/// name = "issue-ref"
/// regex = "ft-[a-z0-9]{5}(?:\\.[0-9]+)*"
/// priority = 5
/// display_name = "issue reference"
/// ```
///
/// ## Acceptance + scope
///
/// This struct ships sub-task 5's *substrate*: schema + validation +
/// regex compilation. The runtime integration (merging compiled
/// user patterns into `find_all_smart_selection_matches`'s output)
/// requires extending `SelectionPatternKind` with a `Custom` variant
/// — that's a public-API change to the substrate enum at
/// `crate::smart_selection::SelectionPatternKind`. Filed as a
/// follow-on under ft-cnil8.3.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SmartSelectionConfig {
    /// User-defined patterns. Order is preserved for stable
    /// classify-ordering tie-breaks.
    pub patterns: Vec<SmartSelectionPatternEntry>,
}

/// One user-defined smart-selection pattern entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SmartSelectionPatternEntry {
    /// Stable identifier — used by AT-tree announcements + doctor
    /// telemetry. Must be non-empty + unique across the catalog.
    pub name: String,
    /// `regex::Regex` source. Compiled once at config-load time.
    pub regex: String,
    /// Priority for widest-match-wins tie-breaks. Lower wins.
    /// Built-ins occupy 0..=11 (URL=0, NumericLiteral=11); user
    /// entries are conventionally ≥12 unless deliberately shadowing.
    pub priority: u8,
    /// Human-facing label for screen-reader announcements
    /// (`"<display_name> selected: ..."`).
    pub display_name: String,
}

/// Validation error for a single user pattern entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartSelectionPatternError {
    /// Index in `SmartSelectionConfig::patterns`. Operators see the
    /// frankenterm.toml line via the surrounding error context.
    pub index: usize,
    /// `name` field from the offending entry, or `"<unnamed>"` if
    /// empty.
    pub entry_name: String,
    /// Cause — empty name, duplicate name, regex parse failure, or
    /// reserved built-in name.
    pub kind: SmartSelectionPatternErrorKind,
}

impl std::fmt::Display for SmartSelectionPatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "smart_selection.patterns[{}] (`{}`): {}",
            self.index, self.entry_name, self.kind
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartSelectionPatternErrorKind {
    /// Entry's `name` field is empty.
    EmptyName,
    /// Entry's `name` field collides with another entry or a
    /// built-in `SelectionPatternKind` display name (case-insensitive).
    DuplicateName { collides_with: String },
    /// `regex` field failed `regex::Regex::new`. Carries the
    /// underlying error message for operator triage.
    InvalidRegex { message: String },
}

impl std::fmt::Display for SmartSelectionPatternErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyName => write!(f, "name field is empty"),
            Self::DuplicateName { collides_with } => write!(
                f,
                "name collides with `{collides_with}` (built-in or earlier entry)"
            ),
            Self::InvalidRegex { message } => write!(f, "regex compile failed: {message}"),
        }
    }
}

impl SmartSelectionConfig {
    /// Validate every entry: non-empty name, unique name across the
    /// catalog (vs other entries + built-in display names), regex
    /// compiles. Returns the aggregated error list (empty Vec = clean).
    ///
    /// Aggregation (rather than first-error-wins) lets operators see
    /// every issue in one config-reload pass; toml frontends like
    /// editor LSPs rely on the full list to surface inline diagnostics.
    #[must_use]
    pub fn validate(&self) -> Vec<SmartSelectionPatternError> {
        use crate::smart_selection::SelectionPatternKind;

        let mut errors = Vec::new();
        let mut seen: std::collections::BTreeSet<String> = SelectionPatternKind::all()
            .iter()
            .map(|k| k.display_name().to_ascii_lowercase())
            .collect();

        for (index, entry) in self.patterns.iter().enumerate() {
            let entry_name = if entry.name.is_empty() {
                "<unnamed>".to_string()
            } else {
                entry.name.clone()
            };

            if entry.name.is_empty() {
                errors.push(SmartSelectionPatternError {
                    index,
                    entry_name: entry_name.clone(),
                    kind: SmartSelectionPatternErrorKind::EmptyName,
                });
            } else {
                let lower = entry.name.to_ascii_lowercase();
                if !seen.insert(lower.clone()) {
                    errors.push(SmartSelectionPatternError {
                        index,
                        entry_name: entry_name.clone(),
                        kind: SmartSelectionPatternErrorKind::DuplicateName {
                            collides_with: lower,
                        },
                    });
                }
            }

            if let Err(e) = regex::Regex::new(&entry.regex) {
                errors.push(SmartSelectionPatternError {
                    index,
                    entry_name,
                    kind: SmartSelectionPatternErrorKind::InvalidRegex {
                        message: e.to_string(),
                    },
                });
            }
        }

        errors
    }

    /// Compile every entry's regex into a [`CompiledUserPattern`].
    ///
    /// Returns the first `regex::Error` if any (operator-supplied) entry regex
    /// fails to parse, rather than panicking. [`Self::validate`] reports every
    /// bad pattern with full context up front; `compile` is the fallible
    /// last-line guard so a future direct caller that skips validation can
    /// never panic on a malformed `[smart_selection]` config string.
    pub fn compile(&self) -> Result<Vec<CompiledUserPattern>, regex::Error> {
        self.patterns
            .iter()
            .map(|entry| {
                Ok(CompiledUserPattern {
                    name: entry.name.clone(),
                    regex: regex::Regex::new(&entry.regex)?,
                    priority: entry.priority,
                    display_name: entry.display_name.clone(),
                })
            })
            .collect()
    }

    /// Same as [`Self::validate`] but folds the error vector into a
    /// single `Result<(), String>` so the top-level `Config::validate`
    /// can route through `crate::error::ConfigError::ValidationError`
    /// the same way every other section validator does. Each error
    /// entry renders via its `Display` impl; entries are joined with
    /// `; ` so an LSP / CLI surfaces every issue in one parse pass.
    pub fn validate_into_result(&self) -> Result<(), String> {
        let errors = self.validate();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors
                .iter()
                .map(SmartSelectionPatternError::to_string)
                .collect::<Vec<_>>()
                .join("; "))
        }
    }
}

/// Compiled user pattern — output of
/// [`SmartSelectionConfig::compile`]. Shape mirrors the built-in
/// catalog so the future `SelectionPatternKind::Custom` runtime
/// integration plugs in without further reshaping.
#[derive(Debug, Clone)]
pub struct CompiledUserPattern {
    pub name: String,
    pub regex: regex::Regex,
    pub priority: u8,
    pub display_name: String,
}

#[cfg(test)]
mod smart_selection_tests {
    use super::*;

    fn entry(name: &str, regex: &str) -> SmartSelectionPatternEntry {
        SmartSelectionPatternEntry {
            name: name.to_string(),
            regex: regex.to_string(),
            priority: 12,
            display_name: format!("{name} pattern"),
        }
    }

    #[test]
    fn empty_config_validates_clean() {
        let cfg = SmartSelectionConfig::default();
        assert!(cfg.validate().is_empty());
    }

    #[test]
    fn valid_user_pattern_validates_clean() {
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("issue-ref", r"ft-[a-z0-9]{5}")],
        };
        assert!(cfg.validate().is_empty());
    }

    #[test]
    fn empty_name_is_reported() {
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("", r".+")],
        };
        let errs = cfg.validate();
        assert_eq!(errs.len(), 1);
        assert!(matches!(
            errs[0].kind,
            SmartSelectionPatternErrorKind::EmptyName
        ));
    }

    #[test]
    fn invalid_regex_is_reported() {
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("bad", r"(unclosed")],
        };
        let errs = cfg.validate();
        assert_eq!(errs.len(), 1);
        assert!(matches!(
            errs[0].kind,
            SmartSelectionPatternErrorKind::InvalidRegex { .. }
        ));
    }

    #[test]
    fn duplicate_name_is_reported() {
        let cfg = SmartSelectionConfig {
            patterns: vec![
                entry("issue-ref", r"ft-[a-z0-9]{5}"),
                entry("issue-ref", r"ft-[0-9]+"),
            ],
        };
        let errs = cfg.validate();
        // Second entry collides with first.
        assert!(
            errs.iter()
                .any(|e| matches!(e.kind, SmartSelectionPatternErrorKind::DuplicateName { .. }))
        );
    }

    #[test]
    fn collision_with_builtin_name_is_reported() {
        // Built-in display_name "url" should reject a user entry
        // named "URL" (case-insensitive).
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("URL", r"https?://.+")],
        };
        let errs = cfg.validate();
        assert!(
            errs.iter()
                .any(|e| matches!(e.kind, SmartSelectionPatternErrorKind::DuplicateName { .. })),
            "URL collides with built-in URL display_name (case-insensitive). errs={errs:?}",
        );
    }

    #[test]
    fn aggregates_multiple_errors_in_one_pass() {
        let cfg = SmartSelectionConfig {
            patterns: vec![
                entry("", r".+"),                   // empty name
                entry("bad", r"(unclosed"),         // invalid regex
                entry("issue-ref", r"ft-.+"),       // valid
                entry("issue-ref", r"alt-pattern"), // duplicate
            ],
        };
        let errs = cfg.validate();
        assert!(errs.len() >= 3, "expected ≥3 errors, got {errs:?}");
    }

    #[test]
    fn compile_round_trips_validated_patterns() {
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("issue-ref", r"ft-[a-z0-9]{5}")],
        };
        assert!(cfg.validate().is_empty());
        let compiled = cfg.compile().expect("validated patterns compile");
        assert_eq!(compiled.len(), 1);
        assert_eq!(compiled[0].name, "issue-ref");
        assert!(compiled[0].regex.is_match("ft-abcde"));
        assert!(!compiled[0].regex.is_match("nope"));
    }

    #[test]
    fn compile_returns_err_on_invalid_regex_instead_of_panicking() {
        // An operator-supplied malformed regex must surface as a recoverable
        // `Err`, never a panic (the prior `.expect()` made this a landmine for
        // any caller that compiled without validating first).
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("bad", r"(unclosed")],
        };
        assert!(cfg.compile().is_err());
    }

    // -----------------------------------------------------------------
    // br-ft-qhhb3: validate_into_result + Config::validate wiring
    // -----------------------------------------------------------------

    #[test]
    fn validate_into_result_clean_config_returns_ok() {
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("issue-ref", r"ft-[a-z0-9]{5}")],
        };
        assert!(cfg.validate_into_result().is_ok());
    }

    #[test]
    fn validate_into_result_default_config_returns_ok() {
        // Default = empty pattern list. The validate path must accept
        // an absent `[[smart_selection.patterns]]` section without
        // surfacing spurious errors.
        let cfg = SmartSelectionConfig::default();
        assert!(cfg.validate_into_result().is_ok());
    }

    #[test]
    fn validate_into_result_invalid_regex_returns_diagnostic() {
        let cfg = SmartSelectionConfig {
            patterns: vec![entry("bad", r"(unclosed")],
        };
        let err = cfg.validate_into_result().expect_err("should fail");
        assert!(err.contains("smart_selection.patterns[0]"));
        assert!(err.contains("`bad`"));
        assert!(err.contains("regex compile failed"));
    }

    #[test]
    fn validate_into_result_aggregates_multiple_errors() {
        // Two distinct issues across two entries — both should render
        // in the joined message so an operator sees them in one pass.
        let cfg = SmartSelectionConfig {
            patterns: vec![
                entry("", r".+"),            // EmptyName at idx 0
                entry("good", r"(unclosed"), // InvalidRegex at idx 1
            ],
        };
        let err = cfg.validate_into_result().expect_err("should fail");
        assert!(err.contains("smart_selection.patterns[0]"));
        assert!(err.contains("name field is empty"));
        assert!(err.contains("smart_selection.patterns[1]"));
        assert!(err.contains("regex compile failed"));
        // `; ` join keeps each diagnostic distinct.
        assert!(err.contains("; "));
    }

    #[test]
    fn validate_into_result_duplicate_name_is_reported() {
        let cfg = SmartSelectionConfig {
            patterns: vec![
                entry("issue-ref", r"ft-[a-z0-9]{5}"),
                entry("issue-ref", r"ft-[0-9]+"),
            ],
        };
        let err = cfg.validate_into_result().expect_err("should fail");
        assert!(err.contains("smart_selection.patterns[1]"));
        assert!(err.contains("collides with"));
    }

    #[test]
    fn config_validate_rejects_invalid_smart_selection_pattern() {
        // Top-level Config::validate must surface user-pattern errors
        // — that's the wiring this fix lands. Construct a Config with
        // a single invalid regex and assert validate() bubbles up.
        let mut cfg = crate::config::Config::default();
        cfg.smart_selection.patterns.push(entry("bad", r"(oops"));
        let err = cfg.validate().expect_err("invalid regex must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("smart_selection.patterns[0]"),
            "expected entry-index in error, got: {msg}"
        );
        assert!(
            msg.contains("regex compile failed"),
            "expected regex error in message, got: {msg}"
        );
    }

    #[test]
    fn config_validate_accepts_valid_smart_selection_pattern() {
        let mut cfg = crate::config::Config::default();
        cfg.smart_selection
            .patterns
            .push(entry("issue-ref", r"ft-[a-z0-9]{5}"));
        // Default Config validates clean; adding a valid user pattern
        // must not trigger a spurious error.
        cfg.validate().expect("valid config must pass");
    }

    #[test]
    fn config_validate_passes_with_empty_smart_selection_section() {
        // Operator who never sets [[smart_selection.patterns]] gets
        // a default (empty patterns) — Config::validate must not
        // surface a diagnostic in that case.
        let cfg = crate::config::Config::default();
        cfg.validate().expect("default config must pass");
    }
}

// =============================================================================
// Kitty Graphics Config
// =============================================================================

/// Runtime config for the Kitty graphics protocol surface.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KittyGraphicsConfig {
    /// Enables the Kitty graphics parser/admission path when the rollout phase permits opt-in.
    pub enable_kitty_graphics: bool,
}

impl Default for KittyGraphicsConfig {
    fn default() -> Self {
        Self {
            enable_kitty_graphics:
                crate::kitty_graphics_alt_text::kitty_graphics_enabled_by_default(),
        }
    }
}

impl KittyGraphicsConfig {
    /// Current production rollout phase for the Kitty graphics alt-text path.
    #[must_use]
    pub const fn rollout_phase() -> crate::kitty_graphics_alt_text::RolloutPhase {
        crate::kitty_graphics_alt_text::current_kitty_graphics_rollout_phase()
    }

    /// Validate the configured flag against the current rollout posture.
    pub fn validate(&self) -> Result<(), String> {
        let phase = Self::rollout_phase();
        if self.enable_kitty_graphics && !phase.is_runtime_configurable() {
            return Err(format!(
                "kitty_graphics.enable_kitty_graphics cannot be enabled while rollout_phase={} is not runtime-configurable",
                phase.label(),
            ));
        }
        Ok(())
    }
}

// =============================================================================
// Search Config
// =============================================================================

/// Default retrieval mode for search requests that do not specify one.
///
/// `fts5` selects the same lexical lane as `lexical`. Keeping this distinction
/// in the config parser leaves the CLI and MCP query contracts limited to
/// their advertised `lexical`, `semantic`, and `hybrid` values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfiguredSearchMode {
    /// Retrieve exact terms through SQLite FTS5.
    #[default]
    #[serde(rename = "fts5", alias = "lexical")]
    Lexical,
    /// Retrieve similar captured output through the embedding lane.
    Semantic,
    /// Fuse lexical and embedding results.
    Hybrid,
}

/// Configuration for 2-tier semantic search.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    /// Enable semantic search features.
    pub enabled: bool,
    /// Default query mode: "lexical" (or "fts5"), "semantic", or "hybrid".
    /// An explicit CLI or MCP mode overrides this setting.
    pub mode: ConfiguredSearchMode,
    /// Directory for model files; reranking reads a locally provisioned reranker/ bundle.
    pub models_dir: String,
    /// RRF fusion K parameter.
    pub rrf_k: u32,
    /// Two-tier blending weight for quality tier (0.0-1.0).
    pub quality_weight: f64,
    /// Quality-tier budget in milliseconds.
    pub quality_timeout_ms: u64,
    /// Restrict semantic retrieval to fast tier only.
    pub fast_only: bool,
    /// Hybrid fusion backend selector.
    pub fusion_backend: String,
    /// Enable bounded local cross-encoder reranking for lexical, semantic, and hybrid queries.
    /// Requires semantic-search build support and the local models_dir/reranker bundle.
    pub reranker_enabled: bool,
    /// Incremental document indexing settings (FrankenSearch pipeline).
    pub indexing: SearchIndexingConfig,
    /// Background daemon configuration.
    pub daemon: SearchDaemonConfig,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ConfiguredSearchMode::Lexical,
            models_dir: "~/.ft/models".into(),
            rrf_k: 60,
            quality_weight: 0.7,
            quality_timeout_ms: 200,
            fast_only: false,
            fusion_backend: "frankensearch".into(),
            reranker_enabled: false,
            indexing: SearchIndexingConfig::default(),
            daemon: SearchDaemonConfig::default(),
        }
    }
}

impl SearchConfig {
    /// Validate search configuration bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..=1.0).contains(&self.quality_weight) {
            return Err(format!(
                "search.quality_weight must be in [0.0, 1.0], got {}",
                self.quality_weight
            ));
        }
        if self.rrf_k == 0 {
            return Err("search.rrf_k must be >= 1".to_string());
        }
        if self.enabled && self.quality_timeout_ms == 0 {
            return Err(
                "search.quality_timeout_ms must be >= 1 when search is enabled".to_string(),
            );
        }
        self.indexing.validate()?;
        self.daemon.validate()?;
        self.validate_key_wiring()?;
        Ok(())
    }

    fn validate_key_wiring(&self) -> Result<(), String> {
        if self.reranker_enabled {
            if !cfg!(feature = "semantic-search") {
                return Err(
                    "search.reranker_enabled requires a build with the semantic-search feature"
                        .to_string(),
                );
            }
            if self.models_dir.trim().is_empty() {
                return Err(
                    "search.models_dir must name the local model directory when search.reranker_enabled is true"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

/// Schema version for the parsed config-key wiring inventory.
pub const CONFIG_KEY_WIRING_STATUS_SCHEMA_VERSION: u32 = 1;

/// Wiring status for a parsed configuration key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigKeyWiringStatus {
    /// The key has a named production consumer.
    Consumed,
    /// The key is parsed into `Config` but currently has no production effect.
    ParsedButUnconsumed,
}

impl ConfigKeyWiringStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Consumed => "consumed",
            Self::ParsedButUnconsumed => "parsed_but_unconsumed",
        }
    }
}

/// Machine-readable record tying a parsed config key to its effect surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ConfigKeyWiringRecord {
    pub key: &'static str,
    pub status: ConfigKeyWiringStatus,
    pub consumer: &'static str,
    pub evidence: &'static str,
    pub tracking_bead: &'static str,
    pub validation: &'static str,
}

/// Parsed config keys audited for dead-wire honesty by ft-7h5da.5.7.
pub const CONFIG_KEY_WIRING_INVENTORY: &[ConfigKeyWiringRecord] = &[
    ConfigKeyWiringRecord {
        key: "storage.recorder_max_total_mb",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "ft watch -> bootstrap_recorder_backend_with_probe -> recorder backend retention",
        evidence: "watcher_startup_configured_retention_prunes_both_backends exercises configured pruning through actual watcher bootstrap; doctor reports the same resolved budget",
        tracking_bead: "ft-y7x56",
        validation: "positive u32 MiB budget; widened to u64 before conversion; watcher restart required",
    },
    ConfigKeyWiringRecord {
        key: "storage.recorder_roll_mb",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "ft watch -> bootstrap_recorder_backend_with_probe -> append-log retention",
        evidence: "watcher_startup_configured_retention_prunes_both_backends observes real append-log rolling and pruning at the configured threshold; rusqlite uses only the total budget",
        tracking_bead: "ft-y7x56",
        validation: "positive u32 MiB threshold no greater than recorder_max_total_mb; watcher restart required",
    },
    ConfigKeyWiringRecord {
        key: "storage.recorder_max_age_hours",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "ft watch -> append-log retention -> runtime minute maintenance",
        evidence: "append_log_maintenance_expires_durable_prefix_after_reopen covers idle expiry using the persisted exact-segment seal clock",
        tracking_bead: "ft-y7x56",
        validation: "zero disables; positive values require append_log and a positive roll interval no longer than the age window; watcher restart required",
    },
    ConfigKeyWiringRecord {
        key: "storage.recorder_roll_interval_secs",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "ft watch -> append-log retention -> runtime minute maintenance",
        evidence: "append_log_timer_rolls_without_further_output_and_preserves_empty_anchor covers elapsed duration without a second append",
        tracking_bead: "ft-y7x56",
        validation: "zero disables; positive values require append_log; watcher restart required",
    },
    ConfigKeyWiringRecord {
        key: "search.models_dir",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::search::daemon::worker::EmbedWorker::with_search_config",
        evidence: "search_config_models_dir_reaches_fastembed_loader_config_ft_jl09u covers FastEmbed cache_dir propagation",
        tracking_bead: "ft-7h5da.5.7",
        validation: "accepted by Config::validate, including non-default operator paths",
    },
    ConfigKeyWiringRecord {
        key: "search.mode",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::query_contract::SearchQueryDefaults::from_search_config",
        evidence: "human CLI, robot search, and wa.search use the configured retrieval mode when the request omits mode; explicit request modes take precedence",
        tracking_bead: "ft-mgy5t2.17",
        validation: "typed config accepts lexical/fts5, semantic, and hybrid; unknown or unsupported modes fail deserialization",
    },
    ConfigKeyWiringRecord {
        key: "search.daemon.enabled",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::runtime::ObservationRuntime::spawn_search_embedding_repair_task",
        evidence: "the watcher owns a cancellable default-hash embedding repair task only when enabled",
        tracking_bead: "ft-v46vj",
        validation: "accepted for both true and false; changing worker settings requires watcher restart",
    },
    ConfigKeyWiringRecord {
        key: "search.daemon.socket_path",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "no production code binds or connects this UDS path; EmbedServer/EmbedClient are foundation types exercised only by tests",
        tracking_bead: "ft-v46vj",
        validation: "SearchDaemonConfig::validate rejects non-default values as parsed but no-effect",
    },
    ConfigKeyWiringRecord {
        key: "search.daemon.auto_spawn",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "no client-connect path spawns a search daemon, so the toggle has no production effect",
        tracking_bead: "ft-v46vj",
        validation: "SearchDaemonConfig::validate rejects non-default values as parsed but no-effect",
    },
    ConfigKeyWiringRecord {
        key: "search.daemon.worker_scan_interval_secs",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::runtime::ObservationRuntime::spawn_search_embedding_repair_task",
        evidence: "the watcher waits this interval after a complete repair scan; bounded backlog pages yield cooperatively and shutdown wakes parked scans",
        tracking_bead: "ft-v46vj",
        validation: "SearchDaemonConfig::validate accepts 1..=86400 seconds; restart required",
    },
    ConfigKeyWiringRecord {
        key: "search.daemon.worker_batch_size",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::storage::StorageHandle::repair_hash_embeddings_with_cx",
        evidence: "each repair turn scans at most this many segment IDs, loads one bounded text at a time, and yields between rows after 50 ms",
        tracking_bead: "ft-v46vj",
        validation: "SearchDaemonConfig::validate accepts 1..=256 segments; restart required",
    },
    ConfigKeyWiringRecord {
        key: "search.reranker_enabled",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "ft search, ft robot search, and wa.search -> rerank_search_results_with_cx",
        evidence: "authorized lexical and hybrid candidates are reranked by a bounded local fastembed cross-encoder; query text and original retrieval scores are preserved and model/inference failures are explicit",
        tracking_bead: "ft-vyg9y",
        validation: "SearchConfig::validate_key_wiring requires semantic-search build support and a nonempty models_dir; live searches validate the local ONNX/tokenizer bundle before inference",
    },
    ConfigKeyWiringRecord {
        key: "workflows.audit_steps",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::workflows::WorkflowRunner::with_step_auditing",
        evidence: "workflow runners honor the configured optional step audit setting while retaining durable step logs, lifecycle records, and policy/effect audit entries in both modes",
        tracking_bead: "ft-mgy5t2.17",
        validation: "accepted for true and false; changing the watcher-owned runner's step audit setting requires restart",
    },
    ConfigKeyWiringRecord {
        key: "general.workspace",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::config::Config::resolve_workspace_root",
        evidence: "resolve_workspace_root uses it when neither --workspace nor FT_WORKSPACE names a root, with the same tilde expansion and operator-symlink resolution; workspace_resolution_uses_configured_workspace_below_cli_and_env covers precedence and both transforms",
        tracking_bead: "ft-mgy5t2.17",
        validation: "Config::validate accepts an absolute or ~/ path and rejects a relative or empty one",
    },
    ConfigKeyWiringRecord {
        key: "sync.targets[].default_direction",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "ft sync run -> crate::sync::build_sync_plan",
        evidence: "the selected target supplies the direction for previews and applies; explicit push and pull override it",
        tracking_bead: "ft-mgy5t2.17",
        validation: "sync-enabled builds accept push and pull; builds without sync reject a customized direction",
    },
    ConfigKeyWiringRecord {
        key: "patterns.pack_overrides.<pack>.extra",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "merge_pack_overrides carries extra keys but apply_pack_override_to_pack reads only disabled_rules and severity_overrides",
        tracking_bead: "ft-l3m07",
        validation: "Config::validate rejects non-empty extra tables as parsed but no-effect",
    },
    ConfigKeyWiringRecord {
        key: "safety.redaction",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::policy::PolicyEngine::from_safety_config -> crate::redactor::Redactor::with_custom_patterns_and_placeholder",
        evidence: "PolicyEngine builds an owned Redactor from safety.redaction.patterns and safety.redaction.placeholder; policy_engine_wires_safety_redaction_custom_patterns_and_placeholder verifies runtime effect while enabled/redact_audit/redact_segments remain fail-closed mandatory-true",
        tracking_bead: "ft-mgy5t2.17",
        validation: "Config::validate accepts valid custom regex patterns and non-empty placeholders, rejects invalid regexes/empty placeholders, and keeps enabled/redact_audit/redact_segments=false fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "safety.capabilities.allow_control_chars",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::policy::PolicyEngine::evaluate_authorization",
        evidence: "configured false denies typed control actions and control characters embedded in SendText before approvable gates; tabs and line endings remain text",
        tracking_bead: "ft-mgy5t2.17",
        validation: "accepted for true and false; SendText without inspectable raw text fails closed when false; changing a running watcher's input capabilities requires restart",
    },
    ConfigKeyWiringRecord {
        key: "safety.capabilities.allow_arbitrary_text",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::policy::PolicyEngine::evaluate_authorization",
        evidence: "configured false permits SendText only for ActorKind::Workflow carrying a non-empty workflow execution ID; human, Robot and MCP callers cannot bypass it with an ID",
        tracking_bead: "ft-mgy5t2.17",
        validation: "accepted for true and false; independent command, prompt, reservation and control-character gates remain enforced; changing a running watcher's input capabilities requires restart",
    },
    ConfigKeyWiringRecord {
        key: "safety.capabilities.allow_non_agent_panes",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "production send paths do not consistently supply authoritative agent identity; runtime PaneCapabilities describes shell and reservation state only",
        tracking_bead: "ft-1t4o4",
        validation: "Config::validate rejects non-default values fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "safety.capabilities.confirm_dangerous_patterns",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "dangerous command handling is governed independently by safety.command_gate and cannot be bypassed with this flag",
        tracking_bead: "ft-1t4o4",
        validation: "Config::validate rejects non-default values fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "safety.reservations.default_ttl_secs",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "StorageConfig::from(&Config) -> StorageHandle reservation callers",
        evidence: "CLI, Robot, and MCP resolve an omitted reservation TTL from the configured storage policy",
        tracking_bead: "ft-mgy5t2.17",
        validation: "Config::validate enforces positive, ordered TTLs representable as signed milliseconds",
    },
    ConfigKeyWiringRecord {
        key: "safety.reservations.max_ttl_secs",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "StorageConfig::from(&Config) -> create_reservation_backend",
        evidence: "the database writer clamps every new reservation to the configured maximum before persisting expiry",
        tracking_bead: "ft-mgy5t2.17",
        validation: "Config::validate enforces positive, ordered TTLs representable as signed milliseconds",
    },
    ConfigKeyWiringRecord {
        key: "safety.reservations.conflict_behavior",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "active reservation conflicts are always denied; queue and force behavior are not implemented",
        tracking_bead: "ft-1t4o4",
        validation: "Config::validate rejects non-default values fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "safety.reservations.auto_release_on_complete",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "StorageConfig::from(&Config) -> settle_workflow_terminal_backend",
        evidence: "when enabled, the terminal settlement transaction releases active same-pane workflow reservations owned by the exact execution only on its first successful completion; failures, interruptions, and repeated completion retain reservations",
        tracking_bead: "ft-mgy5t2.17",
        validation: "accepted for true and false; the setting is captured by storage handles and changes require restart",
    },
    ConfigKeyWiringRecord {
        key: "safety.semantic_shock",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "no runtime SemanticShockResponder is wired — anomalies are never surfaced or paused",
        tracking_bead: "ft-1t4o4",
        validation: "Config::validate rejects any non-default [safety.semantic_shock] block fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "safety.approval.require_reapproval_on_failure",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "read nowhere — no effect on the approval path",
        tracking_bead: "ft-1t4o4",
        validation: "Config::validate rejects non-default values fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "ingest.backpressure_threshold",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::runtime::IngestBackpressureGate",
        evidence: "polling, vendored streaming and native capture admission sample actual writer queue depth; configured thresholds are clamped to writer capacity while persistence and retirement continue draining",
        tracking_bead: "ft-mgy5t2.17",
        validation: "Config::validate requires a positive threshold; HotReloadableConfig carries changes to the running capture gate without restarting the watcher",
    },
    ConfigKeyWiringRecord {
        key: "ingest.gap_detection",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "capture-gap recording is unconditional; disabling it is intentionally not honored to avoid silent replay-fidelity holes",
        tracking_bead: "ft-ta5as",
        validation: "Config::validate rejects non-default values fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "ingest.gap_detection_threshold_percent",
        status: ConfigKeyWiringStatus::ParsedButUnconsumed,
        consumer: "none",
        evidence: "no overlap/percentage heuristic consumes it",
        tracking_bead: "ft-ta5as",
        validation: "Config::validate rejects non-default values fail-closed",
    },
    ConfigKeyWiringRecord {
        key: "ingest.max_segment_bytes",
        status: ConfigKeyWiringStatus::Consumed,
        consumer: "crate::runtime::ObservationRuntime::spawn_persistence_task",
        evidence: "each persistence batch samples the operator limit from the hot-reload channel and applies the stricter tuning ceiling; runtime_segment_limit_preserves_gap_and_reload_semantics covers stored UTF-8 tails and explicit gaps",
        tracking_bead: "ft-mgy5t2.17",
        validation: "Config::validate accepts limits >= 1024 bytes; updates take effect at the next persistence batch",
    },
];

#[must_use]
pub const fn config_key_wiring_inventory() -> &'static [ConfigKeyWiringRecord] {
    CONFIG_KEY_WIRING_INVENTORY
}

/// Operator-facing report for `ft config validate`: one line per parsed config
/// key that currently has no production effect (ft-7h5da.5.7). These keys fail
/// closed at validate time when customized; at their defaults they are inert,
/// and this report keeps them visible instead of silently parsed.
#[must_use]
pub fn config_key_wiring_validate_report() -> Vec<String> {
    CONFIG_KEY_WIRING_INVENTORY
        .iter()
        .filter(|record| record.status == ConfigKeyWiringStatus::ParsedButUnconsumed)
        .map(|record| {
            format!(
                "{} is parsed but currently has no effect (fail-closed if customized; tracking {})",
                record.key, record.tracking_bead
            )
        })
        .collect()
}

fn parsed_but_unconsumed_config_key_message(key: &str, detail: &str) -> String {
    format!(
        "{key} is parsed but has no effect; {detail}; either wire the key to a production consumer or leave it at the default"
    )
}

/// Configuration for search indexing lifecycle and batching.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchIndexingConfig {
    /// Root directory for persisted search index artifacts.
    pub index_dir: String,
    /// Maximum on-disk index size in megabytes (0 disables size eviction).
    pub max_index_mb: u64,
    /// Time-to-live for indexed documents in days (0 disables TTL expiry).
    pub ttl_days: u64,
    /// Flush interval for batched writes.
    pub flush_interval_secs: u64,
    /// Flush threshold by pending document count.
    pub flush_docs_threshold: usize,
    /// Throughput ceiling for background indexing.
    pub max_docs_per_second: u32,
}

impl Default for SearchIndexingConfig {
    fn default() -> Self {
        Self {
            index_dir: "~/.ft/search_index".into(),
            max_index_mb: 500,
            ttl_days: 30,
            flush_interval_secs: 5,
            flush_docs_threshold: 50,
            max_docs_per_second: 100,
        }
    }
}

impl SearchIndexingConfig {
    /// Validate indexing configuration bounds.
    pub fn validate(&self) -> Result<(), String> {
        if self.flush_interval_secs == 0 {
            return Err("search.indexing.flush_interval_secs must be >= 1".to_string());
        }
        if self.flush_docs_threshold == 0 {
            return Err("search.indexing.flush_docs_threshold must be >= 1".to_string());
        }
        if self.max_docs_per_second == 0 {
            return Err("search.indexing.max_docs_per_second must be >= 1".to_string());
        }
        Ok(())
    }
}

/// Configuration for watcher-owned search index repair.
///
/// The worker repairs missing default hash embeddings for retained terminal
/// history. It does not run an ONNX model or a separate socket service.
/// Changes to these settings require a watcher restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchDaemonConfig {
    /// Enable background repair of missing default hash embeddings.
    pub enabled: bool,
    /// UDS socket path for daemon communication.
    pub socket_path: String,
    /// Auto-spawn daemon when client connects.
    pub auto_spawn: bool,
    /// Delay between complete repair scans, in seconds (1..=86400).
    /// Backlog pages use a short cooperative delay to avoid slowing backfill.
    pub worker_scan_interval_secs: u64,
    /// Maximum segment IDs scanned per turn (1..=256).
    pub worker_batch_size: usize,
}

impl Default for SearchDaemonConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socket_path: ".ft/search-daemon.sock".into(),
            auto_spawn: true,
            worker_scan_interval_secs: 30,
            worker_batch_size: 64,
        }
    }
}

impl SearchDaemonConfig {
    /// Validate bounded watcher repair and reject unsupported transport keys.
    ///
    /// Enablement, scan interval and batch size configure the runtime's repair
    /// task. Socket binding and client-triggered spawning remain separate
    /// features; non-default values for those keys fail closed.
    pub fn validate(&self) -> Result<(), String> {
        let defaults = Self::default();
        if self.socket_path != defaults.socket_path {
            return Err(parsed_but_unconsumed_config_key_message(
                "search.daemon.socket_path",
                "no production code path binds or connects this socket — there is no running search daemon",
            ));
        }
        if self.auto_spawn != defaults.auto_spawn {
            return Err(parsed_but_unconsumed_config_key_message(
                "search.daemon.auto_spawn",
                "no client-connect path spawns a search daemon, so toggling auto_spawn has no effect",
            ));
        }
        if !(1..=86_400).contains(&self.worker_scan_interval_secs) {
            return Err(
                "search.daemon.worker_scan_interval_secs must be between 1 and 86400".into(),
            );
        }
        if !(1..=crate::storage::HASH_EMBEDDING_REPAIR_BATCH_MAX).contains(&self.worker_batch_size)
        {
            return Err(format!(
                "search.daemon.worker_batch_size must be between 1 and {}",
                crate::storage::HASH_EMBEDDING_REPAIR_BATCH_MAX,
            ));
        }
        Ok(())
    }
}

// =============================================================================
// General Config
// =============================================================================

/// Log format options
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable pretty format (default for interactive use)
    #[default]
    Pretty,
    /// Machine-parseable JSON lines (for CI/E2E/ops)
    Json,
}

impl std::fmt::Display for LogFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pretty => write!(f, "pretty"),
            Self::Json => write!(f, "json"),
        }
    }
}

impl std::str::FromStr for LogFormat {
    type Err = crate::error::ConfigError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "pretty" => Ok(Self::Pretty),
            "json" => Ok(Self::Json),
            other => Err(crate::error::ConfigError::ParseError(format!(
                "invalid log format: {other} (expected 'pretty' or 'json')"
            ))),
        }
    }
}

/// General configuration settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Log level: trace, debug, info, warn, error
    pub log_level: String,

    /// Log format: pretty (human-readable) or json (machine-parseable)
    pub log_format: LogFormat,

    /// Optional log file path (supports ~ expansion)
    /// When set, logs are written to this file in addition to stderr
    pub log_file: Option<String>,

    /// Data directory path (supports ~ expansion)
    /// Default: ~/.local/share/ft (Linux) or ~/Library/Application Support/ft (macOS)
    pub data_dir: String,

    /// Default workspace root, used when neither `--workspace` nor
    /// `FT_WORKSPACE` names one (instead of the current directory). An
    /// absolute path or one starting with `~/`. It selects the workspace's
    /// state, database and socket; config discovery is unchanged.
    pub workspace: Option<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            log_level: "info".to_string(),
            log_format: LogFormat::default(),
            log_file: None,
            data_dir: default_data_dir(),
            workspace: None,
        }
    }
}

fn default_data_dir() -> String {
    // XDG on Linux, ~/Library/Application Support on macOS, %APPDATA%\ft on
    // Windows. Unix (Linux + macOS) behavior is unchanged — only the previously
    // unix-only `~/.local/share/ft` fallthrough is split so Windows no longer
    // lands data under a bogus `C:\Users\X\.local\share\ft`. ft-plp3c.
    #[cfg(target_os = "macos")]
    {
        "~/Library/Application Support/ft".to_string()
    }
    #[cfg(target_os = "windows")]
    {
        // Roaming app data (%APPDATA%) via the cross-platform `dirs` crate,
        // matching how `dirs_config_path` resolves the config dir. Absolute, so
        // `expand_tilde` leaves it untouched. Falls back to a relative dir if
        // the OS can't supply a data dir (parity with other dir resolvers).
        dirs::data_dir()
            .map(|d| d.join("ft"))
            .and_then(|p| p.to_str().map(str::to_string))
            .unwrap_or_else(|| "ft-data".to_string())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "~/.local/share/ft".to_string()
    }
}

// =============================================================================
// Ingest Config
// =============================================================================

/// Ingest pipeline configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IngestConfig {
    /// Base poll interval in milliseconds
    /// Used when panes are idle; adaptive polling may reduce this when active
    pub poll_interval_ms: u64,

    /// Minimum poll interval when active (adaptive polling lower bound)
    pub min_poll_interval_ms: u64,

    /// Maximum concurrent pane captures
    pub max_concurrent_captures: u32,

    /// Pause new captures when the storage writer queue reaches this depth.
    ///
    /// Must be positive. The runtime clamps the threshold to the actual bounded
    /// writer capacity and resumes capture below that effective threshold.
    /// Already-admitted persistence work continues draining during the pause.
    pub backpressure_threshold: u32,

    /// Enable gap detection (explicit discontinuity tracking)
    pub gap_detection: bool,

    /// Gap detection threshold: if captured text changes by more than this
    /// percentage without overlap, record a gap
    pub gap_detection_threshold_percent: u32,

    /// Maximum persisted segment size in bytes, at least 1024.
    ///
    /// The stricter of this bound and tuning.ingest.max_persist_segment_bytes
    /// applies. Oversized captures retain the newest complete UTF-8 suffix and
    /// record an explicit truncation gap.
    pub max_segment_bytes: u32,

    /// Pane filtering rules (include/exclude)
    pub panes: PaneFilterConfig,

    /// Pane priority rules (default + overrides)
    pub priorities: PanePriorityConfig,

    /// Capture budget settings (rate limits for ingest)
    pub budgets: CaptureBudgetConfig,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 200,
            min_poll_interval_ms: 50,
            max_concurrent_captures: 10,
            backpressure_threshold: 1000,
            gap_detection: true,
            gap_detection_threshold_percent: 50,
            max_segment_bytes: 65536, // 64KB
            panes: PaneFilterConfig::default(),
            priorities: PanePriorityConfig::default(),
            budgets: CaptureBudgetConfig::default(),
        }
    }
}

// =============================================================================
// Pane Filter Config
// =============================================================================

/// Pane filtering configuration for controlling which panes are observed
///
/// Precedence rules:
/// - Exclude rules are checked first and always win
/// - If include rules are empty, all panes are included by default
/// - If include rules are specified, only matching panes are included
/// - A pane must match at least one include rule (if any) AND not match any exclude rule
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PaneFilterConfig {
    /// Include rules: panes matching ANY of these are included (if list is non-empty)
    /// If empty, all panes are included by default (subject to exclude rules)
    pub include: Vec<PaneFilterRule>,

    /// Exclude rules: panes matching ANY of these are excluded
    /// Exclude rules always win over include rules
    pub exclude: Vec<PaneFilterRule>,
}

impl PaneFilterConfig {
    /// Check if a pane should be observed based on the filter rules
    ///
    /// Returns `Some(rule_id)` if the pane is excluded (with the matching rule ID),
    /// or `None` if the pane should be observed.
    #[must_use]
    pub fn check_pane(&self, domain: &str, title: &str, cwd: &str) -> Option<String> {
        // Check exclude rules first (exclude always wins)
        for rule in &self.exclude {
            if rule.matches(domain, title, cwd) {
                return Some(rule.id.clone());
            }
        }

        // If include rules are specified, pane must match at least one
        if !self.include.is_empty() {
            let matches_include = self.include.iter().any(|r| r.matches(domain, title, cwd));
            if !matches_include {
                return Some("no_include_match".to_string());
            }
        }

        // Pane should be observed
        None
    }

    /// Check if there are any active filter rules
    #[must_use]
    pub fn has_rules(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    /// Validate include/exclude rules and ensure rule IDs are unique
    /// across both lists.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for (surface, rules) in [
            ("ingest.panes.include", &self.include),
            ("ingest.panes.exclude", &self.exclude),
        ] {
            for rule in rules {
                rule.validate()?;
                if !seen.insert(rule.id.clone()) {
                    return Err(format!(
                        "Duplicate pane filter rule id in {surface}: {}",
                        rule.id
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A single pane filter rule with optional matchers for domain, title, and cwd
///
/// All specified matchers must match for the rule to apply (AND logic).
/// Use separate rules for OR logic (multiple rules in include/exclude lists).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
#[allow(clippy::unsafe_derive_deserialize)]
pub struct PaneFilterRule {
    /// Unique identifier for this rule (shown in status output)
    pub id: String,

    /// Match on domain name (exact match or glob pattern)
    /// Examples: "local", "SSH:*", "unix:*"
    pub domain: Option<String>,

    /// Match on pane title (substring or regex pattern)
    /// If starts with "re:" uses regex matching, otherwise substring match
    /// Examples: "vim", "re:^bash.*$"
    pub title: Option<String>,

    /// Match on current working directory (path prefix or glob)
    /// Examples: "/home/user/private", "/tmp/*"
    pub cwd: Option<String>,
}

impl Default for PaneFilterRule {
    fn default() -> Self {
        Self {
            id: "unnamed_rule".to_string(),
            domain: None,
            title: None,
            cwd: None,
        }
    }
}

impl PaneFilterRule {
    /// Create a new rule with the given ID
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            domain: None,
            title: None,
            cwd: None,
        }
    }

    /// Set the domain matcher
    #[must_use]
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    /// Set the title matcher
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the cwd matcher
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Check if this rule matches the given pane properties
    ///
    /// All specified matchers must match (AND logic).
    /// If no matchers are specified, the rule matches nothing.
    #[must_use]
    pub fn matches(&self, domain: &str, title: &str, cwd: &str) -> bool {
        // Rule must have at least one matcher
        if self.domain.is_none() && self.title.is_none() && self.cwd.is_none() {
            return false;
        }

        // All specified matchers must match (AND logic)
        let domain_matches = self
            .domain
            .as_ref()
            .is_none_or(|p| Self::match_glob(p, domain));
        let title_matches = self
            .title
            .as_ref()
            .is_none_or(|p| Self::match_title(p, title));
        let cwd_matches = self.cwd.as_ref().is_none_or(|p| Self::match_glob(p, cwd));

        domain_matches && title_matches && cwd_matches
    }

    /// Match using glob-style patterns (* for any, ? for single char)
    pub(crate) fn match_glob(pattern: &str, value: &str) -> bool {
        // Simple glob matching: * matches any sequence, ? matches any single char
        if !pattern.contains('*') && !pattern.contains('?') {
            // Exact match or prefix match for paths
            return value == pattern || value.starts_with(&format!("{pattern}/"));
        }

        // Convert glob to regex-ish matching
        let mut regex_pattern = String::from("^");
        for ch in pattern.chars() {
            match ch {
                '*' => regex_pattern.push_str(".*"),
                '?' => regex_pattern.push('.'),
                '.' | '+' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\' => {
                    regex_pattern.push('\\');
                    regex_pattern.push(ch);
                }
                _ => regex_pattern.push(ch),
            }
        }
        regex_pattern.push('$');

        Self::cached_regex_match(&regex_pattern, value)
    }

    /// Match title using substring or regex
    fn match_title(pattern: &str, title: &str) -> bool {
        pattern.strip_prefix("re:").map_or_else(
            || title.to_lowercase().contains(&pattern.to_lowercase()),
            |regex_pat| Self::cached_regex_match(regex_pat, title),
        )
    }

    thread_local! {
        static REGEX_CACHE: std::cell::RefCell<crate::lru_cache::LruCache<String, fancy_regex::Regex>> =
            std::cell::RefCell::new(crate::lru_cache::LruCache::new(256));
    }

    fn cached_regex_match(pattern: &str, value: &str) -> bool {
        Self::REGEX_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some(re) = cache.get(&pattern.to_string()) {
                return re.is_match(value).unwrap_or(false);
            }
            if let Ok(re) = fancy_regex::Regex::new(pattern) {
                let is_match = re.is_match(value).unwrap_or(false);
                cache.put(pattern.to_string(), re);
                return is_match;
            }
            false
        })
    }

    /// Validate that this rule has at least one matcher and all patterns are valid
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("Rule ID cannot be empty".to_string());
        }

        if self.domain.is_none() && self.title.is_none() && self.cwd.is_none() {
            return Err(format!("Rule '{}' has no matchers", self.id));
        }

        if self
            .domain
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(format!("Rule '{}' has an empty domain matcher", self.id));
        }
        if self
            .title
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(format!("Rule '{}' has an empty title matcher", self.id));
        }
        if self
            .cwd
            .as_ref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err(format!("Rule '{}' has an empty cwd matcher", self.id));
        }

        // Validate regex patterns
        if let Some(ref title) = self.title {
            if let Some(regex_pat) = title.strip_prefix("re:") {
                if fancy_regex::Regex::new(regex_pat).is_err() {
                    return Err(format!(
                        "Rule '{}' has invalid title regex: {}",
                        self.id, regex_pat
                    ));
                }
            }
        }

        Ok(())
    }
}

// =============================================================================
// Pane Priority Config
// =============================================================================

/// Pane priority configuration for capture scheduling.
///
/// Precedence rules:
/// - Rules are evaluated in order; first match wins.
/// - Lower numbers indicate higher priority.
/// - If no rule matches, `default_priority` applies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PanePriorityConfig {
    /// Default priority for panes without an override
    pub default_priority: u32,

    /// Per-pane priority overrides
    pub rules: Vec<PanePriorityRule>,
}

impl Default for PanePriorityConfig {
    fn default() -> Self {
        Self {
            default_priority: default_pane_priority_value(),
            rules: Vec::new(),
        }
    }
}

impl PanePriorityConfig {
    /// Compute the priority for a pane based on configured rules.
    #[must_use]
    pub fn priority_for_pane(&self, domain: &str, title: &str, cwd: &str) -> u32 {
        for rule in &self.rules {
            if rule.matches(domain, title, cwd) {
                return rule.priority;
            }
        }
        self.default_priority
    }

    /// Validate rules and ensure unique IDs.
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for rule in &self.rules {
            rule.validate()?;
            if !seen.insert(rule.matcher.id.clone()) {
                return Err(format!(
                    "Duplicate pane priority rule id: {}",
                    rule.matcher.id
                ));
            }
        }
        Ok(())
    }
}

/// Per-pane priority override rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PanePriorityRule {
    /// Matchers for domain/title/cwd
    #[serde(flatten)]
    pub matcher: PaneFilterRule,

    /// Priority value (lower = higher priority)
    #[serde(default = "default_pane_priority_value")]
    pub priority: u32,
}

impl Default for PanePriorityRule {
    fn default() -> Self {
        Self {
            matcher: PaneFilterRule::default(),
            priority: default_pane_priority_value(),
        }
    }
}

impl PanePriorityRule {
    /// Check if this rule matches a pane.
    #[must_use]
    pub fn matches(&self, domain: &str, title: &str, cwd: &str) -> bool {
        self.matcher.matches(domain, title, cwd)
    }

    /// Validate that this rule has a matcher and a non-empty id.
    pub fn validate(&self) -> Result<(), String> {
        self.matcher.validate()
    }
}

fn default_pane_priority_value() -> u32 {
    100
}

// =============================================================================
// Capture Budget Config
// =============================================================================

/// Capture budget configuration for ingest throttling.
///
/// A value of 0 disables the budget (unlimited).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct CaptureBudgetConfig {
    /// Maximum capture operations per second across all panes (0 = unlimited)
    pub max_captures_per_sec: u32,
    /// Maximum captured bytes per second across all panes (0 = unlimited)
    pub max_bytes_per_sec: u64,
}

// =============================================================================
// Storage Config
// =============================================================================

/// Control-plane database backend selector for `StorageHandle` (`ft.db`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlPlaneStorageBackend {
    /// Legacy `rusqlite` / bundled C SQLite engine.
    #[default]
    Rusqlite,
    /// Pure-Rust FrankenSQLite engine (`fsqlite = "=0.5.1"`).
    FrankenSqlite,
}

impl std::fmt::Display for ControlPlaneStorageBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rusqlite => write!(f, "rusqlite"),
            Self::FrankenSqlite => write!(f, "frankensqlite"),
        }
    }
}

/// Storage configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// Database file path (relative to workspace .ft dir if not absolute)
    pub db_path: String,

    /// Control-plane database engine selector (`rusqlite` or `frankensqlite`).
    #[serde(default)]
    pub control_plane_backend: ControlPlaneStorageBackend,

    /// Recorder backend selector for startup bootstrap policy. Defaults to
    /// `append_log` on Unix and `rusqlite` elsewhere; see
    /// [`RecorderBackendKind::platform_default`](crate::recorder_storage::RecorderBackendKind::platform_default).
    pub recorder_backend: crate::recorder_storage::RecorderBackendKind,

    /// Recorder byte-retention budget in MiB. Must be positive. Checkpoint
    /// holds and the newest recovery anchor can temporarily exceed this budget.
    pub recorder_max_total_mb: u32,

    /// Append-log segment rollover threshold in MiB. Must be positive and no
    /// larger than `recorder_max_total_mb`; the rusqlite backend does not roll.
    pub recorder_roll_mb: u32,

    /// Maximum age of sealed append-log segments in hours (0 = disabled).
    /// Requires append_log and a positive recorder_roll_interval_secs. Consumer
    /// checkpoints, unknown legacy ages and the newest recovery anchor can hold
    /// data longer than this window.
    pub recorder_max_age_hours: u32,

    /// Maximum nonempty active append-log duration in seconds (0 = disabled).
    /// Timer rolls and age pruning run on the watcher's minute maintenance tick.
    pub recorder_roll_interval_secs: u32,

    /// Retention period in days (0 = no retention, keep forever).
    /// This is the global fallback; tier-specific overrides take precedence.
    pub retention_days: u32,

    /// Size-based retention in megabytes (0 = no size limit)
    pub retention_max_mb: u32,

    /// Checkpoint/flush interval in seconds
    pub checkpoint_interval_secs: u32,

    /// Writer queue size (bounded for backpressure)
    pub writer_queue_size: u32,

    /// Read pool size (concurrent read connections)
    pub read_pool_size: u32,

    /// Writer-owned deferred full-text indexing. Changes require restart.
    pub fts: StorageFtsConfig,

    /// Tiered retention rules (evaluated in order; first match wins).
    /// When empty, all events use `retention_days` as a flat policy.
    pub retention_tiers: Vec<RetentionTier>,

    /// Per-pane crash-safe v2 scrollback ring cap, in megabytes.
    ///
    /// Enforced by [`crate::storage::StorageHandle`] on the active per-pane
    /// capture path after redaction and pane/history authority checks.
    ///
    /// - Omitted / default: `50` MiB (`DEFAULT_CAP_MB`).
    /// - `0`: explicitly **disabled** — no per-pane scrollback `.bin` files are
    ///   created or written, and the backend reports `Disabled` (never silently
    ///   substitutes the 50 MiB default).
    /// - `1..=1023` (`MAX_CAP_MB`): active per-pane ring capacity
    ///   (`cap_mb * 1_048_576` bytes). On reopen after a capacity change,
    ///   authenticated v2 files are rebuilt crash-safely into a sibling staged
    ///   file preserving the newest valid suffix and recording an explicit loss
    ///   marker when records are evicted; legacy v1 or corrupt files are
    ///   rejected untouched and reported unavailable.
    /// - `> 1023`: exceeds the v2 ring format ceiling (`MAX_CAP_BYTES`), so the
    ///   scrollback ring backend reports `Unavailable` before capture rather
    ///   than silently clamping.
    ///
    /// Changes require a watcher restart.
    #[serde(default = "default_scrollback_mmap_cap_mb")]
    pub scrollback_mmap_cap_mb: u32,

    /// Cold-tier storage controls. Experiments under this table are default-off.
    #[serde(default)]
    pub cold: StorageColdConfig,
}

/// Default per-pane mmap scrollback cap (50 MiB).
const fn default_scrollback_mmap_cap_mb() -> u32 {
    crate::scrollback_mmap_writer::DEFAULT_CAP_MB
}

/// Effective policy state derived from `storage.scrollback_mmap_cap_mb` before
/// capture begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollbackMmapPolicyState {
    /// Per-pane v2 scrollback ring files are active and bounded by `effective_cap_bytes`.
    Active,
    /// Explicitly disabled via `scrollback_mmap_cap_mb = 0`; no ring files are created.
    Disabled,
    /// Configured value cannot be enforced by the v2 scrollback ring backend.
    Unavailable,
}

/// Operator-facing summary of the configured per-pane scrollback ring policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollbackMmapPolicySummary {
    /// Backend identifier (`"v2_per_pane_ring"`).
    pub backend: String,
    /// Whether the configured limit is active, explicitly disabled, or unavailable.
    pub state: ScrollbackMmapPolicyState,
    /// Raw `storage.scrollback_mmap_cap_mb` value from config.
    pub configured_cap_mb: u32,
    /// Effective per-pane byte limit when `state == Active`.
    pub effective_cap_bytes: Option<u64>,
    /// Unambiguous contract for `scrollback_mmap_cap_mb = 0`.
    pub zero_behavior: String,
    /// Contract for reopening after changing the configured limit.
    pub resize_behavior: String,
    /// Contract for pre-existing files on disk.
    pub existing_file_behavior: String,
    /// Explanation when `state != Active`.
    pub reason: Option<String>,
}

impl StorageConfig {
    /// Resolve the effective per-pane scrollback ring policy from
    /// `scrollback_mmap_cap_mb` before storage capture begins.
    #[must_use]
    pub fn effective_scrollback_mmap_policy(&self) -> ScrollbackMmapPolicySummary {
        let cap_mb = self.scrollback_mmap_cap_mb;
        let max_cap_mb = crate::scrollback_mmap_writer::MAX_CAP_MB;
        let (state, effective_cap_bytes, reason) = if cap_mb == 0 {
            (
                ScrollbackMmapPolicyState::Disabled,
                None,
                Some("storage.scrollback_mmap_cap_mb = 0 explicitly disables per-pane scrollback ring files".to_string()),
            )
        } else if cap_mb > max_cap_mb {
            (
                ScrollbackMmapPolicyState::Unavailable,
                None,
                Some(format!(
                    "storage.scrollback_mmap_cap_mb = {cap_mb} exceeds v2 ring maximum of {max_cap_mb} MiB ({} bytes)",
                    crate::scrollback_mmap_writer::MAX_CAP_BYTES
                )),
            )
        } else {
            (
                ScrollbackMmapPolicyState::Active,
                Some(u64::from(cap_mb) * 1024 * 1024),
                None,
            )
        };
        ScrollbackMmapPolicySummary {
            backend: "v2_per_pane_ring".to_string(),
            state,
            configured_cap_mb: cap_mb,
            effective_cap_bytes,
            zero_behavior: "0 disables per-pane scrollback ring persistence (no .bin files created; never substitutes the 50 MiB default)".to_string(),
            resize_behavior: "changing the cap requires restart; on reopen, authenticated v2 ring files are rebuilt crash-safely keeping the newest valid suffix with an explicit loss marker if records are evicted".to_string(),
            existing_file_behavior: "authenticated v2 files matching pane identity are reused (or rebuilt on cap change); legacy v1, corrupt, symlinked, or foreign-pane files are rejected untouched and reported unavailable".to_string(),
            reason,
        }
    }
}

/// Optional deferred indexing owned by each storage writer. The default keeps
/// synchronous FTS triggers; enabling this also starts bounded catch-up work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageFtsConfig {
    pub deferred: bool,
    /// Minimum delay between catch-up turns, including while ingestion is busy.
    pub sync_interval_ms: u64,
    /// Maximum segment rows examined in one writer turn.
    pub batch_size: u32,
    /// Maximum segment content bytes examined in one writer turn.
    pub max_batch_bytes: u32,
    /// Full internal integrity checks run on activation and at this interval.
    /// Explicit verification and manual catch-up keep their own integrity checks.
    pub integrity_interval_secs: u64,
}

impl Default for StorageFtsConfig {
    fn default() -> Self {
        Self {
            deferred: false,
            sync_interval_ms: 1000,
            batch_size: 100,
            max_batch_bytes: 1024 * 1024,
            integrity_interval_secs: 300,
        }
    }
}

impl StorageFtsConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(100..=60_000).contains(&self.sync_interval_ms) {
            return Err("storage.fts.sync_interval_ms must be between 100 and 60000".to_string());
        }
        if !(1..=86_400).contains(&self.integrity_interval_secs) {
            return Err(
                "storage.fts.integrity_interval_secs must be between 1 and 86400".to_string(),
            );
        }
        crate::storage::validate_fts_sync_config(&self.sync_config())
            .map_err(|error| format!("storage.fts: {error}"))
    }

    pub(crate) fn sync_config(&self) -> crate::storage::FtsSyncConfig {
        crate::storage::FtsSyncConfig {
            batch_size: self.batch_size as usize,
            max_batch_bytes: self.max_batch_bytes as usize,
            commit_progress: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct StorageColdConfig {
    /// Default-off erasure layer for cold scrollback shards.
    pub erasure: StorageColdErasureMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StorageColdErasureMode {
    #[default]
    Off,
    Rs,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            db_path: "ft.db".to_string(),
            control_plane_backend: ControlPlaneStorageBackend::default(),
            recorder_backend: crate::recorder_storage::RecorderBackendKind::platform_default(),
            recorder_max_total_mb: 2048,
            recorder_roll_mb: 256,
            recorder_max_age_hours: 0,
            recorder_roll_interval_secs: 0,
            retention_days: 30,
            retention_max_mb: 0, // No size limit by default
            checkpoint_interval_secs: 60,
            writer_queue_size: 10000,
            read_pool_size: 4,
            fts: StorageFtsConfig::default(),
            retention_tiers: default_retention_tiers(),
            scrollback_mmap_cap_mb: default_scrollback_mmap_cap_mb(),
            cold: StorageColdConfig::default(),
        }
    }
}

/// A single retention tier rule. Tiers are evaluated in order; the first
/// matching tier determines the retention period for an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionTier {
    /// Human-readable tier name (e.g. "critical", "info-handled")
    pub name: String,

    /// Retention period in days for matching events (0 = keep forever)
    pub retention_days: u32,

    /// Match events with any of these severities. Empty = match any severity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub severities: Vec<String>,

    /// Match events with any of these event_type prefixes. Empty = match any type.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_types: Vec<String>,

    /// If Some(true), match only handled events; Some(false) = only unhandled; None = both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handled: Option<bool>,
}

/// Maximum number of ordered event-retention tiers accepted from configuration.
///
/// Cleanup evaluates every branch, so this bounds both first-match classifier
/// size and the number of count/delete operations in one maintenance pass.
pub const RETENTION_POLICY_MAX_TIERS: usize = 64;

/// Maximum combined severity and event-type filters in one retention tier.
pub const RETENTION_POLICY_MAX_FILTERS_PER_TIER: usize = 128;

/// Maximum aggregate SQLite variable cost of all retention filters.
///
/// Severity filters cost one bind; event-type prefix filters cost two binds to
/// preserve byte-exact `starts_with` semantics. The widest compiled statement
/// adds one cutoff per tier plus the fallback cutoff, one newest-active-cutoff
/// prefilter, and a batch limit, leaving headroom under SQLite's portable
/// 999-variable floor.
pub const RETENTION_POLICY_MAX_SQL_BIND_COST: usize = 896;

/// Maximum aggregate UTF-8 bytes across retention tier names and filters.
pub const RETENTION_POLICY_MAX_UTF8_BYTES: usize = 64 * 1024;

const RETENTION_POLICY_MAX_FIXED_BINDS: usize = RETENTION_POLICY_MAX_TIERS + 3;
const SQLITE_PORTABLE_VARIABLE_LIMIT: usize = 999;
const _: () = assert!(
    RETENTION_POLICY_MAX_SQL_BIND_COST + RETENTION_POLICY_MAX_FIXED_BINDS
        < SQLITE_PORTABLE_VARIABLE_LIMIT
);

/// Deterministic work counters emitted by one retention-policy compilation.
/// These are deliberately input-proportional so tests can pin the linear
/// bound without wall-clock timing assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicyCompileStats {
    /// Number of ordered tiers visited.
    pub tiers_visited: usize,
    /// Number of raw severity and event-type filters visited.
    pub filters_visited: usize,
    /// Number of filters retained after semantics-preserving deduplication.
    pub canonical_filters: usize,
    /// SQLite bind cost of the raw input policy.
    pub input_sql_bind_cost: usize,
    /// SQLite bind cost of the compiled canonical classifier.
    pub compiled_sql_bind_cost: usize,
    /// Aggregate UTF-8 bytes across tier names and filters.
    pub input_utf8_bytes: usize,
}

/// Canonical, first-match-preserving retention classifier shared by every
/// count and bounded delete batch in one cleanup pass.
///
/// Tier order, names, retention durations, and handled predicates remain
/// unchanged. Severity duplicates are compared with the same ASCII-insensitive
/// semantics as production matching; event-type duplicates remain byte-exact.
/// The generated classifier and its bind values are built once, while the
/// execution counter records cheap reuse by storage operations.
pub struct CompiledRetentionPolicy {
    tiers: Vec<RetentionTier>,
    count_sql: String,
    candidate_sql: String,
    all_branch_count_sql: String,
    all_branch_candidate_sql: String,
    bind_values: Vec<String>,
    stats: RetentionPolicyCompileStats,
    sql_execution_count: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for CompiledRetentionPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CompiledRetentionPolicy")
            .field("tiers", &self.tiers.len())
            .field("canonical_filters", &self.stats.canonical_filters)
            .field("sql_bind_cost", &self.stats.compiled_sql_bind_cost)
            .field("utf8_bytes", &self.stats.input_utf8_bytes)
            .field(
                "sql_execution_count",
                &self
                    .sql_execution_count
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish()
    }
}

impl PartialEq for CompiledRetentionPolicy {
    fn eq(&self, other: &Self) -> bool {
        self.tiers == other.tiers
    }
}

impl CompiledRetentionPolicy {
    pub(crate) fn tiers(&self) -> &[RetentionTier] {
        &self.tiers
    }

    pub(crate) fn fallback_branch_index(&self) -> usize {
        self.tiers.len()
    }

    pub(crate) fn validate_branch_index(&self, branch_index: usize) -> Result<(), String> {
        if branch_index > self.fallback_branch_index() {
            return Err(format!(
                "retention policy branch index {branch_index} exceeds fallback branch {}",
                self.fallback_branch_index()
            ));
        }
        Ok(())
    }

    pub(crate) fn count_sql(&self) -> &str {
        &self.count_sql
    }

    pub(crate) fn candidate_sql(&self) -> &str {
        &self.candidate_sql
    }

    pub(crate) fn all_branch_count_sql(&self) -> &str {
        &self.all_branch_count_sql
    }

    pub(crate) fn all_branch_candidate_sql(&self) -> &str {
        &self.all_branch_candidate_sql
    }

    pub(crate) fn bind_values(&self) -> &[String] {
        &self.bind_values
    }

    /// Return deterministic, input-proportional compilation work counters.
    #[must_use]
    pub fn stats(&self) -> RetentionPolicyCompileStats {
        self.stats
    }

    pub(crate) fn note_sql_execution(&self) {
        self.sql_execution_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn sql_execution_count(&self) -> u64 {
        self.sql_execution_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Default retention tiers: critical kept longest, info shortest.
///
/// `pub(crate)` so the runtime maintenance loop can seed its initial
/// hot-reloadable tier set before the first config reload arrives (ft-tkke8).
pub(crate) fn default_retention_tiers() -> Vec<RetentionTier> {
    vec![
        RetentionTier {
            name: "critical".to_string(),
            retention_days: 90,
            severities: vec!["critical".to_string()],
            event_types: vec![],
            handled: None,
        },
        RetentionTier {
            name: "warning".to_string(),
            retention_days: 30,
            severities: vec!["warning".to_string()],
            event_types: vec![],
            handled: None,
        },
        RetentionTier {
            name: "info".to_string(),
            retention_days: 7,
            severities: vec!["info".to_string()],
            event_types: vec![],
            handled: None,
        },
    ]
}

fn retention_policy_checked_add(
    total: &mut usize,
    amount: usize,
    description: &str,
) -> Result<(), String> {
    *total = total.checked_add(amount).ok_or_else(|| {
        format!("storage.retention_tiers {description} overflowed the platform size limit")
    })?;
    Ok(())
}

fn retention_policy_change_summary(tiers: &[RetentionTier]) -> String {
    let mut filters = 0usize;
    let mut bind_cost = 0usize;
    let mut utf8_bytes = 0usize;
    for tier in tiers {
        filters = filters.saturating_add(tier.severities.len());
        filters = filters.saturating_add(tier.event_types.len());
        bind_cost = bind_cost.saturating_add(tier.severities.len());
        bind_cost = bind_cost.saturating_add(tier.event_types.len().saturating_mul(2));
        utf8_bytes = utf8_bytes.saturating_add(tier.name.len());
        for value in tier.severities.iter().chain(&tier.event_types) {
            utf8_bytes = utf8_bytes.saturating_add(value.len());
        }
    }
    format!(
        "tiers={}, filters={filters}, bind_cost={bind_cost}, utf8_bytes={utf8_bytes}",
        tiers.len()
    )
}

fn canonical_retention_tier(
    tier: &RetentionTier,
    tier_index: usize,
) -> Result<RetentionTier, String> {
    if tier.name.trim().is_empty() {
        return Err(format!(
            "storage.retention_tiers[{tier_index}].name must not be empty"
        ));
    }

    let filter_count = tier
        .severities
        .len()
        .checked_add(tier.event_types.len())
        .ok_or_else(|| format!("storage.retention_tiers[{tier_index}] filter count overflowed"))?;
    if filter_count > RETENTION_POLICY_MAX_FILTERS_PER_TIER {
        return Err(format!(
            "storage.retention_tiers[{tier_index}] has {filter_count} filters; maximum is {RETENTION_POLICY_MAX_FILTERS_PER_TIER}"
        ));
    }

    let mut seen_severities = HashSet::with_capacity(tier.severities.len());
    let mut severities = Vec::with_capacity(tier.severities.len());
    for (filter_index, severity) in tier.severities.iter().enumerate() {
        if severity.is_empty() {
            return Err(format!(
                "storage.retention_tiers[{tier_index}].severities[{filter_index}] must not be empty"
            ));
        }
        // SQLite's built-in NOCASE collation treats U+0000 as a string
        // terminator. Accepting a NUL-bearing filter would therefore make SQL
        // classification disagree with Rust's `eq_ignore_ascii_case` for
        // bytes after the NUL. Stored severities may still contain arbitrary
        // UTF-8; the compiled predicate below includes an exact byte-length
        // guard so a normal filter cannot alias a longer stored value whose
        // prefix ends at NUL.
        if severity.contains('\0') {
            return Err(format!(
                "storage.retention_tiers[{tier_index}].severities[{filter_index}] must not contain NUL"
            ));
        }
        let canonical_key = severity.to_ascii_lowercase();
        if seen_severities.insert(canonical_key) {
            // Preserve the first operator-supplied spelling for diagnostics;
            // SQLite NOCASE and Rust eq_ignore_ascii_case retain identical
            // matching behavior.
            severities.push(severity.clone());
        }
    }

    let mut seen_event_types = HashSet::with_capacity(tier.event_types.len());
    let mut event_types = Vec::with_capacity(tier.event_types.len());
    for (filter_index, event_type) in tier.event_types.iter().enumerate() {
        if event_type.is_empty() {
            return Err(format!(
                "storage.retention_tiers[{tier_index}].event_types[{filter_index}] must not be empty; use an empty filter list for a wildcard tier"
            ));
        }
        if seen_event_types.insert(event_type.clone()) {
            event_types.push(event_type.clone());
        }
    }

    Ok(RetentionTier {
        name: tier.name.clone(),
        retention_days: tier.retention_days,
        severities,
        event_types,
        handled: tier.handled,
    })
}

fn append_compiled_retention_tier_predicate(
    sql: &mut String,
    bind_values: &mut Vec<String>,
    tier: &RetentionTier,
) {
    let mut needs_and = !tier.severities.is_empty();
    if needs_and {
        sql.push('(');
        for (index, severity) in tier.severities.iter().enumerate() {
            if index > 0 {
                sql.push_str(" OR ");
            }
            // NOCASE alone stops comparing at embedded NUL. The accepted
            // filter cannot contain NUL (validated above), and this byte-length
            // equality prevents a stored `"warning\0suffix"` from aliasing
            // the ordinary `"warning"` filter while retaining exact Rust
            // `eq_ignore_ascii_case` semantics for all accepted filters.
            sql.push_str("(length(CAST(severity AS BLOB)) = ");
            sql.push_str(&severity.len().to_string());
            sql.push_str(" AND severity = ? COLLATE NOCASE)");
            bind_values.push(severity.clone());
        }
        sql.push(')');
    }
    if !tier.event_types.is_empty() {
        if needs_and {
            sql.push_str(" AND ");
        }
        sql.push('(');
        for (index, event_type) in tier.event_types.iter().enumerate() {
            if index > 0 {
                sql.push_str(" OR ");
            }
            // Compare BLOB prefixes so SQLite measures the UTF-8 byte length
            // and does not truncate at an embedded NUL.  This is byte-exact,
            // treats %, _, and backslash as literals, and therefore matches
            // Rust's `str::starts_with` semantics for every valid UTF-8 string.
            sql.push_str(
                "substr(CAST(event_type AS BLOB), 1, length(CAST(? AS BLOB))) = \
                 CAST(? AS BLOB)",
            );
            bind_values.push(event_type.clone());
            bind_values.push(event_type.clone());
        }
        sql.push(')');
        needs_and = true;
    }
    if let Some(want_handled) = tier.handled {
        if needs_and {
            sql.push_str(" AND ");
        }
        sql.push_str(if want_handled {
            "handled_at IS NOT NULL"
        } else {
            "handled_at IS NULL"
        });
        needs_and = true;
    }
    if !needs_and {
        sql.push_str("1=1");
    }
}

pub(crate) fn compile_retention_policy_tiers(
    tiers: &[RetentionTier],
) -> Result<std::sync::Arc<CompiledRetentionPolicy>, String> {
    if tiers.len() > RETENTION_POLICY_MAX_TIERS {
        return Err(format!(
            "storage.retention_tiers has {} tiers; maximum is {RETENTION_POLICY_MAX_TIERS}",
            tiers.len()
        ));
    }

    let mut filters_visited = 0usize;
    let mut input_sql_bind_cost = 0usize;
    let mut input_utf8_bytes = 0usize;
    let mut canonical_tiers = Vec::with_capacity(tiers.len());
    for (tier_index, tier) in tiers.iter().enumerate() {
        let filter_count = tier
            .severities
            .len()
            .checked_add(tier.event_types.len())
            .ok_or_else(|| {
                format!("storage.retention_tiers[{tier_index}] filter count overflowed")
            })?;
        retention_policy_checked_add(&mut filters_visited, filter_count, "filter count")?;
        retention_policy_checked_add(
            &mut input_sql_bind_cost,
            tier.severities.len(),
            "SQL bind cost",
        )?;
        retention_policy_checked_add(
            &mut input_sql_bind_cost,
            tier.event_types.len().checked_mul(2).ok_or_else(|| {
                format!("storage.retention_tiers[{tier_index}] event bind cost overflowed")
            })?,
            "SQL bind cost",
        )?;
        retention_policy_checked_add(&mut input_utf8_bytes, tier.name.len(), "UTF-8 byte count")?;
        for value in tier.severities.iter().chain(&tier.event_types) {
            retention_policy_checked_add(&mut input_utf8_bytes, value.len(), "UTF-8 byte count")?;
        }

        canonical_tiers.push(canonical_retention_tier(tier, tier_index)?);
    }

    if input_sql_bind_cost > RETENTION_POLICY_MAX_SQL_BIND_COST {
        return Err(format!(
            "storage.retention_tiers requires {input_sql_bind_cost} filter SQL binds; maximum is {RETENTION_POLICY_MAX_SQL_BIND_COST}"
        ));
    }
    if input_utf8_bytes > RETENTION_POLICY_MAX_UTF8_BYTES {
        return Err(format!(
            "storage.retention_tiers contains {input_utf8_bytes} UTF-8 bytes; maximum is {RETENTION_POLICY_MAX_UTF8_BYTES}"
        ));
    }

    let canonical_filters = canonical_tiers
        .iter()
        .map(|tier| tier.severities.len() + tier.event_types.len())
        .sum();
    let mut bind_values = Vec::with_capacity(input_sql_bind_cost);
    let classification_sql = if canonical_tiers.is_empty() {
        "0".to_string()
    } else {
        let mut sql = String::from("CASE");
        for (branch_index, tier) in canonical_tiers.iter().enumerate() {
            sql.push_str(" WHEN (");
            append_compiled_retention_tier_predicate(&mut sql, &mut bind_values, tier);
            sql.push_str(") THEN ");
            sql.push_str(&branch_index.to_string());
        }
        sql.push_str(" ELSE ");
        sql.push_str(&canonical_tiers.len().to_string());
        sql.push_str(" END");
        sql
    };

    let count_sql = format!(
        "SELECT COUNT(*) FROM events \
         WHERE detected_at < ? AND delivery_lease_token IS NULL \
         AND ({classification_sql}) = ?"
    );
    let candidate_sql = format!(
        "SELECT id FROM events WHERE detected_at < ? \
         AND ({classification_sql}) = ?"
    );
    let classified_sql = format!(
        "SELECT id, detected_at, ({classification_sql}) AS retention_branch \
         FROM events WHERE delivery_lease_token IS NULL AND detected_at < ?"
    );
    let mut cutoff_case_sql = String::from("CASE retention_branch");
    for branch_index in 0..=canonical_tiers.len() {
        cutoff_case_sql.push_str(" WHEN ");
        cutoff_case_sql.push_str(&branch_index.to_string());
        cutoff_case_sql.push_str(" THEN ?");
    }
    cutoff_case_sql.push_str(" END");
    let all_branch_count_sql = format!(
        "SELECT retention_branch, COUNT(*) FROM ({classified_sql}) \
         WHERE detected_at < ({cutoff_case_sql}) \
         GROUP BY retention_branch ORDER BY retention_branch ASC"
    );
    let all_branch_candidate_sql = format!(
        "SELECT id, retention_branch FROM ({classified_sql}) \
         WHERE detected_at < ({cutoff_case_sql}) \
         ORDER BY id ASC LIMIT ?"
    );
    let compiled_sql_bind_cost = bind_values.len();
    debug_assert!(compiled_sql_bind_cost <= input_sql_bind_cost);

    Ok(std::sync::Arc::new(CompiledRetentionPolicy {
        tiers: canonical_tiers,
        count_sql,
        candidate_sql,
        all_branch_count_sql,
        all_branch_candidate_sql,
        bind_values,
        stats: RetentionPolicyCompileStats {
            tiers_visited: tiers.len(),
            filters_visited,
            canonical_filters,
            input_sql_bind_cost,
            compiled_sql_bind_cost,
            input_utf8_bytes,
        },
        sql_execution_count: std::sync::atomic::AtomicU64::new(0),
    }))
}

impl StorageConfig {
    /// Validate recorder limits and resolve the policies used by watcher
    /// startup and diagnostics, without opening either storage backend.
    pub fn recorder_retention_policies(
        &self,
    ) -> Result<
        (
            crate::recorder_storage::AppendLogRetention,
            crate::recorder_storage::RusqliteRetention,
        ),
        String,
    > {
        if self.recorder_max_total_mb == 0 {
            return Err("storage.recorder_max_total_mb must be >= 1 MiB".to_string());
        }
        if self.recorder_roll_mb == 0 {
            return Err("storage.recorder_roll_mb must be >= 1 MiB".to_string());
        }
        if self.recorder_roll_mb > self.recorder_max_total_mb {
            return Err(
                "storage.recorder_roll_mb must be <= storage.recorder_max_total_mb".to_string(),
            );
        }
        if (self.recorder_max_age_hours != 0 || self.recorder_roll_interval_secs != 0)
            && self.recorder_backend != crate::recorder_storage::RecorderBackendKind::AppendLog
        {
            return Err(
                "storage.recorder_max_age_hours and storage.recorder_roll_interval_secs require recorder_backend = append_log".to_string(),
            );
        }
        if self.recorder_max_age_hours != 0
            && (self.recorder_roll_interval_secs == 0
                || u64::from(self.recorder_roll_interval_secs)
                    > u64::from(self.recorder_max_age_hours) * 3600)
        {
            return Err(
                "storage.recorder_roll_interval_secs must be positive and no longer than storage.recorder_max_age_hours when age retention is enabled".to_string(),
            );
        }

        // Widen before converting units: every u32 MiB value fits in u64 bytes.
        let max_total_bytes = u64::from(self.recorder_max_total_mb) * 1024 * 1024;
        let roll_at_bytes = u64::from(self.recorder_roll_mb) * 1024 * 1024;
        Ok((
            crate::recorder_storage::AppendLogRetention {
                max_total_bytes,
                roll_at_bytes,
                max_age_ms: (self.recorder_max_age_hours != 0)
                    .then(|| u64::from(self.recorder_max_age_hours) * 3_600_000),
                roll_after_ms: (self.recorder_roll_interval_secs != 0)
                    .then(|| u64::from(self.recorder_roll_interval_secs) * 1000),
            },
            crate::recorder_storage::RusqliteRetention { max_total_bytes },
        ))
    }

    /// Resolve the configured recorder backend without performing any I/O.
    pub fn recorder_backend_selection(
        &self,
    ) -> Result<
        crate::recorder_storage::RecorderBackendSelection,
        crate::recorder_storage::RecorderBackendSelectionError,
    > {
        crate::recorder_storage::select_recorder_backend(self.recorder_backend)
    }

    /// Resolve the retention period (in days) for an event based on tier rules.
    ///
    /// Tiers are evaluated in order; the first match wins. If no tier matches,
    /// falls back to the global `retention_days`. Returns 0 for "keep forever".
    pub fn resolve_retention_days(&self, severity: &str, event_type: &str, handled: bool) -> u32 {
        for tier in &self.retention_tiers {
            if tier_matches(tier, severity, event_type, handled) {
                return tier.retention_days;
            }
        }
        self.retention_days
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.writer_queue_size == 0 {
            return Err("storage.writer_queue_size must be >= 1".to_string());
        }

        self.fts.validate()?;

        self.recorder_backend_selection()
            .map_err(|error| error.to_string())?;
        #[cfg(not(feature = "frankensqlite-backend"))]
        if self.control_plane_backend == ControlPlaneStorageBackend::FrankenSqlite {
            return Err(
                "storage.control_plane_backend = frankensqlite is unavailable: build with --features frankensqlite-backend".to_string(),
            );
        }
        self.recorder_retention_policies()?;

        // br-ft-at5kq: reject db_path that can redirect runtime state
        // outside the workspace .ft directory. The env var override is
        // an operator-controlled escape hatch — a workspace-local
        // ft.toml in an untrusted checkout cannot set env vars, so the
        // attack surface (untrusted config redirecting SQLite writes
        // to an arbitrary user-writable path) is closed.
        let allow_outside = db_path_outside_workspace_allowed();
        check_db_path_workspace_safety(&self.db_path, allow_outside)?;

        // Compile as part of validation so every accepted configuration is
        // guaranteed to fit the portable SQLite statement envelope. Cleanup
        // compiles once more when it creates the reusable execution plan.
        self.compile_retention_policy()?;

        Ok(())
    }

    /// Validate and compile the ordered event-retention tiers into a reusable
    /// first-match SQL classifier.
    ///
    /// # Errors
    ///
    /// Returns a validation error when a configured tier is malformed or the
    /// policy exceeds a documented tier, filter, bind, or byte bound.
    pub fn compile_retention_policy(
        &self,
    ) -> Result<std::sync::Arc<CompiledRetentionPolicy>, String> {
        compile_retention_policy_tiers(&self.retention_tiers)
    }
}

/// br-ft-at5kq: check whether `storage.db_path` is contained to the
/// workspace `.ft` directory. Returns `Err` for absolute paths and
/// paths containing `..` segments unless `allow_outside` is true.
///
/// Hoisted out of [`StorageConfig::validate`] so unit tests can
/// exercise both override states without touching `std::env::set_var`
/// (which is `unsafe` in Rust 2024 + races between concurrent tests
/// in the same process).
pub(crate) fn check_db_path_workspace_safety(
    db_path: &str,
    allow_outside: bool,
) -> Result<(), String> {
    if allow_outside {
        return Ok(());
    }
    let trimmed = db_path.trim();
    if trimmed.is_empty() {
        return Err(
            "storage.db_path must not be empty; default is 'ft.db' (relative to workspace .ft)"
                .to_string(),
        );
    }
    let path = std::path::Path::new(trimmed);
    if path_escapes_join_base(path) {
        return Err(format!(
            "storage.db_path '{trimmed}' must be relative to the workspace .ft directory; \
             absolute paths can redirect runtime state outside the workspace. Set \
             FT_ALLOW_DB_PATH_OUTSIDE_WORKSPACE=1 to override (operator-only escape hatch).",
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(format!(
            "storage.db_path '{trimmed}' must not contain '..' segments; \
             path traversal can redirect runtime state outside the workspace .ft directory. \
             Set FT_ALLOW_DB_PATH_OUTSIDE_WORKSPACE=1 to override (operator-only escape hatch).",
        ));
    }
    Ok(())
}

/// True when `path` joined to a base directory does not stay under it: an
/// absolute path, or on Windows a root-relative path (`\tmp\x`) or a
/// drive-relative one (`C:x`). `Path::is_absolute` is false for the last two,
/// but `Path::join` replaces all of the base but its drive for the first and
/// all of it for the second. On Unix this is `Path::is_absolute`.
fn path_escapes_join_base(path: &Path) -> bool {
    path.is_absolute()
        || path.has_root()
        || matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        )
}

/// br-ft-at5kq: env-var escape hatch for the workspace-containment
/// check. Operator sets `FT_ALLOW_DB_PATH_OUTSIDE_WORKSPACE=1` (or
/// `true`) to opt out — the env decision lives in this module so
/// tests can inject the bool directly via
/// [`check_db_path_workspace_safety`] without touching the
/// process-global env.
fn db_path_outside_workspace_allowed() -> bool {
    std::env::var("FT_ALLOW_DB_PATH_OUTSIDE_WORKSPACE")
        .map(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

/// Check whether a single tier matches the given event attributes.
fn tier_matches(tier: &RetentionTier, severity: &str, event_type: &str, handled: bool) -> bool {
    // Severity filter
    if !tier.severities.is_empty()
        && !tier
            .severities
            .iter()
            .any(|s| s.eq_ignore_ascii_case(severity))
    {
        return false;
    }

    // Event type prefix filter
    if !tier.event_types.is_empty()
        && !tier
            .event_types
            .iter()
            .any(|prefix| event_type.starts_with(prefix.as_str()))
    {
        return false;
    }

    // Handled filter
    if let Some(want_handled) = tier.handled {
        if want_handled != handled {
            return false;
        }
    }

    true
}

// =============================================================================
// Backup Config
// =============================================================================

/// Backup configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BackupConfig {
    /// Scheduled backups configuration
    pub scheduled: ScheduledBackupConfig,
}

/// Scheduled backup configuration
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduledBackupConfig {
    /// Enable scheduled backups
    pub enabled: bool,
    /// Schedule string (hourly, daily, weekly, or 5-field cron)
    pub schedule: String,
    /// Retention period in days (0 = keep forever)
    pub retention_days: u32,
    /// Maximum backups to retain (0 = unlimited)
    pub max_backups: u32,
    /// Destination root directory for backups (optional)
    pub destination: Option<String>,
    /// Enable compression (if supported)
    pub compress: bool,
    /// Metadata-only mode (skip expensive verification)
    pub metadata_only: bool,
    /// Notify on failures
    pub notify_on_failure: bool,
    /// Notify on successes
    pub notify_on_success: bool,
}

impl Default for ScheduledBackupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: "daily".to_string(),
            retention_days: 30,
            max_backups: 10,
            destination: None,
            compress: false,
            metadata_only: false,
            notify_on_failure: true,
            notify_on_success: false,
        }
    }
}

// =============================================================================
// Sync Config
// =============================================================================

/// Sync direction for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SyncDirection {
    /// Push local data to target (default)
    #[default]
    Push,
    /// Pull data from target to local
    Pull,
}

/// Sync configuration (asupersync).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// Enable sync feature (gated, default false)
    pub enabled: bool,
    /// Require explicit confirmation before any write
    pub require_confirmation: bool,
    /// Allow overwriting existing files (default false)
    pub allow_overwrite: bool,
    /// Allow syncing the wa binary
    pub allow_binary: bool,
    /// Allow syncing ft config directory
    pub allow_config: bool,
    /// Allow syncing exported DB snapshots (never live DB)
    pub allow_snapshots: bool,
    /// Explicit allowlist paths (globs supported)
    pub allow_paths: Vec<String>,
    /// Explicit denylist paths (globs supported)
    pub deny_paths: Vec<String>,
    /// Named sync targets
    pub targets: Vec<SyncTargetConfig>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            require_confirmation: true,
            allow_overwrite: false,
            allow_binary: false,
            allow_config: true,
            allow_snapshots: true,
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            targets: Vec::new(),
        }
    }
}

impl SyncConfig {
    fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for target in &self.targets {
            if target.name.trim().is_empty() {
                return Err("sync.targets entries must have a non-empty name".to_string());
            }
            if !seen.insert(target.name.trim().to_string()) {
                return Err(format!(
                    "sync.targets contains duplicate name '{}'",
                    target.name
                ));
            }
            if target.endpoint.trim().is_empty() {
                return Err(format!(
                    "sync.targets '{}' must define a non-empty endpoint",
                    target.name
                ));
            }
            if target.root.trim().is_empty() {
                return Err(format!(
                    "sync.targets '{}' must define a non-empty root path",
                    target.name
                ));
            }
        }
        Ok(())
    }
}

/// Per-target sync configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncTargetConfig {
    /// Unique target name
    pub name: String,
    /// Transport identifier (e.g., "ssh")
    pub transport: String,
    /// Endpoint (e.g., "user@host" or "ssh://user@host")
    pub endpoint: String,
    /// Remote root path for sync payloads
    pub root: String,
    /// Default direction for sync operations
    pub default_direction: SyncDirection,
    /// Optional per-target override for binary sync
    pub allow_binary: Option<bool>,
    /// Optional per-target override for config sync
    pub allow_config: Option<bool>,
    /// Optional per-target override for snapshots sync
    pub allow_snapshots: Option<bool>,
}

impl Default for SyncTargetConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            transport: "ssh".to_string(),
            endpoint: String::new(),
            root: String::new(),
            default_direction: SyncDirection::default(),
            allow_binary: None,
            allow_config: None,
            allow_snapshots: None,
        }
    }
}

// =============================================================================
// Distributed Config
// =============================================================================

/// Authentication mode for distributed connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DistributedAuthMode {
    /// Shared token authentication
    #[default]
    #[serde(rename = "token")]
    Token,
    /// Mutual TLS client authentication
    #[serde(rename = "mtls")]
    Mtls,
    /// Token + mTLS
    #[serde(rename = "token+mtls")]
    TokenAndMtls,
}

impl DistributedAuthMode {
    #[must_use]
    pub const fn requires_token(self) -> bool {
        matches!(self, Self::Token | Self::TokenAndMtls)
    }

    #[must_use]
    pub const fn requires_mtls(self) -> bool {
        matches!(self, Self::Mtls | Self::TokenAndMtls)
    }
}

/// TLS settings for distributed mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DistributedTlsConfig {
    /// Enable TLS for agent ↔ aggregator connections
    pub enabled: bool,
    /// Server certificate path (PEM)
    pub cert_path: Option<String>,
    /// Server private key path (PEM)
    pub key_path: Option<String>,
    /// Optional client CA bundle for mTLS
    pub client_ca_path: Option<String>,
    /// Minimum TLS version (e.g., "1.2")
    pub min_tls_version: String,
}

impl Default for DistributedTlsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cert_path: None,
            key_path: None,
            client_ca_path: None,
            min_tls_version: "1.2".to_string(),
        }
    }
}

/// Distributed mode configuration (agent ↔ aggregator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DistributedConfig {
    /// Enable distributed mode
    pub enabled: bool,
    /// Bind address for the aggregator listener
    pub bind_addr: String,
    /// Allow plaintext connections (dangerous)
    pub allow_insecure: bool,
    /// Require TLS when binding to non-loopback interfaces
    pub require_tls_for_non_loopback: bool,
    /// Authentication mode
    pub auth_mode: DistributedAuthMode,
    /// Shared token (inline; discouraged for long-lived deployments)
    pub token: Option<String>,
    /// Load token from environment variable (recommended)
    pub token_env: Option<String>,
    /// Load token from file path (recommended)
    pub token_path: Option<String>,
    /// Optional allowlist of agent identifiers
    pub allow_agent_ids: Vec<String>,
    /// TLS configuration
    pub tls: DistributedTlsConfig,
}

impl Default for DistributedConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: "127.0.0.1:4141".to_string(),
            allow_insecure: false,
            require_tls_for_non_loopback: true,
            auth_mode: DistributedAuthMode::default(),
            token: None,
            token_env: None,
            token_path: None,
            allow_agent_ids: Vec::new(),
            tls: DistributedTlsConfig::default(),
        }
    }
}

impl DistributedConfig {
    fn validate(
        &self,
        wire_limits: crate::wire_protocol::WireProtocolLimits,
    ) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }

        let bind_addr = self.bind_addr.trim();
        if bind_addr.is_empty() {
            return Err("distributed.bind_addr must not be empty".to_string());
        }

        let is_loopback = bind_addr_is_loopback(bind_addr)?;

        if self.require_tls_for_non_loopback
            && !is_loopback
            && !self.tls.enabled
            && !self.allow_insecure
        {
            return Err(
                "distributed.tls.enabled must be true for non-loopback binds (or set distributed.allow_insecure = true)"
                    .to_string(),
            );
        }

        if self.tls.enabled {
            let cert_path = self.tls.cert_path.as_deref().unwrap_or("").trim();
            if cert_path.is_empty() {
                return Err("distributed.tls.cert_path must be set when TLS is enabled".to_string());
            }
            let key_path = self.tls.key_path.as_deref().unwrap_or("").trim();
            if key_path.is_empty() {
                return Err("distributed.tls.key_path must be set when TLS is enabled".to_string());
            }
        }

        if self.auth_mode.requires_token() {
            let token_inline = self.token.as_deref().unwrap_or("").trim();
            let token_env = self.token_env.as_deref().unwrap_or("").trim();
            let token_path = self.token_path.as_deref().unwrap_or("").trim();

            let mut sources = 0;
            if !token_inline.is_empty() {
                sources += 1;
            }
            if !token_env.is_empty() {
                sources += 1;
            }
            if !token_path.is_empty() {
                sources += 1;
            }

            match sources {
                0 => {
                    return Err("distributed.token_env or distributed.token_path (or distributed.token) must be set when auth_mode includes token".to_string());
                }
                1 => {}
                _ => {
                    return Err(
                        "distributed token source is ambiguous: set exactly one of distributed.token, distributed.token_env, distributed.token_path".to_string(),
                    );
                }
            }
        }

        if self.auth_mode.requires_mtls() {
            if !self.tls.enabled {
                return Err(
                    "distributed.tls.enabled must be true when auth_mode includes mtls".to_string(),
                );
            }
            let ca_path = self.tls.client_ca_path.as_deref().unwrap_or("").trim();
            if ca_path.is_empty() {
                return Err(
                    "distributed.tls.client_ca_path must be set when auth_mode includes mtls"
                        .to_string(),
                );
            }
        }

        let mut seen_agent_ids = HashSet::new();
        for agent_id in &self.allow_agent_ids {
            let trimmed = agent_id.trim();
            if trimmed.is_empty() {
                return Err("distributed.allow_agent_ids entries must be non-empty".to_string());
            }
            crate::wire_protocol::validate_sender_identity_with_limits(trimmed, wire_limits)
                .map_err(|err| {
                    format!("distributed.allow_agent_ids contains invalid entry '{trimmed}': {err}")
                })?;

            let normalized = trimmed.to_ascii_lowercase();
            if !seen_agent_ids.insert(normalized) {
                return Err(format!(
                    "distributed.allow_agent_ids contains duplicate entry '{trimmed}' after normalization"
                ));
            }
        }

        Ok(())
    }
}

// =============================================================================
// Patterns Config
// =============================================================================

/// Pattern detection configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PatternsConfig {
    /// Enabled pattern packs (order matters for overrides)
    /// Format: `builtin:<name>` or `file:<path>`
    pub packs: Vec<String>,

    /// Per-pack configuration overrides
    /// Key: pack name, Value: pack-specific settings
    pub pack_overrides: HashMap<String, PackOverride>,

    /// Enable quick-reject optimization (memchr-based pre-filtering)
    pub quick_reject_enabled: bool,

    /// Enable auto-discovery of user pattern packs from config directory.
    pub user_packs_enabled: bool,

    /// Override user patterns directory (default: ~/.config/wa/patterns/).
    pub user_packs_dir: Option<String>,
}

impl Default for PatternsConfig {
    fn default() -> Self {
        Self {
            packs: vec![
                "builtin:core".to_string(),
                "builtin:codex".to_string(),
                "builtin:claude_code".to_string(),
                "builtin:gemini".to_string(),
                "builtin:wezterm".to_string(),
            ],
            pack_overrides: HashMap::new(),
            // ft-ui1xn (round-9): the Bloom `quick_reject` prefilter is net-negative on
            // realistic no-match-dominant capture deltas — it does ~15 SipHash window-hashes/byte
            // + 32 memchr sweeps to avoid one exact Aho-Corasick pass that is already built and
            // does zero hashing. Round-9 B0-correction (ft-zhj63) attributes 22.76% of fleet
            // detection self-time to it; the realistic `detect_with_context` A/B (cv≤5%, incl. the
            // match-present case) measured ac_direct +35.67% faster, byte-equivalent (a Bloom
            // filter has no false negatives, so disabling it never changes detection output). The
            // production engine is built via `from_config_with_root`, so this is the production
            // default. It remains a per-config opt-in lever for any future pack with thousands of
            // anchors where the prefilter could pay for itself.
            quick_reject_enabled: false,
            user_packs_enabled: true,
            user_packs_dir: None,
        }
    }
}

impl PatternsConfig {
    /// Resolve the user patterns directory.
    pub fn resolved_user_packs_dir(&self) -> Option<PathBuf> {
        if let Some(ref explicit) = self.user_packs_dir {
            return Some(expand_tilde(explicit));
        }
        dirs_config_path().map(|d| d.join("patterns"))
    }
}

/// Per-pack configuration override
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PackOverride {
    /// Disable specific rules by ID
    pub disabled_rules: Vec<String>,

    /// Override severity for specific rules
    pub severity_overrides: HashMap<String, String>,

    /// Additional pack-specific settings (extensible)
    pub extra: HashMap<String, toml::Value>,
}

// =============================================================================
// Compaction Prompt Config
// =============================================================================

/// Default prompt for Claude Code agents after compaction.
pub const DEFAULT_COMPACTION_PROMPT_CLAUDE_CODE: &str =
    "Reread AGENTS.md so it's still fresh in your mind.\n";

/// Default prompt for Codex CLI agents after compaction.
pub const DEFAULT_COMPACTION_PROMPT_CODEX: &str =
    "Please re-read AGENTS.md and any key project context files.\n";

/// Default prompt for Gemini CLI agents after compaction.
pub const DEFAULT_COMPACTION_PROMPT_GEMINI: &str =
    "Please re-examine AGENTS.md and project context.\n";

/// Default prompt for unknown agents after compaction.
pub const DEFAULT_COMPACTION_PROMPT_UNKNOWN: &str =
    "Please review the project context files (AGENTS.md, README.md).\n";

const COMPACTION_PROMPT_TOKENS: [&str; 5] = [
    "agent_type",
    "pane_id",
    "pane_domain",
    "pane_title",
    "pane_cwd",
];

/// Per-project/pane-matching prompt override.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CompactionPromptOverride {
    /// Pane-matching rule for selecting this override
    #[serde(flatten)]
    pub rule: PaneFilterRule,

    /// Prompt template to use when the rule matches
    pub prompt: String,
}

impl CompactionPromptOverride {
    /// Validate the override rule and prompt.
    pub fn validate(&self) -> Result<(), String> {
        self.rule
            .validate()
            .map_err(|e| format!("compaction_prompts override invalid: {e}"))?;
        if self.prompt.trim().is_empty() {
            return Err(format!(
                "compaction_prompts override '{}' has empty prompt",
                self.rule.id
            ));
        }
        validate_compaction_prompt_template(&self.prompt)?;
        Ok(())
    }
}

/// Prompt templates for the handle_compaction workflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionPromptConfig {
    /// Global default prompt template.
    pub default: String,

    /// Maximum total prompt length (characters).
    pub max_prompt_len: u32,

    /// Maximum length of any embedded snippet value.
    pub max_snippet_len: u32,

    /// Per-agent prompt overrides (keys: codex, claude_code, gemini, unknown).
    pub by_agent: HashMap<String, String>,

    /// Per-pane prompt overrides (keyed by pane_id).
    pub by_pane: HashMap<u64, String>,

    /// Per-project/path prompt overrides (first match wins).
    pub by_project: Vec<CompactionPromptOverride>,
}

impl Default for CompactionPromptConfig {
    fn default() -> Self {
        let mut by_agent = HashMap::new();
        by_agent.insert(
            "claude_code".to_string(),
            DEFAULT_COMPACTION_PROMPT_CLAUDE_CODE.to_string(),
        );
        by_agent.insert(
            "codex".to_string(),
            DEFAULT_COMPACTION_PROMPT_CODEX.to_string(),
        );
        by_agent.insert(
            "gemini".to_string(),
            DEFAULT_COMPACTION_PROMPT_GEMINI.to_string(),
        );
        by_agent.insert(
            "unknown".to_string(),
            DEFAULT_COMPACTION_PROMPT_UNKNOWN.to_string(),
        );

        Self {
            default: DEFAULT_COMPACTION_PROMPT_UNKNOWN.to_string(),
            max_prompt_len: 2000,
            max_snippet_len: 400,
            by_agent,
            by_pane: HashMap::new(),
            by_project: Vec::new(),
        }
    }
}

impl CompactionPromptConfig {
    /// Validate compaction prompt configuration.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_prompt_len == 0 {
            return Err("workflows.compaction_prompts.max_prompt_len must be >= 1".to_string());
        }
        if self.max_snippet_len == 0 {
            return Err("workflows.compaction_prompts.max_snippet_len must be >= 1".to_string());
        }
        if self.default.trim().is_empty() {
            return Err("workflows.compaction_prompts.default must not be empty".to_string());
        }
        validate_compaction_prompt_template(&self.default)?;

        for (agent, prompt) in &self.by_agent {
            if !is_valid_agent_key(agent) {
                return Err(format!(
                    "workflows.compaction_prompts.by_agent has invalid key: {agent}"
                ));
            }
            if prompt.trim().is_empty() {
                return Err(format!(
                    "workflows.compaction_prompts.by_agent.{agent} must not be empty"
                ));
            }
            validate_compaction_prompt_template(prompt)?;
        }

        for (pane_id, prompt) in &self.by_pane {
            if prompt.trim().is_empty() {
                return Err(format!(
                    "workflows.compaction_prompts.by_pane.{pane_id} must not be empty"
                ));
            }
            validate_compaction_prompt_template(prompt)?;
        }

        for override_item in &self.by_project {
            override_item.validate()?;
        }

        Ok(())
    }
}

fn is_valid_agent_key(key: &str) -> bool {
    matches!(key, "codex" | "claude_code" | "gemini" | "unknown")
}

fn validate_compaction_prompt_template(template: &str) -> Result<(), String> {
    for token in extract_prompt_placeholders(template)? {
        if !COMPACTION_PROMPT_TOKENS.contains(&token.as_str()) {
            return Err(format!(
                "Unknown placeholder '{{{{{token}}}}}' in compaction prompt template"
            ));
        }
    }
    Ok(())
}

fn extract_prompt_placeholders(template: &str) -> Result<Vec<String>, String> {
    let mut placeholders = Vec::new();
    let mut cursor = template;

    while let Some(start) = cursor.find("{{") {
        let after_start = &cursor[start + 2..];
        let Some(end) = after_start.find("}}") else {
            return Err("Unterminated '{{' in compaction prompt template".to_string());
        };

        let placeholder_name = after_start[..end].trim();
        if placeholder_name.is_empty() {
            return Err("Empty placeholder in compaction prompt template".to_string());
        }

        placeholders.push(placeholder_name.to_string());
        cursor = &after_start[end + 2..];
    }

    Ok(placeholders)
}

// =============================================================================
// Workflows Config
// =============================================================================

/// Workflow execution configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowsConfig {
    /// Enabled workflows (by name). Empty means all built-in workflows.
    pub enabled: Vec<String>,

    /// Workflows that can auto-run on event detection
    pub auto_run_allowlist: Vec<String>,

    /// Workflows that are blocked from auto-running
    pub auto_run_denylist: Vec<String>,

    /// Maximum concurrent workflow executions
    pub max_concurrent: u32,

    /// Default step timeout in milliseconds
    pub default_step_timeout_ms: u64,

    /// Record optional step-level entries in the action audit log. Durable
    /// workflow step logs and lifecycle/policy/effect audits remain mandatory.
    /// Changes require a watcher restart.
    pub audit_steps: bool,

    /// Prompt templates for handle_compaction
    pub compaction_prompts: CompactionPromptConfig,
}

impl Default for WorkflowsConfig {
    fn default() -> Self {
        Self {
            enabled: Vec::new(),
            auto_run_allowlist: vec!["handle_compaction".to_string()],
            auto_run_denylist: Vec::new(),
            max_concurrent: 3,
            default_step_timeout_ms: 30_000, // 30 seconds
            audit_steps: true,
            compaction_prompts: CompactionPromptConfig::default(),
        }
    }
}

// =============================================================================
// Safety Config
// =============================================================================

/// Safety and policy configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    /// Rate limit: maximum actions per pane per minute (per action kind)
    pub rate_limit_per_pane: u32,

    /// Rate limit: maximum total actions per minute (per action kind)
    pub rate_limit_global: u32,

    /// Require prompt to be detected before allowing send
    pub require_prompt_active: bool,

    /// Block sends to alt-screen applications (vim, less, etc.)
    pub block_alt_screen: bool,

    /// Require approval for sends when a recent capture gap was detected
    /// (output may have been missed). Enabled by default; set false to allow
    /// sends through despite a recent gap.
    pub block_recent_gap: bool,

    /// Capability gating rules
    pub capabilities: CapabilityConfig,

    /// Approval (allow-once) settings
    pub approval: ApprovalConfig,

    /// Redaction settings for sensitive data
    pub redaction: RedactionConfig,

    /// Pane reservation defaults
    pub reservations: ReservationConfig,

    /// Command safety gate configuration
    pub command_gate: CommandGateConfig,

    /// Trauma guard tuning for recurring failure loop detection.
    pub trauma_guard: TraumaGuardConfig,

    /// Semantic anomaly shock response configuration.
    pub semantic_shock: SemanticShockSafetyConfig,

    /// Custom policy rules (allow/deny/require_approval)
    pub rules: PolicyRulesConfig,

    /// Policy decision log settings (forensics and compliance)
    pub decision_log: crate::policy_decision_log::DecisionLogConfig,

    /// Quarantine subsystem settings (component isolation and kill switch)
    pub quarantine: crate::policy_quarantine::QuarantineConfig,

    /// Tamper-evident audit chain settings
    pub audit_chain: crate::policy_audit_chain::AuditChainConfig,

    /// Compliance engine settings (violation tracking and SLA)
    pub compliance: crate::policy_compliance::ComplianceConfig,

    /// Credential broker settings (JIT lease management and sensitivity ceilings)
    pub credential_broker: crate::connector_credential_broker::CredentialBrokerConfig,

    /// Connector lifecycle manager settings (install/update/enable/disable/restart)
    pub lifecycle_manager: crate::connector_lifecycle::LifecycleManagerConfig,

    /// Connector data classification settings (sensitivity tagging, redaction, audit)
    pub data_classifier: crate::connector_data_classification::ClassifierConfig,

    /// Connector governor settings (rate-limit, quota, cost governance)
    pub connector_governor: crate::connector_governor::ConnectorGovernorConfig,

    /// Connector registry settings (package trust verification)
    pub connector_registry: crate::connector_registry::ConnectorRegistryConfig,

    /// Connector host runtime settings (execution environment)
    pub connector_host_runtime: crate::connector_host_runtime::ConnectorHostConfig,

    /// Explicit FCP transport and durable routing configuration. Absence performs no I/O.
    pub connector_transport: Option<crate::connector_host_runtime::FcpTransportConfig>,

    /// Connector reliability settings (circuit breaker + DLQ)
    pub connector_reliability: crate::connector_reliability::ConnectorReliabilityConfig,

    /// Connector bundle registry settings (tier-based connector packaging)
    pub bundle_registry: crate::connector_bundles::BundleRegistryConfig,

    /// Connector mesh settings (multi-host/zone routing federation)
    pub connector_mesh: crate::connector_mesh::ConnectorMeshConfig,

    /// Ingestion pipeline settings (event ingestion, rate limiting, audit chain)
    pub ingestion_pipeline: crate::connector_bundles::IngestionPipelineConfig,

    /// Namespace isolation settings (multi-tenant boundary enforcement)
    pub namespace_isolation: crate::namespace_isolation::NamespaceIsolationConfig,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            rate_limit_per_pane: 30,
            rate_limit_global: 100,
            require_prompt_active: true,
            block_alt_screen: true,
            block_recent_gap: true,
            capabilities: CapabilityConfig::default(),
            approval: ApprovalConfig::default(),
            redaction: RedactionConfig::default(),
            reservations: ReservationConfig::default(),
            command_gate: CommandGateConfig::default(),
            trauma_guard: TraumaGuardConfig::default(),
            semantic_shock: SemanticShockSafetyConfig::default(),
            rules: PolicyRulesConfig::default(),
            decision_log: crate::policy_decision_log::DecisionLogConfig::default(),
            quarantine: crate::policy_quarantine::QuarantineConfig::default(),
            audit_chain: crate::policy_audit_chain::AuditChainConfig::default(),
            compliance: crate::policy_compliance::ComplianceConfig::default(),
            credential_broker: crate::connector_credential_broker::CredentialBrokerConfig::default(
            ),
            lifecycle_manager: crate::connector_lifecycle::LifecycleManagerConfig::default(),
            data_classifier: crate::connector_data_classification::ClassifierConfig::default(),
            connector_governor: crate::connector_governor::ConnectorGovernorConfig::default(),
            connector_registry: crate::connector_registry::ConnectorRegistryConfig::default(),
            connector_host_runtime: crate::connector_host_runtime::ConnectorHostConfig::default(),
            connector_transport: None,
            connector_reliability:
                crate::connector_reliability::ConnectorReliabilityConfig::default(),
            bundle_registry: crate::connector_bundles::BundleRegistryConfig::default(),
            connector_mesh: crate::connector_mesh::ConnectorMeshConfig::default(),
            ingestion_pipeline: crate::connector_bundles::IngestionPipelineConfig::default(),
            namespace_isolation: crate::namespace_isolation::NamespaceIsolationConfig::default(),
        }
    }
}

/// Configuration for the semantic anomaly shock response system.
///
/// Controls how conformal prediction anomalies are surfaced to the operator
/// and whether they should pause agent command execution.
///
/// ```toml
/// [safety.semantic_shock]
/// enabled = true
/// action = "alert"           # "alert" or "pause"
/// p_value_threshold = 0.01
/// auto_clear_seconds = 300
/// notification_cooldown_seconds = 30
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SemanticShockSafetyConfig {
    /// Enable/disable the semantic shock response system.
    pub enabled: bool,
    /// Action on shock: "alert" (notify only) or "pause" (revoke command privileges).
    pub action: String,
    /// Maximum p-value to trigger a shock response.
    pub p_value_threshold: f64,
    /// Maximum active shocks per pane before oldest are evicted.
    pub max_shocks_per_pane: usize,
    /// Auto-clear shocks older than this many seconds. 0 = never.
    pub auto_clear_seconds: u64,
    /// Minimum time between notifications for the same pane (seconds).
    pub notification_cooldown_seconds: u64,
}

impl Default for SemanticShockSafetyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            action: "alert".to_string(),
            p_value_threshold: 0.01,
            max_shocks_per_pane: 10,
            auto_clear_seconds: 300,
            notification_cooldown_seconds: 30,
        }
    }
}

impl SemanticShockSafetyConfig {
    /// Convert to the runtime config type.
    #[must_use]
    pub fn to_runtime_config(&self) -> crate::semantic_shock_response::SemanticShockConfig {
        use crate::semantic_shock_response::ShockAction;
        crate::semantic_shock_response::SemanticShockConfig {
            enabled: self.enabled,
            action: match self.action.as_str() {
                "pause" => ShockAction::Pause,
                _ => ShockAction::Alert,
            },
            p_value_threshold: self.p_value_threshold,
            max_shocks_per_pane: self.max_shocks_per_pane,
            auto_clear_seconds: self.auto_clear_seconds,
            notification_cooldown_seconds: self.notification_cooldown_seconds,
        }
    }
}

/// Trauma guard tuning for loop-intervention sensitivity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TraumaGuardConfig {
    /// Enable/disable trauma guard intervention.
    pub enabled: bool,
    /// Number of consecutive recurring failures required to trigger intervention.
    pub max_consecutive_failures: u32,
    /// Minimum command similarity required for recurrence matching (0.0..=1.0).
    pub similarity_threshold: f64,
    /// Maximum history window size retained per pane.
    pub window_size: usize,
    /// Seconds back from a proposed send that its trailing run of failed
    /// attempts may reach. Attempts further apart never add up to a loop, so
    /// the default 60 catches only tight retry loops. Widening it also blocks
    /// fix-and-retest loops: file edits between attempts are not observed.
    pub recurrence_window_secs: u64,
}

impl Default for TraumaGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_consecutive_failures: 3,
            similarity_threshold: 0.88,
            window_size: 128,
            recurrence_window_secs: 60,
        }
    }
}

impl TraumaGuardConfig {
    /// Convert safety trauma-guard tuning into runtime trauma-state config.
    #[must_use]
    pub fn to_trauma_config(&self) -> crate::trauma_guard::TraumaConfig {
        let mut config = crate::trauma_guard::TraumaConfig::default();
        config.loop_threshold = u64::from(self.max_consecutive_failures.max(1));
        config.command_similarity_threshold = self.similarity_threshold;
        config.history_limit = self.window_size.max(1);
        config.signature_retention = config.signature_retention.max(config.history_limit);
        config.signature_window.window_duration_ms =
            self.recurrence_window_secs.max(1).saturating_mul(1000);
        config
    }
}

/// Command safety gate configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandGateConfig {
    /// Enable the command safety gate for SendText and ExecCommand.
    pub enabled: bool,
    /// External dcg integration mode. The native guard runs in every mode.
    pub dcg_mode: DcgMode,
    /// Policy when the native guard or dcg denies a command, except hard denies.
    /// An explicit dcg `ask` always requires approval, independently of this policy.
    pub dcg_deny_policy: DcgDenyPolicy,
}

impl Default for CommandGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dcg_mode: DcgMode::Native,
            dcg_deny_policy: DcgDenyPolicy::RequireApproval,
        }
    }
}

/// dcg integration mode for command safety gate
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DcgMode {
    /// Disable the external helper while retaining the native guard.
    Disabled,
    /// Use the in-process command guard without an external subprocess.
    Native,
    /// Consult dcg when available, with native fallback on helper failure.
    /// A valid dcg `ask` still requires approval.
    Opportunistic,
    /// Require approval when dcg is unavailable, fails, exceeds its execution
    /// budget, or returns an invalid response, as well as on a valid `ask`.
    Required,
}

/// Policy to apply when dcg denies a command
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DcgDenyPolicy {
    Deny,
    RequireApproval,
}

// =============================================================================
// Policy Rules Config
// =============================================================================

/// Policy rules configuration
///
/// Allows operators to define custom policy rules that match on action context
/// and specify decisions (allow/deny/require_approval).
///
/// # Precedence
///
/// Rules are evaluated in order of priority (lower number = higher priority):
/// 1. Built-in hard denies (capability gates, alt-screen) always win
/// 2. Explicit deny rules (cannot be overridden by approval)
/// 3. Explicit require_approval rules
/// 4. Explicit allow rules
/// 5. Default behavior (if no rule matches)
///
/// Within the same decision type, more specific matches beat general matches.
/// Specificity is determined by number of non-wildcard match criteria.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyRulesConfig {
    /// Whether custom policy rules are enabled
    pub enabled: bool,

    /// Policy rules (evaluated in order after built-in rules)
    pub rules: Vec<PolicyRule>,
}

impl Default for PolicyRulesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            rules: Vec::new(),
        }
    }
}

/// A single policy rule
///
/// Rules match on action context and produce a decision.
/// All match criteria are optional; omitted criteria match any value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Unique identifier for this rule (for audit/debugging)
    pub id: String,

    /// Human-readable description of why this rule exists
    #[serde(default)]
    pub description: Option<String>,

    /// Priority (lower = higher priority, default 100)
    #[serde(default = "default_priority")]
    pub priority: u32,

    /// Match criteria
    #[serde(default)]
    pub match_on: PolicyRuleMatch,

    /// Decision when this rule matches
    pub decision: PolicyRuleDecision,

    /// Message to show when this rule triggers (optional)
    #[serde(default)]
    pub message: Option<String>,
}

fn default_priority() -> u32 {
    100
}

/// Match criteria for a policy rule
///
/// All fields are optional. Omitted fields match any value.
/// Multiple values in a list are OR'd (match any).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PolicyRuleMatch {
    /// Match specific action kinds (e.g., "send_text", "ctrl_c")
    #[serde(default)]
    pub actions: Vec<String>,

    /// Match specific actor kinds (e.g., "robot", "mcp", "workflow")
    #[serde(default)]
    pub actors: Vec<String>,

    /// Match high-level policy surface (e.g., "robot", "connector", "swarm")
    #[serde(default)]
    pub surfaces: Vec<String>,

    /// Match pane by ID (exact match)
    #[serde(default)]
    pub pane_ids: Vec<u64>,

    /// Match pane by title pattern (glob)
    #[serde(default)]
    pub pane_titles: Vec<String>,

    /// Match pane by working directory pattern (glob)
    #[serde(default)]
    pub pane_cwds: Vec<String>,

    /// Match pane by domain (exact match)
    #[serde(default)]
    pub pane_domains: Vec<String>,

    /// Match command text by regex pattern
    #[serde(default)]
    pub command_patterns: Vec<String>,

    /// Match inferred agent type (e.g., "claude", "cursor", "shell")
    #[serde(default)]
    pub agent_types: Vec<String>,
}

impl PolicyRuleMatch {
    /// Returns the specificity score (number of non-empty match criteria)
    ///
    /// Higher specificity = more specific rule = wins ties
    #[must_use]
    pub fn specificity(&self) -> u32 {
        let mut score = 0;
        if !self.actions.is_empty() {
            score += 1;
        }
        if !self.actors.is_empty() {
            score += 1;
        }
        if !self.surfaces.is_empty() {
            score += 1;
        }
        if !self.pane_ids.is_empty() {
            score += 2; // ID match is very specific
        }
        if !self.pane_titles.is_empty() {
            score += 1;
        }
        if !self.pane_cwds.is_empty() {
            score += 1;
        }
        if !self.pane_domains.is_empty() {
            score += 1;
        }
        if !self.command_patterns.is_empty() {
            score += 2; // Command pattern is very specific
        }
        if !self.agent_types.is_empty() {
            score += 1;
        }
        score
    }

    /// Returns true if all criteria are empty (matches everything)
    #[must_use]
    pub fn is_catch_all(&self) -> bool {
        self.actions.is_empty()
            && self.actors.is_empty()
            && self.surfaces.is_empty()
            && self.pane_ids.is_empty()
            && self.pane_titles.is_empty()
            && self.pane_cwds.is_empty()
            && self.pane_domains.is_empty()
            && self.command_patterns.is_empty()
            && self.agent_types.is_empty()
    }
}

impl PolicyRule {
    /// Validate a single custom policy rule at config-load time.
    ///
    /// Mirrors the validation other config rule-lists already get
    /// (`PaneFilterRule`/`PanePriorityConfig`): a non-empty id for audit
    /// integrity, and that every `command_patterns` entry compiles as a
    /// `regex::Regex` — the exact constructor the evaluator uses
    /// (`policy_dsl::match_regex` does `regex::Regex::new(p).map(..).unwrap_or(false)`).
    /// Without this, a typo'd command pattern loads silently and then *never
    /// matches* at evaluation time, so the operator's intended
    /// allow/deny/require_approval rule is silently inert. A catch-all rule
    /// (all-empty `match_on`) is intentional (see `is_catch_all`) and NOT
    /// rejected; `pane_titles`/`pane_cwds` are globs, not regexes, so they are
    /// not regex-validated here.
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("Policy rule id cannot be empty".to_string());
        }
        for pattern in &self.match_on.command_patterns {
            if regex::Regex::new(pattern).is_err() {
                return Err(format!(
                    "Policy rule '{}' has an invalid command_patterns regex: {pattern}",
                    self.id
                ));
            }
        }
        Ok(())
    }
}

impl PolicyRulesConfig {
    /// Validate the custom policy rule-set at config-load time: every rule
    /// individually valid, and rule ids unique (duplicate ids defeat the
    /// audit/debugging purpose the `id` field documents, mirroring the
    /// duplicate-id rejection `PanePriorityConfig`/`PaneFilterConfig` already
    /// enforce). An empty rule-set is valid (the default).
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for rule in &self.rules {
            rule.validate()?;
            if !seen.insert(rule.id.clone()) {
                return Err(format!("Duplicate policy rule id: {}", rule.id));
            }
        }
        Ok(())
    }
}

/// Decision for a policy rule
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyRuleDecision {
    /// Allow the action
    Allow,
    /// Deny the action (cannot be overridden by approval)
    Deny,
    /// Require explicit user approval
    RequireApproval,
}

impl PolicyRuleDecision {
    /// Returns the decision priority for rule ordering
    ///
    /// Lower number = higher priority (evaluated first)
    /// Deny > RequireApproval > Allow
    #[must_use]
    pub const fn priority(&self) -> u32 {
        match self {
            Self::Deny => 0,
            Self::RequireApproval => 1,
            Self::Allow => 2,
        }
    }

    /// Returns the string representation
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::RequireApproval => "require_approval",
        }
    }
}

/// Capability gating configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // These are independent capability flags
pub struct CapabilityConfig {
    /// Allow typed control actions and control characters in sent text.
    /// Tabs and line endings are ordinary text and remain permitted.
    pub allow_control_chars: bool,

    /// Allow sending to panes without detected agent
    pub allow_non_agent_panes: bool,

    /// Allow direct text input. When false, only workflow actors carrying a
    /// non-empty execution ID may send text; all other safety gates still run.
    pub allow_arbitrary_text: bool,

    /// Require explicit confirmation for dangerous patterns
    pub confirm_dangerous_patterns: bool,
}

impl Default for CapabilityConfig {
    fn default() -> Self {
        Self {
            allow_control_chars: true,
            allow_non_agent_panes: false,
            allow_arbitrary_text: true,
            confirm_dangerous_patterns: true,
        }
    }
}

/// Approval (allow-once) configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalConfig {
    /// Token expiry time in seconds
    pub token_expiry_secs: u64,

    /// Maximum active approval tokens
    pub max_active_tokens: u32,

    /// Require re-approval after workflow failure
    pub require_reapproval_on_failure: bool,
}

impl Default for ApprovalConfig {
    fn default() -> Self {
        Self {
            token_expiry_secs: 86400, // 24 hours
            max_active_tokens: 100,
            require_reapproval_on_failure: true,
        }
    }
}

/// Redaction configuration for sensitive data.
///
/// Persistence and outbound services capture this policy at startup. Changes
/// require a restart so a reload cannot leave those consumers using different
/// secret policies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedactionConfig {
    /// Enable automatic redaction of detected secrets
    pub enabled: bool,

    /// Patterns to redact (regex)
    pub patterns: Vec<String>,

    /// Placeholder text for redacted content
    pub placeholder: String,

    /// Redact in audit logs
    pub redact_audit: bool,

    /// Redact secrets in stored capture segments.
    ///
    /// NOTE: the storage persistence path (`redact_segment_for_persistence`)
    /// already redacts every appended segment unconditionally, so stored
    /// segments never contain raw secrets regardless of this flag. The default
    /// is therefore `true` to reflect that reality — a previous `false` default
    /// ("only redact in audit") falsely implied stored segments held raw
    /// secrets, which could lead operators to mishandle persisted data.
    pub redact_segments: bool,
}

impl RedactionConfig {
    /// Build the shared secret policy for persistence and outbound reads.
    ///
    /// Validate here as well as at configuration load: storage and embedded
    /// MCP callers can construct a config directly. A regex may itself contain
    /// a literal secret, so neither it nor the regex diagnostic may escape.
    pub fn build_redactor(&self) -> crate::Result<crate::redactor::Redactor> {
        if !self.enabled || !self.redact_audit || !self.redact_segments {
            return Err(crate::error::ConfigError::ValidationError(
                "safety.redaction enabled/redact_audit/redact_segments cannot be disabled; built-in secret redaction is mandatory"
                    .to_string(),
            )
            .into());
        }
        if self.placeholder.trim().is_empty() {
            return Err(crate::error::ConfigError::ValidationError(
                "safety.redaction.placeholder must be non-empty".to_string(),
            )
            .into());
        }
        crate::redactor::Redactor::with_custom_patterns_and_placeholder(
            &self.patterns,
            Some(&self.placeholder),
        )
        .map_err(|_| {
            crate::error::ConfigError::ValidationError(
                "safety.redaction.patterns contains an invalid regex".to_string(),
            )
            .into()
        })
    }
}

impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            patterns: vec![
                // API keys (common formats)
                r#"(?i)(api[_-]?key|apikey)[=:]\s*['\"]?[\w-]{20,}"#.to_string(),
                // Bearer tokens
                r"(?i)bearer\s+[\w-]{20,}".to_string(),
                // AWS credentials
                r#"(?i)(aws[_-]?secret|aws[_-]?access)[=:]\s*['\"]?[\w/+=]{20,}"#.to_string(),
            ],
            placeholder: "[REDACTED]".to_string(),
            redact_audit: true,
            // Stored segments are always redacted on the persistence path; the
            // default reflects that (see field doc) rather than implying raw
            // secrets are stored.
            redact_segments: true,
        }
    }
}

/// Pane reservation configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReservationConfig {
    /// Default reservation TTL in seconds when a caller omits its TTL.
    pub default_ttl_secs: u64,

    /// Maximum reservation TTL in seconds, enforced by the database writer.
    pub max_ttl_secs: u64,

    /// Conflict behavior: "deny", "queue", "force" (with warning)
    pub conflict_behavior: String,

    /// Release active reservations owned by the exact workflow execution and
    /// pane when successful completion is committed. Failed, interrupted, and
    /// repeated terminal settlements retain reservations. Changes require restart.
    pub auto_release_on_complete: bool,
}

impl Default for ReservationConfig {
    fn default() -> Self {
        Self {
            default_ttl_secs: 300, // 5 minutes
            max_ttl_secs: 3600,    // 1 hour
            conflict_behavior: "deny".to_string(),
            auto_release_on_complete: true,
        }
    }
}

// =============================================================================
// IPC Config
// =============================================================================

/// IPC (local RPC socket) configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IpcConfig {
    /// Enable the IPC server.
    pub enabled: bool,

    /// Socket path for the IPC server (absolute or relative to workspace .ft).
    pub socket_path: String,

    /// File permissions for the socket (octal), e.g. 0o600.
    pub permissions: u32,

    /// Authentication tokens for IPC clients.
    pub tokens: Vec<IpcAuthToken>,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            socket_path: "ipc.sock".to_string(),
            permissions: 0o600,
            tokens: Vec::new(),
        }
    }
}

/// IPC token scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcScope {
    Read,
    Write,
    All,
}

impl IpcScope {
    #[must_use]
    pub fn allows(self, required: IpcScope) -> bool {
        match self {
            Self::All => true,
            Self::Write => matches!(required, IpcScope::Write | IpcScope::Read),
            Self::Read => matches!(required, IpcScope::Read),
        }
    }
}

/// IPC authentication token configuration.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IpcAuthToken {
    /// Token value (shared secret).
    pub token: String,

    /// Allowed scopes for the token.
    pub scopes: Vec<IpcScope>,

    /// Optional expiry timestamp (epoch ms).
    pub expires_at_ms: Option<u64>,

    /// Optional visibility scope partitioning subscription introspection.
    /// Tokens sharing the same scope can inspect one another's subscriptions;
    /// tokens in distinct scopes cannot see each other's subscriptions or counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility_scope: Option<String>,
}

impl std::fmt::Debug for IpcAuthToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IpcAuthToken")
            .field("token", &"[REDACTED]")
            .field("scopes", &self.scopes)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("visibility_scope", &self.visibility_scope)
            .finish()
    }
}

impl Default for IpcAuthToken {
    fn default() -> Self {
        Self {
            token: String::new(),
            scopes: vec![IpcScope::All],
            expires_at_ms: None,
            visibility_scope: None,
        }
    }
}

/// Bits in a unix mode that grant access beyond the owner.
/// `0o077` covers group + other rwx — anything in this mask
/// means the socket is reachable by users other than the
/// daemon's uid.
const IPC_NON_OWNER_ACCESS_MASK: u32 = 0o077;

impl IpcConfig {
    /// True when the configured permissions grant group/other
    /// rwx — i.e., the socket is reachable by other local users.
    /// The default `0o600` returns false; `0o666` / `0o777` /
    /// `0o644` etc. return true.
    #[must_use]
    pub fn permits_non_owner_access(&self) -> bool {
        self.permissions & IPC_NON_OWNER_ACCESS_MASK != 0
    }

    /// True when the configured socket path does not resolve under the
    /// workspace `.ft` dir: an absolute path, or on Windows a root- or
    /// drive-relative one (`\tmp\ft.sock`, `C:ft.sock`). Such paths escape
    /// the workspace, so they require tokens at validation time.
    #[must_use]
    pub fn socket_path_is_absolute(&self) -> bool {
        path_escapes_join_base(Path::new(self.socket_path.trim()))
    }

    /// True when the configured socket path contains a `..`
    /// component — a path-traversal attempt that escapes the
    /// workspace `.ft` dir even when nominally relative.
    #[must_use]
    pub fn socket_path_traverses(&self) -> bool {
        Path::new(self.socket_path.trim())
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    }

    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }

        if self.permissions == 0 || self.permissions > 0o777 {
            return Err("ipc.permissions must be a valid unix mode (e.g. 0o600)".to_string());
        }

        let mut seen = std::collections::HashSet::new();
        for token in &self.tokens {
            if token.token.trim().is_empty() {
                return Err("ipc.tokens[].token must not be empty".to_string());
            }
            if !seen.insert(token.token.clone()) {
                return Err("ipc.tokens contains duplicate token values".to_string());
            }
        }

        // br-ft-td8c0 [HIGH SECURITY]: the IPC server publishes
        // write-capable robot RPC (send / approve / workflow / tx
        // — see ipc.rs:316-355). Three configurations let a
        // workspace-local ft.toml expose that surface to other
        // local users without auth:
        //
        //   1. Permissions grant group/other access (anything
        //      with `IPC_NON_OWNER_ACCESS_MASK` bits set).
        //   2. Socket path is absolute (escapes workspace `.ft`
        //      dir; e.g. /tmp/ft.sock).
        //   3. Socket path traverses parent directories (escapes
        //      via `..` even when nominally relative).
        //
        // Each of (1) and (2) is rejected at validation time
        // when `tokens` is empty — operators who genuinely need
        // a shared-location or wide-permission socket must
        // declare their auth tokens explicitly. Path traversal
        // (3) is rejected unconditionally; there is no
        // legitimate workspace-local path that needs to climb
        // out of the `.ft` directory.
        if self.socket_path_traverses() {
            return Err(format!(
                "ipc.socket_path `{}` contains a parent-directory traversal; \
                 socket paths must stay within the workspace `.ft` directory",
                self.socket_path,
            ));
        }
        if self.tokens.is_empty() {
            if self.permits_non_owner_access() {
                return Err(format!(
                    "ipc.permissions = {:#o} grants access beyond the owner uid; \
                     ipc.tokens must declare at least one auth token, or tighten \
                     ipc.permissions to 0o600 / 0o700 (owner-only)",
                    self.permissions,
                ));
            }
            if self.socket_path_is_absolute() {
                return Err(format!(
                    "ipc.socket_path `{}` is absolute (outside the workspace `.ft` dir); \
                     ipc.tokens must declare at least one auth token, or use a \
                     relative path that resolves under workspace `.ft`",
                    self.socket_path,
                ));
            }
        }

        Ok(())
    }
}

// =============================================================================
// Native Events Config
// =============================================================================

/// Native WezTerm event listener configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NativeEventsConfig {
    /// Enable the native WezTerm event listener.
    pub enabled: bool,

    /// Unix socket path to bind for native events.
    pub socket_path: String,
}

/// Canonical native-events socket path.
///
/// Authenticated Unix targets isolate the endpoint in a per-effective-user
/// runtime directory; the listener enforces owner-only directory and socket
/// permissions before bind. Unsupported Unix targets retain deterministic
/// serialization but fail before creating an endpoint. Windows retains a
/// portable temp-directory path, but its listener likewise fails closed until
/// an equivalent peer-identity contract is available.
#[must_use]
pub fn default_native_events_socket_path() -> String {
    #[cfg(windows)]
    {
        std::env::temp_dir()
            .join("frankenterm")
            .join("events.sock")
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(all(unix, feature = "native-wezterm"))]
    {
        let effective_uid = nix::unistd::Uid::effective().as_raw();
        std::env::temp_dir()
            .join(format!("frankenterm-{effective_uid}"))
            .join("events.sock")
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(all(unix, not(feature = "native-wezterm")))]
    {
        // This build cannot authenticate native-event peers and therefore
        // cannot bind the endpoint. Keep path resolution deterministic for
        // config serialization without pretending the transport is usable.
        std::env::temp_dir()
            .join("frankenterm-native-events-disabled")
            .join("events.sock")
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir()
            .join("frankenterm-native-events-unsupported")
            .join("events.sock")
            .to_string_lossy()
            .into_owned()
    }
}

/// Resolve the native-event endpoint without allowing an environment override
/// to bypass explicit disablement.
///
/// The caller supplies the environment value so this function remains pure and
/// deterministic. Empty environment values are treated as absent; when the
/// transport is enabled, the configured path is the fallback and is expected
/// to have already received the canonical default during deserialization.
#[must_use]
pub fn resolve_native_events_socket_path(
    enabled: bool,
    environment_override: Option<&str>,
    configured_path: &str,
) -> Option<PathBuf> {
    enabled.then(|| {
        PathBuf::from(
            environment_override
                .filter(|value| !value.is_empty())
                .unwrap_or(configured_path),
        )
    })
}

impl Default for NativeEventsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socket_path: default_native_events_socket_path(),
        }
    }
}

// =============================================================================
// Vendored Config
// =============================================================================

/// Compression mode for vendored direct-mux traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VendoredCompressionMode {
    /// Skip compression for local direct-mux paths, keep codec default elsewhere.
    #[default]
    Auto,
    /// Always compress outgoing mux PDUs.
    Always,
    /// Never compress outgoing mux PDUs.
    Never,
}

pub(crate) const DEFAULT_VENDORED_MUX_MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const DEFAULT_VENDORED_MUX_MAX_OUTBOUND_CODEC_BYTES: usize = 1024 * 1024 * 1024;
pub(crate) const DEFAULT_VENDORED_MUX_MAX_OUTBOUND_IN_FLIGHT_REQUESTS: usize = 256;

/// Vendored mux connection pool settings.
///
/// These settings control how many persistent Unix socket connections to the
/// WezTerm mux server may be held concurrently, and how long the client waits
/// to acquire a connection before falling back to CLI subprocesses.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VendoredMuxPoolConfig {
    /// Maximum number of pooled mux connections.
    pub max_connections: usize,
    /// How long idle connections are kept before eviction.
    pub idle_timeout_seconds: u64,
    /// How long to wait to acquire a pooled connection.
    pub acquire_timeout_seconds: u64,
    /// Maximum in-flight requests per pipelined mux batch.
    pub pipeline_depth: usize,
    /// Timeout for a full pipelined mux batch operation.
    pub pipeline_timeout_ms: u64,
    /// Maximum encoded bytes in one outbound mux frame.
    pub max_frame_bytes: usize,
    /// Pool-wide logical codec-memory ceiling for admitted outbound requests.
    pub max_outbound_codec_bytes: usize,
    /// Pool-wide count ceiling for requests that currently own codec memory.
    pub max_outbound_in_flight_requests: usize,
    /// Compression mode for direct mux transport.
    pub compression: VendoredCompressionMode,
}

impl Default for VendoredMuxPoolConfig {
    fn default() -> Self {
        Self {
            max_connections: 8,
            idle_timeout_seconds: 300,
            acquire_timeout_seconds: 10,
            pipeline_depth: 32,
            pipeline_timeout_ms: 5_000,
            max_frame_bytes: DEFAULT_VENDORED_MUX_MAX_FRAME_BYTES,
            max_outbound_codec_bytes: DEFAULT_VENDORED_MUX_MAX_OUTBOUND_CODEC_BYTES,
            max_outbound_in_flight_requests: DEFAULT_VENDORED_MUX_MAX_OUTBOUND_IN_FLIGHT_REQUESTS,
            compression: VendoredCompressionMode::Auto,
        }
    }
}

/// Vendored sharding configuration for multi-socket mux deployments.
///
/// When enabled with two or more `socket_paths`, the WezTerm client layer
/// builds a sharded router that fans out pane discovery and routes pane-scoped
/// operations to the owning socket backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VendoredShardingConfig {
    /// Enable multi-socket sharding.
    pub enabled: bool,
    /// Socket paths for shard backends (WEZTERM_UNIX_SOCKET per shard).
    pub socket_paths: Vec<String>,
    /// Assignment strategy for shard routing.
    pub assignment: crate::sharding::AssignmentStrategy,
}

impl Default for VendoredShardingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socket_paths: Vec::new(),
            assignment: crate::sharding::AssignmentStrategy::RoundRobin,
        }
    }
}

/// Vendored WezTerm configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct VendoredConfig {
    /// Optional mux socket path override (WEZTERM_UNIX_SOCKET equivalent)
    pub mux_socket_path: Option<String>,
    /// Vendored mux connection pool settings.
    pub mux_pool: VendoredMuxPoolConfig,
    /// Optional sharding configuration for multi-socket routing.
    pub sharding: VendoredShardingConfig,
}

// =============================================================================
// CLI Config
// =============================================================================

/// CLI subprocess configuration — owned-child timeouts and cleanup policy.
///
/// Controls how `wezterm cli` subprocesses are managed to prevent
/// accumulation of stuck processes under agent swarm workloads. Global
/// process-table reaping is disabled because numeric PIDs do not establish
/// child ownership; cleanup must be driven by owned child handles.
///
/// # Example (ft.toml)
///
/// ```toml
/// [cli]
/// timeout_seconds = 15
/// orphan_reap_interval_seconds = 0
/// orphan_max_age_seconds = 30
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CliConfig {
    /// Command timeout in seconds. Processes exceeding this are killed.
    pub timeout_seconds: u64,

    /// Reserved interval for a future handle-owned child registry.
    ///
    /// This must remain zero until the registry can prove child ownership and
    /// immutable process identity. Non-zero values are rejected at runtime and
    /// never authorize global process-table scanning or PID signalling.
    pub orphan_reap_interval_seconds: u64,

    /// Reserved age threshold for handle-owned children.
    pub orphan_max_age_seconds: u64,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            timeout_seconds: 15,
            orphan_reap_interval_seconds: 0,
            orphan_max_age_seconds: 30,
        }
    }
}

// =============================================================================
// Snapshot Config
// =============================================================================

/// Snapshot scheduling mode.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSchedulingMode {
    /// Legacy fixed-interval scheduling.
    Periodic,
    /// Event/value-driven scheduling with periodic fallback.
    #[default]
    Intelligent,
}

/// Intelligent snapshot scheduling knobs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SnapshotSchedulingConfig {
    /// Scheduling mode selector.
    pub mode: SnapshotSchedulingMode,
    /// Trigger value sum needed to capture a snapshot.
    pub snapshot_threshold: f64,
    /// Value contribution for work completion events.
    pub work_completed_value: f64,
    /// Value contribution for state transitions.
    pub state_transition_value: f64,
    /// Value contribution for idle windows.
    pub idle_window_value: f64,
    /// Value contribution for memory pressure signals.
    pub memory_pressure_value: f64,
    /// Value contribution for hazard spikes.
    pub hazard_trigger_value: f64,
    /// Fallback timer in minutes when no meaningful triggers occur.
    pub periodic_fallback_minutes: u64,
}

impl Default for SnapshotSchedulingConfig {
    fn default() -> Self {
        Self {
            mode: SnapshotSchedulingMode::Intelligent,
            snapshot_threshold: 5.0,
            work_completed_value: 2.0,
            state_transition_value: 1.0,
            idle_window_value: 3.0,
            memory_pressure_value: 4.0,
            hazard_trigger_value: 10.0,
            periodic_fallback_minutes: 30,
        }
    }
}

/// Session snapshot configuration — periodic capture and retention.
///
/// Controls how `ft watch` captures mux session state for crash-resilient
/// session persistence. Snapshots include layout topology, pane states,
/// and scrollback references.
///
/// # Example (ft.toml)
///
/// ```toml
/// [snapshots]
/// enabled = true
/// interval_seconds = 300
/// max_concurrent_captures = 10
/// retention_count = 10
/// retention_days = 7
///
/// [snapshots.scheduling]
/// mode = "intelligent"
/// snapshot_threshold = 5.0
/// hazard_trigger_value = 10.0
/// periodic_fallback_minutes = 30
/// ```
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotConfig {
    /// Enable periodic session snapshots.
    pub enabled: bool,

    /// Interval between periodic snapshots (seconds). Minimum: 30.
    pub interval_seconds: u64,

    /// Maximum number of panes to capture concurrently.
    pub max_concurrent_captures: usize,

    /// Maximum number of snapshots to retain (oldest are pruned first).
    pub retention_count: usize,

    /// Maximum age of snapshots in days (older are pruned).
    pub retention_days: u64,

    /// Session-level retention policy.
    #[serde(default)]
    pub session_retention: SessionRetentionConfig,

    /// Snapshot scheduling mode and value weighting.
    #[serde(default)]
    pub scheduling: SnapshotSchedulingConfig,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 300,
            max_concurrent_captures: 10,
            retention_count: 10,
            retention_days: 7,
            session_retention: SessionRetentionConfig::default(),
            scheduling: SnapshotSchedulingConfig::default(),
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct SnapshotConfigWire {
    enabled: bool,
    interval_seconds: u64,
    max_concurrent_captures: usize,
    retention_count: usize,
    retention_days: u64,
    session_retention: SessionRetentionConfig,
    scheduling: SnapshotSchedulingConfig,
    /// Presence sentinel for the removed table. The custom hook is invoked for
    /// every explicit value, including null/scalar input in non-TOML formats.
    #[serde(default, deserialize_with = "reject_retired_process_relaunch")]
    process_relaunch: (),
}

impl Default for SnapshotConfigWire {
    fn default() -> Self {
        let defaults = SnapshotConfig::default();
        Self {
            enabled: defaults.enabled,
            interval_seconds: defaults.interval_seconds,
            max_concurrent_captures: defaults.max_concurrent_captures,
            retention_count: defaults.retention_count,
            retention_days: defaults.retention_days,
            session_retention: defaults.session_retention,
            scheduling: defaults.scheduling,
            process_relaunch: (),
        }
    }
}

fn reject_retired_process_relaunch<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ignored = serde::de::IgnoredAny::deserialize(deserializer)?;
    Err(serde::de::Error::custom(
        "snapshots.process_relaunch was removed; delete the table because process and agent restoration is unavailable",
    ))
}

fn reject_unsupported_session_table<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ignored = serde::de::IgnoredAny::deserialize(deserializer)?;
    Err(serde::de::Error::custom(
        "the top-level [session] table is unsupported because automatic startup restore and historical scrollback replay are not wired; delete this table",
    ))
}

impl<'de> Deserialize<'de> for SnapshotConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let SnapshotConfigWire {
            enabled,
            interval_seconds,
            max_concurrent_captures,
            retention_count,
            retention_days,
            session_retention,
            scheduling,
            process_relaunch: (),
        } = SnapshotConfigWire::deserialize(deserializer)?;
        Ok(Self {
            enabled,
            interval_seconds,
            max_concurrent_captures,
            retention_count,
            retention_days,
            session_retention,
            scheduling,
        })
    }
}

/// Session-level retention policy for mux_sessions.
///
/// Controls how old sessions are cleaned up to prevent unbounded growth.
///
/// # Example (ft.toml)
///
/// ```toml
/// [snapshots.session_retention]
/// max_age_days = 30
/// max_closed_sessions = 50
/// max_total_size_mb = 500
/// cleanup_interval_hours = 24
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRetentionConfig {
    /// Maximum age in days for closed sessions (0 = forever).
    pub max_age_days: u64,

    /// Maximum number of closed sessions to retain (0 = unlimited).
    pub max_closed_sessions: usize,

    /// Maximum exact logical retained-session payload in MiB (0 = unlimited).
    ///
    /// Schema v40 charges every non-NULL INTEGER as eight bytes and every
    /// TEXT/BLOB by its encoded byte length across `mux_sessions`,
    /// `session_checkpoints`, `mux_pane_state`, and
    /// `restore_attempt_lifecycle`. Each stored field is charged exactly once;
    /// session topology is not multiplied by checkpoint cardinality. SQLite
    /// record framing, b-tree/index pages, freelist pages, WAL bytes, and
    /// unrelated tables remain outside this explicitly logical budget.
    pub max_total_size_mb: u64,

    /// Run cleanup every N hours (0 = only on startup).
    pub cleanup_interval_hours: u64,
}

impl Default for SessionRetentionConfig {
    fn default() -> Self {
        Self {
            max_age_days: 30,
            max_closed_sessions: 50,
            max_total_size_mb: 500,
            cleanup_interval_hours: 24,
        }
    }
}

// =============================================================================
// Metrics Config
// =============================================================================

/// Metrics/telemetry configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MetricsConfig {
    /// Enable metrics endpoint
    pub enabled: bool,

    /// Bind address for metrics server (e.g., "127.0.0.1:9090")
    pub bind: String,

    /// Metrics prefix for all exported metrics
    pub prefix: String,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:9090".to_string(),
            prefix: "ft".to_string(),
        }
    }
}

// =============================================================================
// MCP Client Config
// =============================================================================

/// Outbound MCP client configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpClientConfig {
    /// Enable outbound MCP client capabilities.
    pub enabled: bool,
    /// Enable config-driven server discovery.
    pub discovery_enabled: bool,
    /// Include fastmcp's default platform search paths.
    pub include_default_paths: bool,
    /// Additional discovery paths (JSON files using `mcpServers` schema).
    pub discovery_paths: Vec<String>,
    /// Preferred server names in selection order.
    pub preferred_servers: Vec<String>,
    /// Request timeout in milliseconds for outbound MCP calls.
    pub timeout_ms: u64,
    /// Maximum retries for outbound MCP subprocess connection.
    pub max_retries: u32,
    /// Retry delay in milliseconds between connection attempts.
    pub retry_delay_ms: u64,
    /// Enable MCP proxy composition (mount remote MCP servers into local server namespace).
    pub proxy_enabled: bool,
    /// Prefix root used for mounted remote tools/resources/prompts.
    pub proxy_prefix: String,
    /// Mount every enabled discovered server (true) or only configured allowlists (false).
    pub proxy_mount_all_discovered: bool,
    /// Explicit remote server names (ordered) to mount when proxying.
    pub proxy_servers: Vec<String>,
    /// On proxy setup failure (when `proxy_enabled`): if true, fail server
    /// startup. Must be the inverse of `proxy_fallback_to_local` — exactly one
    /// of the two selects the on-failure behavior; setting both to the same
    /// value is rejected by [`McpClientConfig::validate`] as contradictory
    /// (they collapse to `fail_fast = proxy_strict || !proxy_fallback_to_local`).
    pub proxy_strict: bool,
    /// On proxy setup failure (when `proxy_enabled`): if true, continue with a
    /// local-only server. Must be the inverse of `proxy_strict` (see that field).
    pub proxy_fallback_to_local: bool,
    /// If true, include remote tools marked as destructive/mutating.
    pub proxy_allow_mutating_tools: bool,
}

impl Default for McpClientConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            discovery_enabled: true,
            include_default_paths: true,
            discovery_paths: Vec::new(),
            preferred_servers: Vec::new(),
            timeout_ms: 30_000,
            max_retries: 0,
            retry_delay_ms: 1_000,
            proxy_enabled: false,
            proxy_prefix: "remote".to_string(),
            proxy_mount_all_discovered: true,
            proxy_servers: Vec::new(),
            proxy_strict: false,
            proxy_fallback_to_local: true,
            proxy_allow_mutating_tools: false,
        }
    }
}

fn redact_mcp_client_config_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.contains("sk-")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("password")
        || lower.contains("bearer")
    {
        "[REDACTED]".to_string()
    } else {
        name.to_string()
    }
}

impl McpClientConfig {
    fn validate(&self) -> Result<(), String> {
        if self.timeout_ms == 0 {
            return Err("mcp_client.timeout_ms must be >= 1".to_string());
        }

        if self.max_retries > 0 && self.retry_delay_ms == 0 {
            return Err(
                "mcp_client.retry_delay_ms must be >= 1 when mcp_client.max_retries > 0"
                    .to_string(),
            );
        }

        if self.proxy_enabled && !self.enabled {
            return Err("mcp_client.proxy_enabled requires mcp_client.enabled=true".to_string());
        }

        for (idx, path) in self.discovery_paths.iter().enumerate() {
            if path.trim().is_empty() {
                return Err(format!(
                    "mcp_client.discovery_paths[{idx}] must not be empty"
                ));
            }
        }

        let mut seen_servers = HashSet::new();
        for (idx, server) in self.preferred_servers.iter().enumerate() {
            let trimmed = server.trim();
            if trimmed.is_empty() {
                return Err(format!(
                    "mcp_client.preferred_servers[{idx}] must not be empty"
                ));
            }
            let canonical = trimmed.to_ascii_lowercase();
            if !seen_servers.insert(canonical) {
                let trimmed = redact_mcp_client_config_name(trimmed);
                return Err(format!(
                    "mcp_client.preferred_servers contains duplicate server name: {trimmed}"
                ));
            }
        }

        if self.proxy_enabled {
            let prefix = self.proxy_prefix.trim();
            if prefix.is_empty() {
                return Err(
                    "mcp_client.proxy_prefix must not be empty when proxy is enabled".to_string(),
                );
            }
            if prefix.contains('/') {
                return Err(
                    "mcp_client.proxy_prefix must not contain '/' (server segment is appended automatically)"
                        .to_string(),
                );
            }

            let mut seen_proxy_servers = HashSet::new();
            for (idx, server) in self.proxy_servers.iter().enumerate() {
                let trimmed = server.trim();
                if trimmed.is_empty() {
                    return Err(format!("mcp_client.proxy_servers[{idx}] must not be empty"));
                }
                let canonical = trimmed.to_ascii_lowercase();
                if !seen_proxy_servers.insert(canonical) {
                    let trimmed = redact_mcp_client_config_name(trimmed);
                    return Err(format!(
                        "mcp_client.proxy_servers contains duplicate server name: {trimmed}"
                    ));
                }
            }

            if !self.proxy_mount_all_discovered
                && self.proxy_servers.is_empty()
                && self.preferred_servers.is_empty()
            {
                return Err(
                    "mcp_client.proxy_mount_all_discovered=false requires proxy_servers or preferred_servers"
                        .to_string(),
                );
            }

            // proxy_strict and proxy_fallback_to_local are NOT independent: the
            // only production consumer derives
            // `fail_fast = proxy_strict || !proxy_fallback_to_local`
            // (mcp_proxy.rs). So the two must be inverses — exactly one selects
            // the on-proxy-failure behavior. Equal values are contradictory and
            // silently collapse to fail_fast=true: both=true ignores
            // proxy_fallback_to_local (never continues local-only), both=false
            // ignores proxy_strict=false (still fails startup). Reject them with
            // a clear error rather than surprise the operator (ft-b877r).
            if self.proxy_strict == self.proxy_fallback_to_local {
                return Err(format!(
                    "mcp_client.proxy_strict and mcp_client.proxy_fallback_to_local must be \
                     opposites (exactly one selects the on-proxy-failure behavior), but both are \
                     {}; set proxy_strict=true to fail startup on proxy errors, or \
                     proxy_fallback_to_local=true to continue with a local-only server",
                    self.proxy_strict
                ));
            }
        }

        Ok(())
    }
}

// =============================================================================
// Notification Config
// =============================================================================

/// Notification filtering and throttling configuration.
///
/// Controls which detected events are forwarded to the notification pipeline
/// (webhooks, desktop alerts, etc.) and how aggressively repeated events are
/// suppressed.
///
/// # Example (ft.toml)
///
/// ```toml
/// [notifications]
/// enabled = true
/// cooldown_ms = 30000
/// dedup_window_ms = 300000
/// min_severity = "warning"
///
/// # Only notify on usage-limit and auth events (glob patterns)
/// include = ["*.usage_*", "*.auth_*", "*.error"]
///
/// # Never notify on debug/test rules
/// exclude = ["*.debug", "test.*"]
///
/// # Only for codex and claude_code agents
/// agent_types = ["codex", "claude_code"]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    /// Master switch for the notification pipeline
    pub enabled: bool,

    /// Notify-only mode: deliver notifications without auto-handling workflows.
    pub notify_only: bool,

    /// Notification cooldown period in milliseconds.
    /// Within this window, repeated notifications for the same event key
    /// are suppressed and the suppressed count is included in the next
    /// notification that fires.
    pub cooldown_ms: u64,

    /// Event deduplication window in milliseconds.
    /// Identical events (same rule_id + pane) within this window are
    /// collapsed into a single notification.
    pub dedup_window_ms: u64,

    /// Include patterns: events whose `rule_id` matches ANY of these
    /// glob patterns pass through. If empty, all events are included
    /// (subject to exclude rules).
    ///
    /// Supports `*` (any sequence) and `?` (any single char).
    /// Examples: `"*.error"`, `"codex.*"`, `"core.codex:usage_*"`
    pub include: Vec<String>,

    /// Exclude patterns: events whose `rule_id` matches ANY of these
    /// glob patterns are filtered out. Exclude always wins over include.
    pub exclude: Vec<String>,

    /// Minimum severity for notification. Events below this threshold
    /// are silently filtered out.
    /// Accepts: `"info"`, `"warning"`, `"critical"` (case-insensitive).
    pub min_severity: Option<String>,

    /// Agent type allowlist. If non-empty, only events from these agent
    /// types are forwarded.
    /// Accepts: `"codex"`, `"claude_code"`, `"gemini"`, `"wezterm"`, `"unknown"`.
    pub agent_types: Vec<String>,

    /// Webhook endpoints for HTTP POST delivery.
    ///
    /// Each endpoint can subscribe to specific event patterns and use
    /// a different payload template (generic, slack, discord).
    #[serde(default)]
    pub webhooks: Vec<crate::webhook::WebhookEndpointConfig>,

    /// Desktop notification settings (native OS alerts).
    #[serde(default)]
    pub desktop: crate::desktop_notify::DesktopNotifyConfig,

    /// Email notification settings (SMTP).
    #[serde(default)]
    pub email: crate::email_notify::EmailNotifyConfig,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            notify_only: false,
            cooldown_ms: 30_000,      // 30 seconds
            dedup_window_ms: 300_000, // 5 minutes
            include: Vec::new(),
            exclude: Vec::new(),
            min_severity: None,
            agent_types: Vec::new(),
            webhooks: Vec::new(),
            desktop: crate::desktop_notify::DesktopNotifyConfig::default(),
            email: crate::email_notify::EmailNotifyConfig::default(),
        }
    }
}

impl NotificationConfig {
    /// Validate semantic constraints for notification configuration.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(min_severity) = &self.min_severity {
            if parse_notification_severity(min_severity).is_none() {
                return Err(format!(
                    "notifications.min_severity must be one of info, warning, critical (got {min_severity})"
                ));
            }
        }

        for (idx, pattern) in self.include.iter().enumerate() {
            if pattern.trim().is_empty() {
                return Err(format!("notifications.include[{idx}] must not be empty"));
            }
        }

        for (idx, pattern) in self.exclude.iter().enumerate() {
            if pattern.trim().is_empty() {
                return Err(format!("notifications.exclude[{idx}] must not be empty"));
            }
        }

        for (idx, agent_type) in self.agent_types.iter().enumerate() {
            if agent_type.trim().is_empty() {
                return Err(format!(
                    "notifications.agent_types[{idx}] must not be empty"
                ));
            }
            if parse_notification_agent_type(agent_type).is_none() {
                return Err(format!(
                    "notifications.agent_types[{idx}] must be one of codex, claude_code, gemini, wezterm, unknown (got {agent_type})"
                ));
            }
        }

        let mut webhook_names = std::collections::HashSet::new();
        for (idx, webhook) in self.webhooks.iter().enumerate() {
            let name = webhook.name.trim();
            if name.is_empty() {
                return Err(format!(
                    "notifications.webhooks[{idx}].name must not be empty"
                ));
            }
            if name.eq_ignore_ascii_case("desktop") {
                return Err(format!(
                    "notifications.webhooks[{idx}].name must not be 'desktop' (reserved)"
                ));
            }
            if !webhook_names.insert(name.to_lowercase()) {
                return Err(format!(
                    "notifications.webhooks has duplicate name: {}",
                    webhook.name
                ));
            }

            let url = webhook.url.as_str();
            if url.trim().is_empty() {
                return Err(format!(
                    "notifications.webhooks[{idx}].url must not be empty"
                ));
            }
            let parsed_url = url::Url::parse(url)
                .map_err(|_| format!("notifications.webhooks[{idx}].url must be a valid URL"))?;
            if !matches!(parsed_url.scheme(), "http" | "https") {
                return Err(format!(
                    "notifications.webhooks[{idx}].url must use http or https"
                ));
            }
            if parsed_url.host_str().is_none_or(str::is_empty) {
                return Err(format!(
                    "notifications.webhooks[{idx}].url must include a host"
                ));
            }
            // Validate the exact bytes delivery receives as well: URL parsing
            // normalizes forms (including empty userinfo) that the HTTP
            // transport deliberately does not support. Its errors may contain
            // credentials, so expose only the indexed configuration field.
            crate::runtime_async::http::ParsedUrl::parse(url).map_err(|_| {
                format!("notifications.webhooks[{idx}].url must be supported by the HTTP transport")
            })?;

            for (event_idx, pattern) in webhook.events.iter().enumerate() {
                if pattern.trim().is_empty() {
                    return Err(format!(
                        "notifications.webhooks[{idx}].events[{event_idx}] must not be empty"
                    ));
                }
            }
        }

        self.email.validate()?;

        Ok(())
    }

    /// Build an [`EventFilter`](crate::events::EventFilter) from this config.
    #[must_use]
    pub fn to_event_filter(&self) -> crate::events::EventFilter {
        crate::events::EventFilter::from_config(
            &self.include,
            &self.exclude,
            self.min_severity.as_deref(),
            &self.agent_types,
        )
    }

    /// Build a [`NotificationGate`](crate::events::NotificationGate) from this config.
    #[must_use]
    pub fn to_notification_gate(&self) -> crate::events::NotificationGate {
        crate::events::NotificationGate::from_config(
            self.to_event_filter(),
            Duration::from_millis(self.dedup_window_ms),
            Duration::from_millis(self.cooldown_ms),
        )
    }
}

fn parse_notification_severity(value: &str) -> Option<crate::patterns::Severity> {
    match value.to_lowercase().as_str() {
        "info" => Some(crate::patterns::Severity::Info),
        "warning" => Some(crate::patterns::Severity::Warning),
        "critical" => Some(crate::patterns::Severity::Critical),
        _ => None,
    }
}

fn parse_notification_agent_type(value: &str) -> Option<crate::patterns::AgentType> {
    match value.to_lowercase().as_str() {
        "codex" => Some(crate::patterns::AgentType::Codex),
        "claude_code" => Some(crate::patterns::AgentType::ClaudeCode),
        "gemini" => Some(crate::patterns::AgentType::Gemini),
        "wezterm" => Some(crate::patterns::AgentType::Wezterm),
        "unknown" => Some(crate::patterns::AgentType::Unknown),
        _ => None,
    }
}

// =============================================================================
// Config Loading
// =============================================================================

/// CLI overrides applied after env overrides
#[derive(Debug, Default, Clone)]
pub struct ConfigOverrides {
    /// Override log level
    pub log_level: Option<String>,
    /// Override log format (pretty or json)
    pub log_format: Option<LogFormat>,
    /// Override log file path
    pub log_file: Option<String>,
    /// Override storage database path
    pub storage_db_path: Option<String>,
    /// Override metrics enabled flag
    pub metrics_enabled: Option<bool>,
    /// Override metrics bind address
    pub metrics_bind: Option<String>,
    /// Override metrics prefix
    pub metrics_prefix: Option<String>,
}

impl ConfigOverrides {
    fn apply(&self, config: &mut Config) {
        if let Some(ref log_level) = self.log_level {
            config.general.log_level.clone_from(log_level);
        }
        if let Some(log_format) = self.log_format {
            config.general.log_format = log_format;
        }
        if let Some(ref log_file) = self.log_file {
            config.general.log_file = Some(log_file.clone());
        }
        if let Some(ref db_path) = self.storage_db_path {
            config.storage.db_path.clone_from(db_path);
        }
        if let Some(enabled) = self.metrics_enabled {
            config.metrics.enabled = enabled;
        }
        if let Some(ref bind) = self.metrics_bind {
            config.metrics.bind.clone_from(bind);
        }
        if let Some(ref prefix) = self.metrics_prefix {
            config.metrics.prefix.clone_from(prefix);
        }
    }
}

#[derive(Debug, Default)]
struct EnvOverrides {
    log_level: Option<String>,
    log_format: Option<LogFormat>,
    log_file: Option<String>,
    storage_db_path: Option<String>,
    metrics_enabled: Option<bool>,
    metrics_bind: Option<String>,
    metrics_prefix: Option<String>,
}

impl EnvOverrides {
    fn from_env() -> crate::Result<Self> {
        let mut overrides = Self::default();

        if let Ok(value) = std::env::var("FT_LOG_LEVEL") {
            overrides.log_level = Some(value);
        }
        if let Ok(value) = std::env::var("FT_LOG_FORMAT") {
            overrides.log_format = Some(value.parse::<LogFormat>().map_err(crate::Error::Config)?);
        }
        if let Ok(value) = std::env::var("FT_LOG_FILE") {
            overrides.log_file = Some(value);
        }
        if let Ok(value) = std::env::var("FT_STORAGE_DB_PATH") {
            overrides.storage_db_path = Some(value);
        }
        if let Ok(value) = std::env::var("FT_METRICS_ENABLED") {
            overrides.metrics_enabled = Some(parse_env_bool(&value)?);
        }
        if let Ok(value) = std::env::var("FT_METRICS_BIND") {
            overrides.metrics_bind = Some(value);
        }
        if let Ok(value) = std::env::var("FT_METRICS_PREFIX") {
            overrides.metrics_prefix = Some(value);
        }

        Ok(overrides)
    }

    fn apply(self, config: &mut Config) {
        if let Some(log_level) = self.log_level {
            config.general.log_level = log_level;
        }
        if let Some(log_format) = self.log_format {
            config.general.log_format = log_format;
        }
        if let Some(log_file) = self.log_file {
            config.general.log_file = Some(log_file);
        }
        if let Some(db_path) = self.storage_db_path {
            config.storage.db_path = db_path;
        }
        if let Some(enabled) = self.metrics_enabled {
            config.metrics.enabled = enabled;
        }
        if let Some(bind) = self.metrics_bind {
            config.metrics.bind = bind;
        }
        if let Some(prefix) = self.metrics_prefix {
            config.metrics.prefix = prefix;
        }
    }
}

/// Resolved configuration with all computed paths for the active workspace.
#[derive(Debug, Clone, Serialize)]
pub struct EffectiveConfig {
    pub config: Config,
    pub paths: EffectivePaths,
}

/// Filesystem paths derived from the workspace layout at startup.
#[derive(Debug, Clone, Serialize)]
pub struct EffectivePaths {
    pub workspace_root: String,
    pub ft_dir: String,
    pub db_path: String,
    pub lock_path: String,
    pub ipc_socket_path: String,
    pub logs_dir: String,
    pub log_path: String,
    pub crash_dir: String,
    pub diag_dir: String,
}

impl EffectivePaths {
    fn from_layout(layout: &WorkspaceLayout) -> Self {
        Self {
            workspace_root: path_to_string(&layout.root),
            ft_dir: path_to_string(&layout.ft_dir),
            db_path: path_to_string(&layout.db_path),
            lock_path: path_to_string(&layout.lock_path),
            ipc_socket_path: path_to_string(&layout.ipc_socket_path),
            logs_dir: path_to_string(&layout.logs_dir),
            log_path: path_to_string(&layout.log_path),
            crash_dir: path_to_string(&layout.crash_dir),
            diag_dir: path_to_string(&layout.diag_dir),
        }
    }
}

// =============================================================================
// Hot Reload Support
// =============================================================================

/// Settings that can be safely hot-reloaded without restarting the watcher.
///
/// These settings are safe to hot-reload; the runtime will rebuild
/// stateful components (like the pattern engine) when needed.
#[derive(Debug, Clone, PartialEq)]
pub struct HotReloadableConfig {
    // General
    /// Log level (trace, debug, info, warn, error)
    pub log_level: String,

    // Ingest
    /// Base poll interval in milliseconds
    pub poll_interval_ms: u64,
    /// Minimum poll interval (adaptive lower bound)
    pub min_poll_interval_ms: u64,
    /// Maximum concurrent captures
    pub max_concurrent_captures: u32,
    /// Writer queue depth that pauses new capture admission.
    pub ingest_backpressure_threshold: u32,
    /// Operator ceiling for each persisted capture segment.
    pub max_segment_bytes: u32,
    /// Pane priority overrides
    pub pane_priorities: PanePriorityConfig,
    /// Capture budgets
    pub capture_budgets: CaptureBudgetConfig,

    // Storage
    /// Retention period in days
    pub retention_days: u32,
    /// Size-based retention in megabytes
    pub retention_max_mb: u32,
    /// Checkpoint interval in seconds
    pub checkpoint_interval_secs: u32,
    /// Validated and compiled tiered retention policy. The exact shared plan is
    /// carried through the hot-reload channel so maintenance never recompiles
    /// or treats a second raw vector as policy authority.
    pub retention_policy: std::sync::Arc<CompiledRetentionPolicy>,
    /// Periodic cache GC and explicit-VACUUM advisory policy.
    pub gc: crate::gc::CacheGcSettings,

    // Patterns
    /// Pattern detection settings
    pub patterns: PatternsConfig,

    // Workflows
    /// Enabled workflows
    pub workflows_enabled: Vec<String>,
    /// Auto-run allowlist
    pub auto_run_allowlist: Vec<String>,

    // Safety
    /// Trauma guard tuning.
    pub trauma_guard: TraumaGuardConfig,
    /// Connector ingress classification and redaction policy
    /// (`[safety.data_classifier]`). Applied to the live inbound bridge by
    /// `RuntimeHandle::apply_config_update` (ft-172av).
    pub data_classifier: crate::connector_data_classification::ClassifierConfig,
}

impl HotReloadableConfig {
    /// Extract hot-reloadable settings from a full Config.
    ///
    /// # Errors
    ///
    /// Returns a validation error if the configured retention policy cannot be
    /// compiled within its documented resource bounds.
    pub fn from_config(config: &Config) -> crate::Result<Self> {
        let retention_policy = config.storage.compile_retention_policy().map_err(|error| {
            crate::error::ConfigError::ValidationError(format!(
                "hot-reload retention policy is invalid: {error}"
            ))
        })?;
        Ok(Self {
            log_level: config.general.log_level.clone(),
            poll_interval_ms: config.ingest.poll_interval_ms,
            min_poll_interval_ms: config.ingest.min_poll_interval_ms,
            max_concurrent_captures: config.ingest.max_concurrent_captures,
            ingest_backpressure_threshold: config.ingest.backpressure_threshold,
            max_segment_bytes: config.ingest.max_segment_bytes,
            pane_priorities: config.ingest.priorities.clone(),
            capture_budgets: config.ingest.budgets.clone(),
            retention_days: config.storage.retention_days,
            retention_max_mb: config.storage.retention_max_mb,
            checkpoint_interval_secs: config.storage.checkpoint_interval_secs,
            retention_policy,
            gc: config.gc,
            patterns: config.patterns.clone(),
            workflows_enabled: config.workflows.enabled.clone(),
            auto_run_allowlist: config.workflows.auto_run_allowlist.clone(),
            trauma_guard: config.safety.trauma_guard.clone(),
            data_classifier: config.safety.data_classifier.clone(),
        })
    }
}

/// Result of comparing two configs for hot reload.
#[derive(Debug, Clone)]
pub struct HotReloadResult {
    /// Whether the reload is allowed (no forbidden changes)
    pub allowed: bool,
    /// Settings that changed and can be applied
    pub changes: Vec<HotReloadChange>,
    /// Forbidden changes that require a restart
    pub forbidden: Vec<ForbiddenChange>,
}

/// A single hot-reloadable setting that changed.
#[derive(Debug, Clone)]
pub struct HotReloadChange {
    /// Setting name (e.g., "poll_interval_ms")
    pub name: String,
    /// Previous value (as string for display)
    pub old_value: String,
    /// New value (as string for display)
    pub new_value: String,
}

/// A change to a setting that cannot be hot-reloaded.
#[derive(Debug, Clone)]
pub struct ForbiddenChange {
    /// Setting name
    pub name: String,
    /// Reason why this setting cannot be hot-reloaded
    pub reason: String,
}

impl Config {
    /// Compare two configs and determine what can be hot-reloaded.
    ///
    /// Returns `HotReloadResult` indicating whether the reload is allowed
    /// and what changes would be applied.
    #[must_use]
    pub fn diff_for_hot_reload(&self, new_config: &Self) -> HotReloadResult {
        let mut changes = Vec::new();
        let mut forbidden = Vec::new();

        // Check forbidden settings first
        if self.storage.db_path != new_config.storage.db_path {
            forbidden.push(ForbiddenChange {
                name: "storage.db_path".to_string(),
                reason: "Database path cannot be changed at runtime; requires restart".to_string(),
            });
        }

        if self.storage.recorder_backend != new_config.storage.recorder_backend {
            forbidden.push(ForbiddenChange {
                name: "storage.recorder_backend".to_string(),
                reason: "Recorder backend cannot be changed at runtime; requires restart"
                    .to_string(),
            });
        }

        if self.storage.control_plane_backend != new_config.storage.control_plane_backend {
            forbidden.push(ForbiddenChange {
                name: "storage.control_plane_backend".to_string(),
                reason: "Control-plane backend cannot be changed at runtime; requires restart"
                    .to_string(),
            });
        }

        for (name, current, updated) in [
            (
                "storage.recorder_max_total_mb",
                self.storage.recorder_max_total_mb,
                new_config.storage.recorder_max_total_mb,
            ),
            (
                "storage.recorder_roll_mb",
                self.storage.recorder_roll_mb,
                new_config.storage.recorder_roll_mb,
            ),
            (
                "storage.recorder_max_age_hours",
                self.storage.recorder_max_age_hours,
                new_config.storage.recorder_max_age_hours,
            ),
            (
                "storage.recorder_roll_interval_secs",
                self.storage.recorder_roll_interval_secs,
                new_config.storage.recorder_roll_interval_secs,
            ),
        ] {
            if current != updated {
                forbidden.push(ForbiddenChange {
                    name: name.to_string(),
                    reason: "Recorder retention changes require a watcher restart".to_string(),
                });
            }
        }

        if self.storage.scrollback_mmap_cap_mb != new_config.storage.scrollback_mmap_cap_mb {
            forbidden.push(ForbiddenChange {
                name: "storage.scrollback_mmap_cap_mb".to_string(),
                reason: "Per-pane scrollback ring cap changes require a watcher restart"
                    .to_string(),
            });
        }

        if self.alerts != new_config.alerts {
            forbidden.push(ForbiddenChange {
                name: "alerts".to_string(),
                reason: "Usage alert rules and cadence require a watcher restart".to_string(),
            });
        }

        if self.workflows.audit_steps != new_config.workflows.audit_steps {
            forbidden.push(ForbiddenChange {
                name: "workflows.audit_steps".to_string(),
                reason: "Workflow step auditing is captured by the runner; requires restart"
                    .to_string(),
            });
        }

        if self.general.data_dir != new_config.general.data_dir {
            forbidden.push(ForbiddenChange {
                name: "general.data_dir".to_string(),
                reason: "Data directory cannot be changed at runtime; requires restart".to_string(),
            });
        }

        if self.ipc.enabled != new_config.ipc.enabled {
            forbidden.push(ForbiddenChange {
                name: "ipc.enabled".to_string(),
                reason: "IPC enablement cannot be changed at runtime; requires restart".to_string(),
            });
        }

        if self.ipc.socket_path != new_config.ipc.socket_path {
            forbidden.push(ForbiddenChange {
                name: "ipc.socket_path".to_string(),
                reason: "IPC socket path cannot be changed at runtime; requires restart"
                    .to_string(),
            });
        }

        if self.ipc.permissions != new_config.ipc.permissions {
            forbidden.push(ForbiddenChange {
                name: "ipc.permissions".to_string(),
                reason: "IPC socket permissions cannot be changed at runtime; requires restart"
                    .to_string(),
            });
        }

        if self.storage.writer_queue_size != new_config.storage.writer_queue_size {
            forbidden.push(ForbiddenChange {
                name: "storage.writer_queue_size".to_string(),
                reason: "Writer queue size cannot be changed at runtime; requires restart"
                    .to_string(),
            });
        }

        if self.storage.read_pool_size != new_config.storage.read_pool_size {
            forbidden.push(ForbiddenChange {
                name: "storage.read_pool_size".to_string(),
                reason: "Read pool size cannot be changed at runtime; requires restart".to_string(),
            });
        }

        if self.storage.fts != new_config.storage.fts {
            forbidden.push(ForbiddenChange {
                name: "storage.fts".to_string(),
                reason: "Deferred indexing is owned by the storage writer and requires restart"
                    .to_string(),
            });
        }

        if self.fleet_scrollback != new_config.fleet_scrollback {
            forbidden.push(ForbiddenChange {
                name: "fleet_scrollback".to_string(),
                reason: "Fleet scrollback budget settings are captured by the runtime health loop and require restart"
                    .to_string(),
            });
        }

        if self.backpressure != new_config.backpressure {
            forbidden.push(ForbiddenChange {
                name: "backpressure".to_string(),
                reason: "Queue-pressure settings are captured by the runtime controller; requires restart"
                    .to_string(),
            });
        }

        if self.search.daemon != new_config.search.daemon {
            forbidden.push(ForbiddenChange {
                name: "search.daemon".to_string(),
                reason: "Background index repair settings are captured at watcher startup; requires restart"
                    .to_string(),
            });
        }

        if self.backup.scheduled != new_config.backup.scheduled {
            forbidden.push(ForbiddenChange {
                name: "backup.scheduled".to_string(),
                reason: "Scheduled backup settings cannot be changed at runtime; requires restart"
                    .to_string(),
            });
        }

        if self.distributed != new_config.distributed {
            forbidden.push(ForbiddenChange {
                name: "distributed".to_string(),
                reason: "Distributed mode settings cannot be hot-reloaded; requires restart"
                    .to_string(),
            });
        }

        if self.native != new_config.native {
            forbidden.push(ForbiddenChange {
                name: "native".to_string(),
                reason: "Native event listener settings cannot be hot-reloaded; requires restart"
                    .to_string(),
            });
        }

        if self.mcp_client != new_config.mcp_client {
            forbidden.push(ForbiddenChange {
                name: "mcp_client".to_string(),
                reason:
                    "Outbound MCP client settings cannot be changed at runtime; requires restart"
                        .to_string(),
            });
        }

        // Custom patterns may contain literal secrets. Report only the policy
        // section, never the old/new expressions or replacement marker. The
        // full value comparison also covers changes to pattern ordering and
        // every mandatory-redaction flag for directly constructed configs.
        if self.safety.redaction != new_config.safety.redaction {
            forbidden.push(ForbiddenChange {
                name: "safety.redaction".to_string(),
                reason: "Secret redaction policy is captured by persistence and outbound services; requires restart"
                    .to_string(),
            });
        }

        for (key, previous, next) in [
            (
                "safety.capabilities.allow_control_chars",
                self.safety.capabilities.allow_control_chars,
                new_config.safety.capabilities.allow_control_chars,
            ),
            (
                "safety.capabilities.allow_arbitrary_text",
                self.safety.capabilities.allow_arbitrary_text,
                new_config.safety.capabilities.allow_arbitrary_text,
            ),
        ] {
            if previous != next {
                forbidden.push(ForbiddenChange {
                    name: key.to_string(),
                    reason: "Input capabilities are captured by policy engines; requires restart"
                        .to_string(),
                });
            }
        }

        for (key, previous, next) in [
            (
                "safety.reservations.default_ttl_secs",
                self.safety.reservations.default_ttl_secs,
                new_config.safety.reservations.default_ttl_secs,
            ),
            (
                "safety.reservations.max_ttl_secs",
                self.safety.reservations.max_ttl_secs,
                new_config.safety.reservations.max_ttl_secs,
            ),
        ] {
            if previous != next {
                forbidden.push(ForbiddenChange {
                    name: key.to_string(),
                    reason: "Reservation limits are captured by storage handles; requires restart"
                        .to_string(),
                });
            }
        }

        if self.safety.reservations.auto_release_on_complete
            != new_config.safety.reservations.auto_release_on_complete
        {
            forbidden.push(ForbiddenChange {
                name: "safety.reservations.auto_release_on_complete".to_string(),
                reason:
                    "Reservation completion policy is captured by storage handles; requires restart"
                        .to_string(),
            });
        }

        // Check hot-reloadable settings
        if self.general.log_level != new_config.general.log_level {
            changes.push(HotReloadChange {
                name: "general.log_level".to_string(),
                old_value: self.general.log_level.clone(),
                new_value: new_config.general.log_level.clone(),
            });
        }

        if self.ingest.poll_interval_ms != new_config.ingest.poll_interval_ms {
            changes.push(HotReloadChange {
                name: "ingest.poll_interval_ms".to_string(),
                old_value: self.ingest.poll_interval_ms.to_string(),
                new_value: new_config.ingest.poll_interval_ms.to_string(),
            });
        }

        if self.ingest.min_poll_interval_ms != new_config.ingest.min_poll_interval_ms {
            changes.push(HotReloadChange {
                name: "ingest.min_poll_interval_ms".to_string(),
                old_value: self.ingest.min_poll_interval_ms.to_string(),
                new_value: new_config.ingest.min_poll_interval_ms.to_string(),
            });
        }

        if self.ingest.max_concurrent_captures != new_config.ingest.max_concurrent_captures {
            changes.push(HotReloadChange {
                name: "ingest.max_concurrent_captures".to_string(),
                old_value: self.ingest.max_concurrent_captures.to_string(),
                new_value: new_config.ingest.max_concurrent_captures.to_string(),
            });
        }

        if self.ingest.backpressure_threshold != new_config.ingest.backpressure_threshold {
            changes.push(HotReloadChange {
                name: "ingest.backpressure_threshold".to_string(),
                old_value: self.ingest.backpressure_threshold.to_string(),
                new_value: new_config.ingest.backpressure_threshold.to_string(),
            });
        }

        if self.ingest.max_segment_bytes != new_config.ingest.max_segment_bytes {
            changes.push(HotReloadChange {
                name: "ingest.max_segment_bytes".to_string(),
                old_value: self.ingest.max_segment_bytes.to_string(),
                new_value: new_config.ingest.max_segment_bytes.to_string(),
            });
        }

        if self.ingest.priorities != new_config.ingest.priorities {
            changes.push(HotReloadChange {
                name: "ingest.priorities".to_string(),
                old_value: format!("{:?}", self.ingest.priorities),
                new_value: format!("{:?}", new_config.ingest.priorities),
            });
        }

        if self.ingest.budgets != new_config.ingest.budgets {
            changes.push(HotReloadChange {
                name: "ingest.budgets".to_string(),
                old_value: format!("{:?}", self.ingest.budgets),
                new_value: format!("{:?}", new_config.ingest.budgets),
            });
        }

        if self.storage.retention_days != new_config.storage.retention_days {
            changes.push(HotReloadChange {
                name: "storage.retention_days".to_string(),
                old_value: self.storage.retention_days.to_string(),
                new_value: new_config.storage.retention_days.to_string(),
            });
        }

        if self.storage.retention_max_mb != new_config.storage.retention_max_mb {
            changes.push(HotReloadChange {
                name: "storage.retention_max_mb".to_string(),
                old_value: self.storage.retention_max_mb.to_string(),
                new_value: new_config.storage.retention_max_mb.to_string(),
            });
        }

        if self.storage.retention_tiers != new_config.storage.retention_tiers {
            changes.push(HotReloadChange {
                name: "storage.retention_tiers".to_string(),
                // Operator-supplied names and filters may contain sensitive or
                // simply enormous text. Hot-reload logs need bounded work
                // shape, not the policy payload itself.
                old_value: retention_policy_change_summary(&self.storage.retention_tiers),
                new_value: retention_policy_change_summary(&new_config.storage.retention_tiers),
            });
        }

        if self.storage.checkpoint_interval_secs != new_config.storage.checkpoint_interval_secs {
            changes.push(HotReloadChange {
                name: "storage.checkpoint_interval_secs".to_string(),
                old_value: self.storage.checkpoint_interval_secs.to_string(),
                new_value: new_config.storage.checkpoint_interval_secs.to_string(),
            });
        }

        if self.gc.enabled != new_config.gc.enabled {
            changes.push(HotReloadChange {
                name: "gc.enabled".to_string(),
                old_value: self.gc.enabled.to_string(),
                new_value: new_config.gc.enabled.to_string(),
            });
        }

        if self.gc.interval_seconds != new_config.gc.interval_seconds {
            changes.push(HotReloadChange {
                name: "gc.interval_seconds".to_string(),
                old_value: self.gc.interval_seconds.to_string(),
                new_value: new_config.gc.interval_seconds.to_string(),
            });
        }

        if (self.gc.vacuum_threshold - new_config.gc.vacuum_threshold).abs() > f64::EPSILON {
            changes.push(HotReloadChange {
                name: "gc.vacuum_threshold".to_string(),
                old_value: self.gc.vacuum_threshold.to_string(),
                new_value: new_config.gc.vacuum_threshold.to_string(),
            });
        }

        if self.gc.log_report != new_config.gc.log_report {
            changes.push(HotReloadChange {
                name: "gc.log_report".to_string(),
                old_value: self.gc.log_report.to_string(),
                new_value: new_config.gc.log_report.to_string(),
            });
        }

        if self.patterns.packs != new_config.patterns.packs {
            changes.push(HotReloadChange {
                name: "patterns.packs".to_string(),
                old_value: format!("{:?}", self.patterns.packs),
                new_value: format!("{:?}", new_config.patterns.packs),
            });
        }

        if self.patterns.pack_overrides != new_config.patterns.pack_overrides {
            changes.push(HotReloadChange {
                name: "patterns.pack_overrides".to_string(),
                old_value: format!("{:?}", self.patterns.pack_overrides),
                new_value: format!("{:?}", new_config.patterns.pack_overrides),
            });
        }

        if self.patterns.quick_reject_enabled != new_config.patterns.quick_reject_enabled {
            changes.push(HotReloadChange {
                name: "patterns.quick_reject_enabled".to_string(),
                old_value: self.patterns.quick_reject_enabled.to_string(),
                new_value: new_config.patterns.quick_reject_enabled.to_string(),
            });
        }

        if self.workflows.enabled != new_config.workflows.enabled {
            changes.push(HotReloadChange {
                name: "workflows.enabled".to_string(),
                old_value: format!("{:?}", self.workflows.enabled),
                new_value: format!("{:?}", new_config.workflows.enabled),
            });
        }

        if self.workflows.auto_run_allowlist != new_config.workflows.auto_run_allowlist {
            changes.push(HotReloadChange {
                name: "workflows.auto_run_allowlist".to_string(),
                old_value: format!("{:?}", self.workflows.auto_run_allowlist),
                new_value: format!("{:?}", new_config.workflows.auto_run_allowlist),
            });
        }

        if self.safety.trauma_guard.enabled != new_config.safety.trauma_guard.enabled {
            changes.push(HotReloadChange {
                name: "safety.trauma_guard.enabled".to_string(),
                old_value: self.safety.trauma_guard.enabled.to_string(),
                new_value: new_config.safety.trauma_guard.enabled.to_string(),
            });
        }

        if self.safety.trauma_guard.max_consecutive_failures
            != new_config.safety.trauma_guard.max_consecutive_failures
        {
            changes.push(HotReloadChange {
                name: "safety.trauma_guard.max_consecutive_failures".to_string(),
                old_value: self
                    .safety
                    .trauma_guard
                    .max_consecutive_failures
                    .to_string(),
                new_value: new_config
                    .safety
                    .trauma_guard
                    .max_consecutive_failures
                    .to_string(),
            });
        }

        if (self.safety.trauma_guard.similarity_threshold
            - new_config.safety.trauma_guard.similarity_threshold)
            .abs()
            > f64::EPSILON
        {
            changes.push(HotReloadChange {
                name: "safety.trauma_guard.similarity_threshold".to_string(),
                old_value: self.safety.trauma_guard.similarity_threshold.to_string(),
                new_value: new_config
                    .safety
                    .trauma_guard
                    .similarity_threshold
                    .to_string(),
            });
        }

        if self.safety.trauma_guard.window_size != new_config.safety.trauma_guard.window_size {
            changes.push(HotReloadChange {
                name: "safety.trauma_guard.window_size".to_string(),
                old_value: self.safety.trauma_guard.window_size.to_string(),
                new_value: new_config.safety.trauma_guard.window_size.to_string(),
            });
        }

        if self.safety.trauma_guard.recurrence_window_secs
            != new_config.safety.trauma_guard.recurrence_window_secs
        {
            changes.push(HotReloadChange {
                name: "safety.trauma_guard.recurrence_window_secs".to_string(),
                old_value: self.safety.trauma_guard.recurrence_window_secs.to_string(),
                new_value: new_config
                    .safety
                    .trauma_guard
                    .recurrence_window_secs
                    .to_string(),
            });
        }

        // The classifier carries a hash salt, so the change report names the
        // section and policy counts but never echoes its values.
        if self.safety.data_classifier != new_config.safety.data_classifier {
            changes.push(HotReloadChange {
                name: "safety.data_classifier".to_string(),
                old_value: format!(
                    "{} operator policies (settings redacted)",
                    self.safety.data_classifier.policies.len()
                ),
                new_value: format!(
                    "{} operator policies (settings redacted)",
                    new_config.safety.data_classifier.policies.len()
                ),
            });
        }

        if self.kitty_graphics.enable_kitty_graphics
            != new_config.kitty_graphics.enable_kitty_graphics
        {
            changes.push(HotReloadChange {
                name: "kitty_graphics.enable_kitty_graphics".to_string(),
                old_value: self.kitty_graphics.enable_kitty_graphics.to_string(),
                new_value: new_config.kitty_graphics.enable_kitty_graphics.to_string(),
            });
        }

        HotReloadResult {
            allowed: forbidden.is_empty(),
            changes,
            forbidden,
        }
    }

    /// Get the hot-reloadable subset of this config.
    ///
    /// # Errors
    ///
    /// Returns an error if the retention policy is invalid.
    pub fn hot_reloadable(&self) -> crate::Result<HotReloadableConfig> {
        HotReloadableConfig::from_config(self)
    }
}

impl std::fmt::Display for HotReloadResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.forbidden.is_empty() && self.changes.is_empty() {
            return write!(f, "No configuration changes detected");
        }

        if !self.forbidden.is_empty() {
            writeln!(f, "Forbidden changes (require restart):")?;
            for fc in &self.forbidden {
                writeln!(f, "  - {}: {}", fc.name, fc.reason)?;
            }
        }

        if !self.changes.is_empty() {
            writeln!(f, "Hot-reloadable changes:")?;
            for c in &self.changes {
                writeln!(f, "  - {}: {} -> {}", c.name, c.old_value, c.new_value)?;
            }
        }

        Ok(())
    }
}

/// Resolve the configuration file path according to the canonical precedence:
/// 1. Explicit path (e.g. CLI `--config <path>`)
/// 2. Workspace-local configuration via `FT_WORKSPACE` (`$FT_WORKSPACE/.ft/config.toml`, `$FT_WORKSPACE/.ft/ft.toml`, `$FT_WORKSPACE/ft.toml`)
/// 3. Current working directory (`./.ft/config.toml`, `./.ft/ft.toml`, `./ft.toml`)
/// 4. Platform user configuration (`$XDG_CONFIG_HOME/ft/ft.toml` or `~/.config/ft/ft.toml`)
#[must_use]
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    let workspace_env = std::env::var("FT_WORKSPACE").ok();
    resolve_config_path_from(explicit, workspace_env.as_deref())
}

/// Resolve the configuration file path using an explicit workspace environment string.
#[must_use]
pub fn resolve_config_path_from(
    explicit: Option<&Path>,
    workspace_env: Option<&str>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }

    // 1. Check FT_WORKSPACE if provided
    if let Some(workspace) = workspace_env {
        let ws_path = PathBuf::from(workspace);
        let candidate = ws_path.join(".ft").join("config.toml");
        if candidate.exists() {
            return Some(candidate);
        }
        let candidate = ws_path.join(".ft").join("ft.toml");
        if candidate.exists() {
            return Some(candidate);
        }
        let candidate = ws_path.join("ft.toml");
        if candidate.exists() {
            return Some(candidate);
        }
    }

    // 2. Check current working directory workspace / local config
    let cwd_ft_config = Path::new(".ft").join("config.toml");
    if cwd_ft_config.exists() {
        return Some(cwd_ft_config);
    }
    let cwd_ft_toml = Path::new(".ft").join("ft.toml");
    if cwd_ft_toml.exists() {
        return Some(cwd_ft_toml);
    }
    let cwd_config = Path::new("ft.toml");
    if cwd_config.exists() {
        return Some(cwd_config.to_path_buf());
    }

    // 3. Check platform user config directory
    if let Some(dir) = dirs_config_path() {
        let config_path = dir.join("ft.toml");
        if config_path.exists() {
            return Some(config_path);
        }
        let config_path = dir.join("config.toml");
        if config_path.exists() {
            return Some(config_path);
        }
    }

    None
}

/// Resolve the default ft config directory even when platform helpers are unavailable.
#[must_use]
pub fn default_config_dir() -> PathBuf {
    dirs_config_path().unwrap_or_else(relative_fallback_config_dir)
}

impl Config {
    /// Load validated configuration from default locations.
    ///
    /// Search order:
    /// 1. Explicit path
    /// 2. $FT_WORKSPACE/.ft/config.toml (or ft.toml)
    /// 3. ./.ft/config.toml (or ./ft.toml)
    /// 4. $XDG_CONFIG_HOME/ft/ft.toml or ~/.config/ft/ft.toml
    /// 5. Default values
    pub fn load() -> crate::Result<Self> {
        let mut config = Self::load_unvalidated()?;
        config.normalize_paths();
        config.validate()?;
        Ok(config)
    }

    /// Load configuration from default locations without semantic validation.
    ///
    /// This is for parse/inspect flows that must preserve invalid config long
    /// enough to report or edit it. Runtime callers should use [`Self::load`]
    /// or [`Self::load_with_overrides`].
    pub fn load_unvalidated() -> crate::Result<Self> {
        if let Some(config_path) = resolve_config_path(None) {
            return Self::load_from_unvalidated(&config_path);
        }

        // Return defaults
        Ok(Self::default())
    }

    /// Load validated configuration from a specific path.
    pub fn load_from(path: &std::path::Path) -> crate::Result<Self> {
        let mut config = Self::load_from_unvalidated(path)?;
        config.normalize_paths();
        config.validate()?;
        Ok(config)
    }

    /// Load configuration from a specific path without semantic validation.
    pub fn load_from_unvalidated(path: &std::path::Path) -> crate::Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            crate::error::ConfigError::ReadFailed(path.display().to_string(), e.to_string())
        })?;

        Self::from_toml_unvalidated(&content)
    }

    /// Parse, normalize, and validate configuration from a TOML string.
    pub fn from_toml(content: &str) -> crate::Result<Self> {
        let mut config = Self::from_toml_unvalidated(content)?;
        config.normalize_paths();
        config.validate()?;
        Ok(config)
    }

    /// Parse configuration from a TOML string without semantic validation.
    ///
    /// Use this only for config inspection, editing, or tests that deliberately
    /// assert the boundary between deserialization and validation.
    pub fn from_toml_unvalidated(content: &str) -> crate::Result<Self> {
        toml::from_str(content)
            .map_err(|e| crate::error::ConfigError::ParseFailed(e.to_string()).into())
    }

    /// Serialize configuration to TOML string
    pub fn to_toml(&self) -> crate::Result<String> {
        toml::to_string_pretty(self)
            .map_err(|e| crate::error::ConfigError::SerializeFailed(e.to_string()).into())
    }

    /// Load configuration with overrides and validation
    ///
    /// Resolution order: defaults -> config file -> env -> CLI overrides.
    pub fn load_with_overrides(
        config_path: Option<&Path>,
        strict: bool,
        overrides: &ConfigOverrides,
    ) -> crate::Result<Self> {
        let mut config = match config_path {
            Some(path) => {
                if path.exists() {
                    Self::load_from_unvalidated(path)?
                } else if strict {
                    return Err(crate::error::ConfigError::FileNotFound(
                        path.display().to_string(),
                    )
                    .into());
                } else {
                    Self::default()
                }
            }
            None => Self::load_unvalidated()?,
        };

        let env_overrides = EnvOverrides::from_env()?;
        env_overrides.apply(&mut config);
        overrides.apply(&mut config);
        config.normalize_paths();
        config.validate()?;

        Ok(config)
    }

    /// Build a resolved, effective view of the config including workspace paths
    pub fn effective_config(
        &self,
        workspace_root: Option<&Path>,
    ) -> crate::Result<EffectiveConfig> {
        let layout = self.workspace_layout(workspace_root)?;
        Ok(EffectiveConfig {
            config: self.clone(),
            paths: EffectivePaths::from_layout(&layout),
        })
    }

    /// Normalize path fields by expanding tildes
    pub fn normalize_paths(&mut self) {
        let data_dir = expand_tilde(&self.general.data_dir);
        self.general.data_dir = path_to_string(&data_dir);

        if let Some(log_file) = self.general.log_file.take() {
            let log_path = expand_tilde(&log_file);
            self.general.log_file = Some(path_to_string(&log_path));
        }

        let db_path = expand_tilde(&self.storage.db_path);
        self.storage.db_path = path_to_string(&db_path);

        if let Some(path) = self.vendored.mux_socket_path.take() {
            let mux_path = expand_tilde(&path);
            self.vendored.mux_socket_path = Some(path_to_string(&mux_path));
        }
        for path in &mut self.vendored.sharding.socket_paths {
            let expanded = expand_tilde(path);
            *path = path_to_string(&expanded);
        }

        let ipc_path = expand_tilde(&self.ipc.socket_path);
        self.ipc.socket_path = path_to_string(&ipc_path);

        let native_path = expand_tilde(&self.native.socket_path);
        self.native.socket_path = path_to_string(&native_path);

        if let Some(dest) = self.backup.scheduled.destination.take() {
            let dest_path = expand_tilde(&dest);
            self.backup.scheduled.destination = Some(path_to_string(&dest_path));
        }

        for target in &mut self.sync.targets {
            if !target.root.trim().is_empty() {
                let root_path = expand_tilde(&target.root);
                target.root = path_to_string(&root_path);
            }
        }

        for allow in &mut self.sync.allow_paths {
            let allow_path = expand_tilde(allow);
            *allow = path_to_string(&allow_path);
        }

        for deny in &mut self.sync.deny_paths {
            let deny_path = expand_tilde(deny);
            *deny = path_to_string(&deny_path);
        }

        if let Some(cert) = self.distributed.tls.cert_path.take() {
            let cert_path = expand_tilde(&cert);
            self.distributed.tls.cert_path = Some(path_to_string(&cert_path));
        }
        if let Some(key) = self.distributed.tls.key_path.take() {
            let key_path = expand_tilde(&key);
            self.distributed.tls.key_path = Some(path_to_string(&key_path));
        }
        if let Some(ca) = self.distributed.tls.client_ca_path.take() {
            let ca_path = expand_tilde(&ca);
            self.distributed.tls.client_ca_path = Some(path_to_string(&ca_path));
        }

        for path in &mut self.mcp_client.discovery_paths {
            let expanded = expand_tilde(path);
            *path = path_to_string(&expanded);
        }
    }

    /// Resolve the configured recorder backend without performing any I/O.
    pub fn recorder_backend_selection(
        &self,
    ) -> Result<
        crate::recorder_storage::RecorderBackendSelection,
        crate::recorder_storage::RecorderBackendSelectionError,
    > {
        self.storage.recorder_backend_selection()
    }

    /// Validate semantic constraints
    pub fn validate(&self) -> crate::Result<()> {
        self.recorder_backend_selection()
            .map_err(crate::error::ConfigError::RecorderBackendSelection)?;

        self.alerts
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        if let Some(transport) = &self.safety.connector_transport {
            transport
                .validate(&self.safety.connector_host_runtime)
                .map_err(|error| crate::error::ConfigError::ValidationError(error.to_string()))?;
        }

        if self.ingest.min_poll_interval_ms == 0 {
            return Err(crate::error::ConfigError::ValidationError(
                "ingest.min_poll_interval_ms must be >= 1".to_string(),
            )
            .into());
        }

        if self.ingest.poll_interval_ms < self.ingest.min_poll_interval_ms {
            return Err(crate::error::ConfigError::ValidationError(format!(
                "ingest.poll_interval_ms ({}) must be >= ingest.min_poll_interval_ms ({})",
                self.ingest.poll_interval_ms, self.ingest.min_poll_interval_ms
            ))
            .into());
        }

        if self.ingest.max_concurrent_captures == 0 {
            return Err(crate::error::ConfigError::ValidationError(
                "ingest.max_concurrent_captures must be >= 1".to_string(),
            )
            .into());
        }

        self.ingest
            .panes
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.ingest
            .priorities
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        crate::backup::BackupSchedule::parse(&self.backup.scheduled.schedule)?;

        self.storage
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.gc
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.fleet_scrollback
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.backpressure
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        // The production controller consumes enablement, queue thresholds
        // and hysteresis. Sampling follows maintenance and fleet actions use
        // the fleet coordinator's policy; these older action knobs have no
        // effect there. Do not silently accept custom values for them.
        let backpressure_defaults = crate::backpressure::BackpressureConfig::default();
        for (key, changed) in [
            (
                "backpressure.check_interval_ms",
                self.backpressure.check_interval_ms != backpressure_defaults.check_interval_ms,
            ),
            (
                "backpressure.idle_poll_backoff_factor",
                self.backpressure.idle_poll_backoff_factor.to_bits()
                    != backpressure_defaults.idle_poll_backoff_factor.to_bits(),
            ),
            (
                "backpressure.skip_detection_ratio",
                self.backpressure.skip_detection_ratio.to_bits()
                    != backpressure_defaults.skip_detection_ratio.to_bits(),
            ),
            (
                "backpressure.pause_ratio",
                self.backpressure.pause_ratio.to_bits()
                    != backpressure_defaults.pause_ratio.to_bits(),
            ),
            (
                "backpressure.max_buffered_segments",
                self.backpressure.max_buffered_segments
                    != backpressure_defaults.max_buffered_segments,
            ),
            (
                "backpressure.recovery_resume_interval_ms",
                self.backpressure.recovery_resume_interval_ms
                    != backpressure_defaults.recovery_resume_interval_ms,
            ),
        ] {
            if changed {
                return Err(crate::error::ConfigError::ValidationError(
                    parsed_but_unconsumed_config_key_message(
                        key,
                        "the runtime uses maintenance sampling and fleet-coordinator actions",
                    ),
                )
                .into());
            }
        }

        if self.workflows.max_concurrent == 0 {
            return Err(crate::error::ConfigError::ValidationError(
                "workflows.max_concurrent must be >= 1".to_string(),
            )
            .into());
        }

        if self.metrics.bind.trim().is_empty() {
            return Err(crate::error::ConfigError::ValidationError(
                "metrics.bind must not be empty".to_string(),
            )
            .into());
        }

        if self.ipc.enabled && self.ipc.socket_path.trim().is_empty() {
            return Err(crate::error::ConfigError::ValidationError(
                "ipc.socket_path must not be empty when ipc.enabled=true".to_string(),
            )
            .into());
        }

        self.ipc
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        if self.native.enabled && self.native.socket_path.trim().is_empty() {
            return Err(crate::error::ConfigError::ValidationError(
                "native.socket_path must not be empty when native.enabled=true".to_string(),
            )
            .into());
        }

        self.workflows
            .compaction_prompts
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.sync
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.notifications
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.search
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.kitty_graphics
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        // br-ft-qhhb3: surface user smart-selection pattern errors
        // (empty name, duplicate, invalid regex) at config-load time
        // instead of silently dropping them. Every error renders with
        // the offending entry's index + name; the toml parser already
        // attached line numbers to the surrounding parse step, so an
        // operator hitting a bad pattern sees both the toml line
        // context and the structured per-entry diagnostic.
        self.smart_selection
            .validate_into_result()
            .map_err(crate::error::ConfigError::ValidationError)?;

        // Bring custom policy rules into the same load-time validation regime as
        // every sibling rule-list (pane filters, priorities, smart-selection):
        // surface an invalid `command_patterns` regex or a duplicate/empty rule
        // id now, instead of letting the rule load and then silently never-match
        // at evaluation time (the evaluator compiles command regexes with
        // `regex::Regex::new(..).unwrap_or(false)`).
        self.safety
            .rules
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        let tuning_errors = self.tuning.validate();
        if !tuning_errors.is_empty() {
            return Err(
                crate::error::ConfigError::ValidationError(tuning_errors.join("; ")).into(),
            );
        }

        let wire_limits = crate::wire_protocol::resolve_limits(Some(&self.tuning.wire_protocol));
        self.distributed
            .validate(wire_limits)
            .map_err(crate::error::ConfigError::ValidationError)?;

        self.mcp_client
            .validate()
            .map_err(crate::error::ConfigError::ValidationError)?;

        for (field, value) in [
            (
                "vendored.mux_pool.max_connections",
                self.vendored.mux_pool.max_connections,
            ),
            (
                "vendored.mux_pool.pipeline_depth",
                self.vendored.mux_pool.pipeline_depth,
            ),
            (
                "vendored.mux_pool.max_frame_bytes",
                self.vendored.mux_pool.max_frame_bytes,
            ),
            (
                "vendored.mux_pool.max_outbound_codec_bytes",
                self.vendored.mux_pool.max_outbound_codec_bytes,
            ),
            (
                "vendored.mux_pool.max_outbound_in_flight_requests",
                self.vendored.mux_pool.max_outbound_in_flight_requests,
            ),
        ] {
            if value == 0 {
                return Err(crate::error::ConfigError::ValidationError(format!(
                    "{field} must be >= 1"
                ))
                .into());
            }
        }

        if self.vendored.sharding.enabled {
            if self.vendored.sharding.socket_paths.len() < 2 {
                return Err(crate::error::ConfigError::ValidationError(
                    "vendored.sharding.enabled=true requires at least 2 socket_paths".to_string(),
                )
                .into());
            }
            let max_shards = crate::sharding::MAX_SHARD_ID + 1;
            if self.vendored.sharding.socket_paths.len() > max_shards {
                return Err(crate::error::ConfigError::ValidationError(format!(
                    "vendored.sharding supports at most {max_shards} socket_paths ({} shard-id bits)",
                    crate::sharding::SHARD_ID_BITS
                ))
                .into());
            }

            if self
                .vendored
                .sharding
                .socket_paths
                .iter()
                .any(|path| path.trim().is_empty())
            {
                return Err(crate::error::ConfigError::ValidationError(
                    "vendored.sharding.socket_paths entries must not be empty".to_string(),
                )
                .into());
            }
        }

        // ft-1t4o4: reject unsupported safety controls individually instead of
        // silently accepting no-effect customization. Wired controls have their
        // own validation and must remain configurable. Default values of the
        // remaining unsupported fields preserve existing deployments.
        // [safety.redaction] patterns + placeholder are wired into PolicyEngine's
        // Redactor (ft-mgy5t2.17). Disabling mandatory secret redaction flags
        // (`enabled`, `redact_audit`, `redact_segments`) remains fail-closed.
        let redaction = &self.safety.redaction;
        if redaction.placeholder.trim().is_empty() {
            return Err(crate::error::ConfigError::ValidationError(
                "safety.redaction.placeholder must be non-empty".to_string(),
            )
            .into());
        }
        for raw_pattern in &redaction.patterns {
            let trimmed = raw_pattern.trim();
            if !trimmed.is_empty() {
                if regex::Regex::new(trimmed).is_err() {
                    // A custom pattern may itself be a literal secret. Neither
                    // the pattern nor regex diagnostics may escape validation.
                    return Err(crate::error::ConfigError::ValidationError(
                        "safety.redaction.patterns contains an invalid regex".to_string(),
                    )
                    .into());
                }
            }
        }
        let mut unhonored_safety: Vec<&'static str> = Vec::new();
        if !redaction.enabled || !redaction.redact_audit || !redaction.redact_segments {
            unhonored_safety.push(
                "safety.redaction (enabled/redact_audit/redact_segments cannot be disabled; \
                 built-in secret redaction is mandatory)",
            );
        }
        let capability_defaults = CapabilityConfig::default();
        if self.safety.capabilities.allow_non_agent_panes
            != capability_defaults.allow_non_agent_panes
        {
            unhonored_safety.push(
                "safety.capabilities.allow_non_agent_panes (production input paths do not yet \
                 supply authoritative agent identity)",
            );
        }
        if self.safety.capabilities.confirm_dangerous_patterns
            != capability_defaults.confirm_dangerous_patterns
        {
            unhonored_safety.push(
                "safety.capabilities.confirm_dangerous_patterns (dangerous command handling \
                 is governed by safety.command_gate)",
            );
        }
        let reservations = &self.safety.reservations;
        if reservations.default_ttl_secs == 0
            || reservations.max_ttl_secs < reservations.default_ttl_secs
            || reservations.max_ttl_secs > (i64::MAX / 1000) as u64
        {
            return Err(crate::error::ConfigError::ValidationError(
                "safety.reservations requires 1 <= default_ttl_secs <= max_ttl_secs and TTLs representable as signed milliseconds"
                    .to_string(),
            )
            .into());
        }
        let reservation_defaults = ReservationConfig::default();
        if reservations.conflict_behavior != reservation_defaults.conflict_behavior {
            unhonored_safety.push(
                "safety.reservations.conflict_behavior (active reservation conflicts are always denied)",
            );
        }
        if serde_json::to_value(&self.safety.semantic_shock).ok()
            != serde_json::to_value(SemanticShockSafetyConfig::default()).ok()
        {
            unhonored_safety.push(
                "safety.semantic_shock (no runtime SemanticShockResponder is wired — anomalies are \
                 never surfaced or paused)",
            );
        }
        if self.safety.approval.require_reapproval_on_failure
            != ApprovalConfig::default().require_reapproval_on_failure
        {
            unhonored_safety.push(
                "safety.approval.require_reapproval_on_failure (read nowhere — no effect on the \
                 approval path)",
            );
        }
        if !unhonored_safety.is_empty() {
            return Err(crate::error::ConfigError::ValidationError(format!(
                "ft-1t4o4: the following [safety.*] settings are configured but NOT honored by any \
                 production consumer, so they would silently take no effect; rejecting fail-closed \
                 to avoid a false sense of safety: {}. Revert these to their defaults until they \
                 are wired to their runtime consumers.",
                unhonored_safety.join("; ")
            ))
            .into());
        }

        // ft-ta5as: gap recording remains unconditional; disabling it would
        // silently lose replay-fidelity information. No percentage heuristic
        // consumes gap_detection_threshold_percent either. Keep both controls
        // fail-closed while validating the live pressure and segment limits
        // independently.
        let ingest_default = IngestConfig::default();
        let mut unhonored_ingest: Vec<&'static str> = Vec::new();
        if self.ingest.backpressure_threshold == 0 {
            return Err(crate::error::ConfigError::ValidationError(
                "ingest.backpressure_threshold must be > 0".to_string(),
            )
            .into());
        }
        if self.ingest.gap_detection != ingest_default.gap_detection {
            unhonored_ingest.push(
                "ingest.gap_detection (ignored — capture-gap recording is unconditional; disabling \
                 it is intentionally not honored to avoid silent replay-fidelity holes)",
            );
        }
        if self.ingest.gap_detection_threshold_percent
            != ingest_default.gap_detection_threshold_percent
        {
            unhonored_ingest.push(
                "ingest.gap_detection_threshold_percent (ignored — no overlap/percentage heuristic \
                 consumes it)",
            );
        }
        if self.ingest.max_segment_bytes < 1024 {
            return Err(crate::error::ConfigError::ValidationError(
                "ingest.max_segment_bytes must be >= 1024".to_string(),
            )
            .into());
        }
        if !unhonored_ingest.is_empty() {
            return Err(crate::error::ConfigError::ValidationError(format!(
                "ft-ta5as: the following [ingest] settings are configured but NOT honored by any \
                 production consumer, so they would silently take no effect; rejecting fail-closed \
                 to avoid misleading tuning: {}. Revert these to their defaults until they are \
                 wired to their runtime consumers.",
                unhonored_ingest.join("; ")
            ))
            .into());
        }

        // ft-mgy5t2.17: general.workspace replaces the current directory as
        // the last-resort workspace root. A relative value would still depend
        // on where ft was started, which is what the setting exists to avoid.
        if let Some(workspace) = self.general.workspace.as_deref()
            && !(workspace == "~"
                || workspace.starts_with("~/")
                || Path::new(workspace).is_absolute())
        {
            return Err(crate::error::ConfigError::ValidationError(format!(
                "general.workspace must be an absolute path or start with ~/ (got {workspace:?})"
            ))
            .into());
        }

        // ft-l3m07: parsed-but-inert keys fail closed when customized, so an
        // operator is never misled into thinking they took effect. Defaults
        // stay accepted.
        #[cfg(not(feature = "sync"))]
        if let Some(target) = self
            .sync
            .targets
            .iter()
            .find(|target| target.default_direction != SyncDirection::default())
        {
            return Err(crate::error::ConfigError::ValidationError(
                parsed_but_unconsumed_config_key_message(
                    &format!("sync.targets[{}].default_direction", target.name),
                    "target-default transfers require a build with the sync feature",
                ),
            )
            .into());
        }
        let mut packs_with_extra: Vec<&str> = self
            .patterns
            .pack_overrides
            .iter()
            .filter(|(_, pack)| !pack.extra.is_empty())
            .map(|(name, _)| name.as_str())
            .collect();
        if !packs_with_extra.is_empty() {
            packs_with_extra.sort_unstable();
            return Err(crate::error::ConfigError::ValidationError(
                parsed_but_unconsumed_config_key_message(
                    &format!(
                        "patterns.pack_overrides.{{{}}}.extra",
                        packs_with_extra.join(",")
                    ),
                    "pack overrides apply only disabled_rules and severity_overrides",
                ),
            )
            .into());
        }

        Ok(())
    }

    /// Get the effective data directory (with ~ expansion)
    #[must_use]
    pub fn effective_data_dir(&self) -> std::path::PathBuf {
        expand_tilde(&self.general.data_dir)
    }

    /// Resolve the workspace root (CLI override > FT_WORKSPACE >
    /// general.workspace > current dir)
    pub fn resolve_workspace_root(&self, explicit: Option<&Path>) -> crate::Result<PathBuf> {
        let env_path = std::env::var("FT_WORKSPACE").ok();
        resolve_workspace_root_with_env(
            explicit,
            env_path.as_deref(),
            self.general.workspace.as_deref(),
        )
    }

    /// Resolve workspace layout paths for a given workspace root
    pub fn workspace_layout(&self, explicit: Option<&Path>) -> crate::Result<WorkspaceLayout> {
        let root = self.resolve_workspace_root(explicit)?;
        Ok(WorkspaceLayout::new(root, &self.storage, &self.ipc))
    }

    /// Get the effective database path for a workspace root
    #[must_use]
    pub fn effective_db_path(&self, workspace_root: &Path) -> PathBuf {
        let db_path = Path::new(&self.storage.db_path);
        if db_path.is_absolute() {
            db_path.to_path_buf()
        } else {
            workspace_root.join(".ft").join(db_path)
        }
    }
}

// =============================================================================
// Workspace Layout
// =============================================================================

/// Resolved filesystem layout for a workspace
#[derive(Debug, Clone)]
pub struct WorkspaceLayout {
    /// Workspace root directory
    pub root: PathBuf,
    /// Workspace state directory (.ft)
    pub ft_dir: PathBuf,
    /// SQLite database path
    pub db_path: PathBuf,
    /// Watcher lock path
    pub lock_path: PathBuf,
    /// IPC socket path
    pub ipc_socket_path: PathBuf,
    /// Logs directory
    pub logs_dir: PathBuf,
    /// Watcher log file path
    pub log_path: PathBuf,
    /// Crash reports directory
    pub crash_dir: PathBuf,
    /// Diagnostics bundle directory
    pub diag_dir: PathBuf,
}

impl WorkspaceLayout {
    /// Create a new workspace layout for the given root
    #[must_use]
    pub fn new(root: PathBuf, storage: &StorageConfig, ipc: &IpcConfig) -> Self {
        let ft_dir = root.join(".ft");
        let expanded_db_path = expand_tilde(&storage.db_path);
        let db_path = if expanded_db_path.is_absolute() {
            expanded_db_path
        } else {
            ft_dir.join(expanded_db_path)
        };
        let lock_path = ft_dir.join("watch.lock");
        let ipc_socket_path = resolve_ipc_socket_path(&ft_dir, ipc);
        let logs_dir = ft_dir.join("logs");
        let log_path = logs_dir.join("ft-watch.log");
        let crash_dir = ft_dir.join("crash");
        let diag_dir = ft_dir.join("diag");

        Self {
            root,
            ft_dir,
            db_path,
            lock_path,
            ipc_socket_path,
            logs_dir,
            log_path,
            crash_dir,
            diag_dir,
        }
    }

    /// Directory for session recordings (.war files).
    #[must_use]
    pub fn recordings_dir(&self) -> PathBuf {
        self.ft_dir.join("recordings")
    }

    /// Directory for portable, offline-verifiable checkpoint/scrollback artifacts.
    #[must_use]
    pub fn checkpoint_artifacts_dir(&self) -> PathBuf {
        self.ft_dir.join("checkpoint-artifacts")
    }

    /// Ensure workspace directories exist and are writable
    pub fn ensure_directories(&self) -> crate::Result<()> {
        ensure_dir(&self.ft_dir)?;
        ensure_dir(&self.logs_dir)?;
        ensure_dir(&self.crash_dir)?;
        ensure_dir(&self.diag_dir)?;
        Ok(())
    }
}

fn resolve_ipc_socket_path(ft_dir: &Path, ipc: &IpcConfig) -> PathBuf {
    let raw = if ipc.socket_path.trim().is_empty() {
        "ipc.sock"
    } else {
        ipc.socket_path.as_str()
    };
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        let path = ft_dir.join(candidate);
        if path.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
            return path;
        }
        short_private_socket_path(&path, &private_runtime_dirs()).unwrap_or(path)
    }
}

/// Longest unix socket path every supported platform accepts: `sun_path` is
/// 104 bytes on macOS (108 on Linux), including the terminating NUL.
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;

/// Per-user directories a socket may live in: `$XDG_RUNTIME_DIR`, and on
/// macOS the per-user `$TMPDIR`. Never a shared `/tmp`, where another user
/// could squat the name.
fn private_runtime_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        dirs.push(PathBuf::from(runtime));
    }
    if cfg!(target_os = "macos") {
        dirs.push(std::env::temp_dir());
    }
    dirs
}

/// A deep workspace's `.ft/ipc.sock` exceeds `sun_path`, so the watcher could
/// not bind it and `ft robot` could not reach the watcher. Such a socket moves
/// to `<private dir>/ft-ipc-<hash of its intended path>.sock`: the watcher and
/// every client derive the same name. The directory must be owned by this
/// user and not group/world-writable; otherwise the long path is kept and
/// binding fails with its usual error.
fn short_private_socket_path(intended: &Path, dirs: &[PathBuf]) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(intended.as_os_str().as_encoded_bytes());
    let name = format!("ft-ipc-{}.sock", hex::encode(&digest[..8]));
    dirs.iter()
        .filter(|dir| directory_is_private_to_this_user(dir))
        .map(|dir| dir.join(&name))
        .find(|path| path.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES)
}

#[cfg(unix)]
fn directory_is_private_to_this_user(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    std::fs::metadata(dir).is_ok_and(|metadata| {
        metadata.is_dir()
            && metadata.uid() == rustix::process::getuid().as_raw()
            && metadata.mode() & 0o022 == 0
    })
}

#[cfg(not(unix))]
fn directory_is_private_to_this_user(_dir: &Path) -> bool {
    false
}

/// Warning for paths that are more permissive than expected.
#[derive(Debug, Clone)]
pub struct PermissionWarning {
    pub label: &'static str,
    pub path: PathBuf,
    pub expected_mode: u32,
    pub actual_mode: u32,
}

/// Collect permission warnings for known sensitive paths.
#[must_use]
pub fn collect_permission_warnings(
    layout: &WorkspaceLayout,
    config_path: Option<&Path>,
    log_file_override: Option<&Path>,
    ipc: &IpcConfig,
) -> Vec<PermissionWarning> {
    let mut warnings = Vec::new();

    if let Some(warning) = check_permission(&layout.ft_dir, 0o700, "workspace dir") {
        warnings.push(warning);
    }
    if let Some(warning) = check_permission(&layout.logs_dir, 0o700, "logs dir") {
        warnings.push(warning);
    }
    if let Some(warning) = check_permission(&layout.crash_dir, 0o700, "crash dir") {
        warnings.push(warning);
    }
    if let Some(warning) = check_permission(&layout.diag_dir, 0o700, "diagnostics dir") {
        warnings.push(warning);
    }
    if let Some(warning) = check_permission(&layout.db_path, 0o600, "database") {
        warnings.push(warning);
    }
    if let Some(warning) = check_permission(&layout.log_path, 0o600, "watcher log") {
        warnings.push(warning);
    }
    if let Some(warning) = check_permission(&layout.lock_path, 0o644, "lock file") {
        warnings.push(warning);
    }
    if ipc.enabled {
        if let Some(warning) =
            check_permission(&layout.ipc_socket_path, ipc.permissions, "ipc socket")
        {
            warnings.push(warning);
        }
    }
    if let Some(path) = config_path {
        if let Some(warning) = check_permission(path, 0o600, "config file") {
            warnings.push(warning);
        }
    }
    if let Some(path) = log_file_override {
        if let Some(warning) = check_permission(path, 0o600, "log file") {
            warnings.push(warning);
        }
    }

    warnings
}

#[cfg(unix)]
fn check_permission(
    path: &Path,
    expected_mode: u32,
    label: &'static str,
) -> Option<PermissionWarning> {
    let metadata = std::fs::metadata(path).ok()?;
    let actual_mode = metadata.permissions().mode() & 0o777;
    if actual_mode & !expected_mode != 0 {
        Some(PermissionWarning {
            label,
            path: path.to_path_buf(),
            expected_mode,
            actual_mode,
        })
    } else {
        None
    }
}

#[cfg(not(unix))]
fn check_permission(
    _path: &Path,
    _expected_mode: u32,
    _label: &'static str,
) -> Option<PermissionWarning> {
    None
}

/// Get the config directory path (XDG on Linux, Library on macOS)
fn dirs_config_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().map(|h| h.join("Library").join("Application Support").join("ft"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var("XDG_CONFIG_HOME")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
            .map(|p| p.join("ft"))
    }
}

fn relative_fallback_config_dir() -> PathBuf {
    PathBuf::from(".config").join("ft")
}

/// Expand ~ to home directory
fn expand_tilde(path: &str) -> std::path::PathBuf {
    if path == "~" {
        return dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from(path));
    }
    if let Some(suffix) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(suffix);
        }
    }
    std::path::PathBuf::from(path)
}

fn resolve_path(path: &Path) -> crate::Result<PathBuf> {
    let expanded = path
        .to_str()
        .map_or_else(|| path.to_path_buf(), expand_tilde);

    if expanded.is_absolute() {
        Ok(expanded)
    } else {
        let cwd = std::env::current_dir().map_err(|e| {
            crate::error::ConfigError::ValidationError(format!(
                "Failed to resolve current directory: {e}"
            ))
        })?;
        Ok(cwd.join(expanded))
    }
}

fn bind_addr_is_loopback(bind_addr: &str) -> Result<bool, String> {
    if let Ok(addr) = bind_addr.parse::<std::net::SocketAddr>() {
        return Ok(addr.ip().is_loopback());
    }

    if let Some(port) = bind_addr.strip_prefix("localhost:") {
        if port.parse::<u16>().is_ok() {
            return Ok(true);
        }
    }

    Err(format!(
        "distributed.bind_addr must be a host:port pair (got '{bind_addr}')"
    ))
}

fn parse_env_bool(value: &str) -> crate::Result<bool> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(crate::error::ConfigError::ValidationError(format!(
            "Invalid boolean value '{value}' for environment override"
        ))
        .into()),
    }
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn ensure_dir(path: &Path) -> crate::Result<()> {
    #[cfg(unix)]
    let existed = path.exists();
    std::fs::create_dir_all(path).map_err(|e| {
        crate::Error::Config(crate::error::ConfigError::ValidationError(format!(
            "Workspace path not writable: {} ({e}). Hint: choose a writable workspace via --workspace or FT_WORKSPACE.",
            path.display()
        )))
    })?;

    #[cfg(unix)]
    if !existed {
        let permissions = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(path, permissions).map_err(|e| {
            crate::Error::Config(crate::error::ConfigError::ValidationError(format!(
                "Failed to set permissions on {} ({e})",
                path.display()
            )))
        })?;
    }

    Ok(())
}

fn resolve_workspace_root_with_env(
    explicit: Option<&Path>,
    env_path: Option<&str>,
    configured: Option<&str>,
) -> crate::Result<PathBuf> {
    if let Some(path) = explicit {
        return resolve_path(path).map(physical_operator_root);
    }

    if let Some(env_path) = env_path {
        return resolve_path(Path::new(env_path)).map(physical_operator_root);
    }

    if let Some(configured) = configured {
        return resolve_path(Path::new(configured)).map(physical_operator_root);
    }

    std::env::current_dir().map_err(|e| {
        crate::error::ConfigError::ValidationError(format!(
            "Failed to resolve current directory: {e}"
        ))
        .into()
    })
}

/// A workspace root the operator named (`--workspace`, `FT_WORKSPACE`,
/// `general.workspace`), as
/// its physical path when a symlink of the operator's own leads to it
/// (ft-bzu2o), as the current directory already is. The no-follow walkers
/// refuse a link they cannot tell from repository content, so the root must
/// not hold one; links below it stay refused. Its deepest existing ancestor
/// is resolved and the rest, not created yet, kept. A root reached only
/// through the system's own top-level links (macOS `/tmp`, `/var`) keeps its
/// spelling: the walkers go through those (ft-r937n), and rows keyed by the
/// root keep matching.
#[cfg(unix)]
fn physical_operator_root(root: PathBuf) -> PathBuf {
    let mut existing = root.as_path();
    let mut missing = Vec::new();
    let resolved = loop {
        if let Ok(resolved) = std::fs::canonicalize(existing) {
            break resolved;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                existing = parent;
            }
            _ => return root,
        }
    };
    let physical = missing
        .iter()
        .rev()
        .fold(resolved, |path, name| path.join(name));
    if crate::system_symlinks::resolve_system_symlinks(&root).as_ref() == physical.as_path() {
        root
    } else {
        physical
    }
}

/// Windows has no such links to resolve, and `canonicalize` would turn the
/// root into a verbatim `\\?\` path.
#[cfg(not(unix))]
fn physical_operator_root(root: PathBuf) -> PathBuf {
    root
}

// Provide a fallback for dirs crate
mod dirs {
    /// `HOME`, else on Windows `USERPROFILE`. Windows sets no `HOME` unless a
    /// Unix-style shell does, so without the fallback a `~/` path stayed
    /// literal there and resolved under the current directory.
    pub fn home_dir() -> Option<std::path::PathBuf> {
        let profile = if cfg!(windows) {
            std::env::var_os("USERPROFILE")
        } else {
            None
        };
        std::env::var_os("HOME")
            .or(profile)
            .map(std::path::PathBuf::from)
    }

    /// Windows-only data-directory resolver for this `mod dirs` fallback (which
    /// shadows the `dirs` crate within config.rs). Mirrors the dirs crate's
    /// `%APPDATA%` (roaming) resolution. Only `default_data_dir`'s
    /// `cfg(target_os = "windows")` arm calls it, so it is gated to Windows to
    /// avoid dead code on Unix.
    #[cfg(target_os = "windows")]
    pub fn data_dir() -> Option<std::path::PathBuf> {
        std::env::var("APPDATA").ok().map(std::path::PathBuf::from)
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn default_config_is_valid() {
        let config = Config::default();
        assert_eq!(config.general.log_level, "info");
        assert_eq!(config.ingest.poll_interval_ms, 200);
        assert!(config.safety.require_prompt_active);
        assert_eq!(config.workflows.max_concurrent, 3);
        assert!(!config.metrics.enabled);
    }

    #[test]
    fn retired_process_relaunch_table_fails_closed_without_echoing_values() {
        let error = Config::from_toml_unvalidated(
            r#"
[snapshots.process_relaunch]
launch_agents = true
agent_commands = { codex = "credential-canary" }
"#,
        )
        .expect_err("retired process configuration must require migration")
        .to_string();
        assert!(error.contains("snapshots.process_relaunch was removed"));
        assert!(!error.contains("credential-canary"));
    }

    #[test]
    fn retired_process_relaunch_presence_rejects_null_scalar_and_map() {
        for value in [
            serde_json::Value::Null,
            serde_json::json!(false),
            serde_json::json!({"agent_commands": {"codex": "credential-canary"}}),
        ] {
            let error = serde_json::from_value::<SnapshotConfig>(serde_json::json!({
                "process_relaunch": value,
            }))
            .expect_err("every explicit retired field value must fail closed")
            .to_string();
            assert!(error.contains("snapshots.process_relaunch was removed"));
            assert!(!error.contains("credential-canary"));
        }
    }

    #[test]
    fn serialized_snapshot_config_omits_retired_process_relaunch_table() {
        let serialized = Config::default().to_toml().expect("serialize defaults");
        assert!(!serialized.contains("process_relaunch"));
        assert!(!serialized.contains("agent_commands"));
    }

    #[test]
    fn unsupported_top_level_session_table_fails_closed_without_echoing_values() {
        let error = Config::from_toml_unvalidated(
            r#"
[session]
auto_restore = true
restore_max_lines = 5000
credential_canary = "must-not-echo"
"#,
        )
        .expect_err("unsupported session configuration must require removal")
        .to_string();
        assert!(error.contains("top-level [session] table is unsupported"));
        assert!(!error.contains("must-not-echo"));
    }

    #[test]
    fn unsupported_top_level_session_presence_rejects_null_scalar_and_map() {
        for value in [
            serde_json::Value::Null,
            serde_json::json!(false),
            serde_json::json!({"auto_restore": true, "credential_canary": "must-not-echo"}),
        ] {
            let error = serde_json::from_value::<Config>(serde_json::json!({
                "session": value,
            }))
            .expect_err("every explicit top-level session value must fail closed")
            .to_string();
            assert!(error.contains("top-level [session] table is unsupported"));
            assert!(!error.contains("must-not-echo"));
        }
    }

    #[test]
    fn default_config_serializes_to_toml() {
        let config = Config::default();
        let toml = config.to_toml().expect("Failed to serialize");
        assert!(toml.contains("[general]"));
        assert!(toml.contains("[ingest]"));
        assert!(toml.contains("[storage]"));
        assert!(toml.contains("[gc]"));
        assert!(toml.contains("[patterns]"));
        assert!(toml.contains("[workflows]"));
        assert!(toml.contains("[safety]"));
        assert!(toml.contains("[agent_detection]"));
        assert!(toml.contains("[metrics]"));
    }

    #[test]
    fn default_config_roundtrips() {
        let config = Config::default();
        let toml = config.to_toml().expect("Failed to serialize");
        let parsed = Config::from_toml(&toml).expect("Failed to parse");

        assert_eq!(config.general.log_level, parsed.general.log_level);
        assert_eq!(
            config.ingest.poll_interval_ms,
            parsed.ingest.poll_interval_ms
        );
        assert_eq!(config.storage.retention_days, parsed.storage.retention_days);
        assert_eq!(config.gc, parsed.gc);
        assert_eq!(
            config.workflows.max_concurrent,
            parsed.workflows.max_concurrent
        );
        assert_eq!(
            config.safety.rate_limit_per_pane,
            parsed.safety.rate_limit_per_pane
        );
        assert_eq!(
            config.agent_detection.active_output_threshold_ms,
            parsed.agent_detection.active_output_threshold_ms
        );
        assert_eq!(config.metrics.enabled, parsed.metrics.enabled);
    }

    #[test]
    fn agent_detection_toml_uses_documented_thresholds() {
        let toml = r"
[agent_detection]
enabled = false
active_output_threshold_ms = 111
thinking_silence_ms = 222
stuck_silence_ms = 333
idle_silence_ms = 444
";

        let config = Config::from_toml(toml).expect("Failed to parse");
        assert!(!config.agent_detection.enabled);
        assert_eq!(config.agent_detection.active_output_threshold_ms, 111);
        assert_eq!(config.agent_detection.thinking_silence_ms, 222);
        assert_eq!(config.agent_detection.stuck_silence_ms, 333);
        assert_eq!(config.agent_detection.idle_silence_ms, 444);
        assert!(config.agent_detection.show_agent_name_overlay);
        assert!(config.agent_detection.show_backpressure_indicator);
        assert!(!config.agent_detection.show_queue_sparkline);
        assert_eq!(config.agent_detection.agent_border_width_px, 2);

        let reserialized = config.to_toml().expect("Failed to serialize");
        assert!(reserialized.contains("[agent_detection]"));
        assert!(reserialized.contains("active_output_threshold_ms = 111"));
    }

    #[test]
    fn empty_toml_uses_defaults() {
        let config = Config::from_toml("").expect("Failed to parse empty TOML");
        assert_eq!(config.general.log_level, "info");
        assert_eq!(config.ingest.poll_interval_ms, 200);
    }

    #[test]
    fn partial_toml_uses_defaults_for_missing() {
        let toml = r#"
[general]
log_level = "debug"

[storage]
retention_days = 7
"#;
        let config = Config::from_toml(toml).expect("Failed to parse");

        // Specified values
        assert_eq!(config.general.log_level, "debug");
        assert_eq!(config.storage.retention_days, 7);

        // Defaults for unspecified
        assert_eq!(config.ingest.poll_interval_ms, 200);
        assert_eq!(config.workflows.max_concurrent, 3);
    }

    #[test]
    fn safety_trauma_guard_toml_parses() {
        let toml = r"
[safety.trauma_guard]
enabled = false
max_consecutive_failures = 6
similarity_threshold = 0.91
window_size = 256
recurrence_window_secs = 900
";
        let config = Config::from_toml(toml).expect("Failed to parse");
        assert!(!config.safety.trauma_guard.enabled);
        assert_eq!(config.safety.trauma_guard.max_consecutive_failures, 6);
        assert!((config.safety.trauma_guard.similarity_threshold - 0.91).abs() < f64::EPSILON);
        assert_eq!(config.safety.trauma_guard.window_size, 256);
        assert_eq!(config.safety.trauma_guard.recurrence_window_secs, 900);
    }

    #[test]
    fn gc_toml_parses() {
        let toml = r"
[gc]
enabled = false
interval_seconds = 120
vacuum_threshold = 0.35
log_report = false
";
        let config = Config::from_toml(toml).expect("Failed to parse");
        assert!(!config.gc.enabled);
        assert_eq!(config.gc.interval_seconds, 120);
        assert!((config.gc.vacuum_threshold - 0.35).abs() < f64::EPSILON);
        assert!(!config.gc.log_report);
    }

    #[test]
    fn backpressure_policy_toml_accepts_consumed_controls() {
        for enabled in [false, true] {
            let config = Config::from_toml(&format!(
                "[backpressure]\nenabled = {enabled}\nyellow_capture = 0.1\nred_capture = 0.2\nyellow_write = 0.3\nred_write = 0.4\nhysteresis_ms = 60000\n"
            ))
            .expect("production queue-pressure controls must be configurable");
            assert_eq!(config.backpressure.enabled, enabled);
            assert!((config.backpressure.red_capture - 0.2).abs() < f64::EPSILON);
            assert_eq!(config.backpressure.hysteresis_ms, 60_000);
        }
    }

    #[test]
    fn backpressure_policy_toml_rejects_invalid_thresholds() {
        for key in ["yellow_capture", "red_capture", "yellow_write", "red_write"] {
            for value in ["nan", "inf", "-0.1", "1.01"] {
                let error = Config::from_toml(&format!("[backpressure]\n{key} = {value}\n"))
                    .expect_err("invalid pressure thresholds must fail at config load")
                    .to_string();
                assert!(error.contains(key), "{key}={value}: {error}");
            }
        }
        for input in [
            "yellow_capture = 0.8\nred_capture = 0.2",
            "yellow_write = 0.8\nred_write = 0.2",
        ] {
            let error = Config::from_toml(&format!("[backpressure]\n{input}\n"))
                .expect_err("inverted pressure bands must fail at config load")
                .to_string();
            assert!(error.contains("must be ≤"), "{error}");
        }
    }

    #[test]
    fn backpressure_policy_rejects_unconsumed_action_overrides() {
        for (key, value) in [
            ("check_interval_ms", "100"),
            ("idle_poll_backoff_factor", "3.0"),
            ("skip_detection_ratio", "0.1"),
            ("pause_ratio", "0.1"),
            ("max_buffered_segments", "200"),
            ("recovery_resume_interval_ms", "100"),
        ] {
            let error = Config::from_toml(&format!("[backpressure]\n{key} = {value}\n"))
                .expect_err("unconsumed action settings must not silently succeed")
                .to_string();
            assert!(error.contains(&format!("backpressure.{key}")), "{error}");
            assert!(error.contains("parsed but has no effect"), "{error}");
        }
    }

    #[test]
    fn fleet_scrollback_budget_toml_parses_and_validates() {
        let config = Config::from_toml(
            r"
[fleet_scrollback]
enabled = true
per_pane_budget_bytes = 65536
high_ratio = 0.8
",
        )
        .expect("valid fleet scrollback budget must parse");

        assert!(config.fleet_scrollback.enabled);
        assert_eq!(config.fleet_scrollback.per_pane_budget_bytes, 65_536);
        assert!((config.fleet_scrollback.high_ratio - 0.8).abs() < f64::EPSILON);
    }

    #[test]
    fn fleet_scrollback_budget_rejects_zero_enabled_budget() {
        let error = Config::from_toml(
            r"
[fleet_scrollback]
enabled = true
per_pane_budget_bytes = 0
",
        )
        .expect_err("enabled zero-byte budget must fail closed")
        .to_string();

        assert!(error.contains("fleet_scrollback.per_pane_budget_bytes"));
    }

    #[test]
    fn fleet_scrollback_budget_allows_zero_when_disabled() {
        let config = Config::from_toml(
            r"
[fleet_scrollback]
enabled = false
per_pane_budget_bytes = 0
",
        )
        .expect("disabled budget may use zero bytes");

        assert!(!config.fleet_scrollback.enabled);
        assert_eq!(config.fleet_scrollback.per_pane_budget_bytes, 0);
    }

    #[test]
    fn fleet_scrollback_budget_rejects_non_interior_ratios() {
        for ratio in ["0.0", "1.0", "-0.1", "nan", "inf"] {
            let input = format!(
                "[fleet_scrollback]\nenabled = true\nper_pane_budget_bytes = 65536\nhigh_ratio = {ratio}\n"
            );
            let error = Config::from_toml(&input)
                .expect_err("ratio outside finite open interval must fail closed")
                .to_string();
            assert!(
                error.contains("fleet_scrollback.high_ratio"),
                "ratio {ratio} produced unexpected error: {error}",
            );
        }
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let toml = r#"
[general]
log_level = "info"
some_future_field = "value"

[unknown_section]
key = "value"
"#;
        // This should not error - unknown fields are silently ignored
        let result = Config::from_toml(toml);
        assert!(result.is_ok());
    }

    #[test]
    fn from_toml_rejects_semantically_invalid_config() {
        let err = Config::from_toml(
            r"
[search]
quality_weight = 1.5
",
        )
        .expect_err("validated from_toml must reject invalid semantic config")
        .to_string();

        assert!(
            err.contains("search.quality_weight"),
            "validated parser must surface validation error, got: {err}",
        );
    }

    #[test]
    fn from_toml_unvalidated_preserves_parse_only_inspection() {
        let config = Config::from_toml_unvalidated(
            r"
[search]
quality_weight = 1.5
",
        )
        .expect("unvalidated parser must preserve parse-only inspection");

        assert!((config.search.quality_weight - 1.5).abs() < f64::EPSILON);
        assert!(
            config.validate().is_err(),
            "unvalidated parser must not silently make invalid config valid",
        );
    }

    #[test]
    fn config_accepts_supported_search_modes_and_rejects_unknown_modes() {
        for (value, expected) in [
            ("fts5", ConfiguredSearchMode::Lexical),
            ("lexical", ConfiguredSearchMode::Lexical),
            ("semantic", ConfiguredSearchMode::Semantic),
            ("hybrid", ConfiguredSearchMode::Hybrid),
        ] {
            let config = Config::from_toml(&format!("[search]\nmode = {value:?}\n"))
                .expect("implemented search mode must validate");
            assert_eq!(config.search.mode, expected);
        }

        for value in ["", "sematic", "two-tier", "HYBRID"] {
            let err = Config::from_toml(&format!("[search]\nmode = {value:?}\n"))
                .expect_err("unknown search modes must not silently become lexical")
                .to_string();
            assert!(err.contains("mode"), "mode diagnostic missing: {err}");
        }
    }

    #[test]
    fn config_validate_accepts_non_default_models_dir() {
        let parsed = Config::from_toml(
            r#"
[search]
models_dir = "/tmp/ft-jl09u-operator-models"
"#,
        );

        assert!(
            parsed.is_ok(),
            "search.models_dir is wired and must remain accepted, got: {parsed:?}",
        );
        let Ok(config) = parsed else {
            return;
        };
        assert_eq!(config.search.models_dir, "/tmp/ft-jl09u-operator-models");
    }

    #[test]
    fn config_key_wiring_inventory_records_models_dir_and_consumed_mode() {
        assert_eq!(CONFIG_KEY_WIRING_STATUS_SCHEMA_VERSION, 1);

        let models_dir = config_key_wiring_inventory()
            .iter()
            .find(|record| record.key == "search.models_dir");
        assert!(
            models_dir.is_some(),
            "inventory must include search.models_dir"
        );
        let Some(models_dir) = models_dir else {
            return;
        };
        assert_eq!(models_dir.status, ConfigKeyWiringStatus::Consumed);
        assert!(
            models_dir
                .consumer
                .contains("EmbedWorker::with_search_config"),
            "models_dir consumer must name the daemon worker handoff, got: {}",
            models_dir.consumer,
        );

        let mode = config_key_wiring_inventory()
            .iter()
            .find(|record| record.key == "search.mode");
        assert!(mode.is_some(), "inventory must include search.mode");
        let Some(mode) = mode else {
            return;
        };
        assert_eq!(mode.status, ConfigKeyWiringStatus::Consumed);
        assert_eq!(
            mode.consumer,
            "crate::query_contract::SearchQueryDefaults::from_search_config"
        );
    }

    #[test]
    fn search_daemon_default_config_validates() {
        SearchDaemonConfig::default()
            .validate()
            .expect("default daemon config must validate");
    }

    #[test]
    fn search_daemon_enabled_toggle_is_accepted() {
        for enabled in [false, true] {
            let cfg = SearchDaemonConfig {
                enabled,
                ..SearchDaemonConfig::default()
            };
            assert!(
                cfg.validate().is_ok(),
                "search.daemon.enabled={enabled} must validate with bounded worker settings",
            );
        }
    }

    #[test]
    fn config_validate_rejects_non_default_dead_search_daemon_keys() {
        // ft-v46vj: each parsed-but-unconsumed daemon key must fail closed when
        // set to a non-default value, naming the offending key.
        let cases = [
            (
                "socket_path = \"/tmp/ft-v46vj.sock\"",
                "search.daemon.socket_path",
            ),
            ("auto_spawn = false", "search.daemon.auto_spawn"),
        ];
        for (line, expected_key) in cases {
            let toml = format!("[search.daemon]\n{line}\n");
            let err = Config::from_toml(&toml)
                .err()
                .map_or_else(String::new, |err| err.to_string());
            assert!(
                err.contains(expected_key),
                "dead-key diagnostic must name {expected_key}, got: {err}",
            );
            assert!(
                err.contains("parsed but has no effect"),
                "dead-key diagnostic must explain no-effect config for {expected_key}, got: {err}",
            );
        }
    }

    #[test]
    fn config_key_wiring_inventory_records_search_daemon_keys() {
        let inventory = config_key_wiring_inventory();
        let enabled = inventory
            .iter()
            .find(|record| record.key == "search.daemon.enabled")
            .expect("inventory must include search.daemon.enabled");
        assert_eq!(enabled.status, ConfigKeyWiringStatus::Consumed);

        for key in ["search.daemon.socket_path", "search.daemon.auto_spawn"] {
            let record = inventory
                .iter()
                .find(|record| record.key == key)
                .unwrap_or_else(|| panic!("inventory must include {key}"));
            assert_eq!(
                record.status,
                ConfigKeyWiringStatus::ParsedButUnconsumed,
                "{key} must be recorded as parsed-but-unconsumed",
            );
            assert_eq!(record.tracking_bead, "ft-v46vj");
        }
    }

    #[test]
    fn search_daemon_worker_bounds_validate_and_require_restart() {
        let original = Config::default();
        for input in [
            "enabled = true",
            "worker_scan_interval_secs = 1",
            "worker_scan_interval_secs = 86400",
            "worker_batch_size = 1",
            "worker_batch_size = 256",
        ] {
            let changed = Config::from_toml(&format!("[search.daemon]\n{input}\n"))
                .expect("bounded repair configuration must validate");
            let diff = original.diff_for_hot_reload(&changed);
            assert!(!diff.allowed, "{input} requires a watcher restart");
            assert!(diff.forbidden.iter().any(|change| {
                change.name == "search.daemon" && change.reason.contains("restart")
            }));
        }
        for (input, key) in [
            ("worker_scan_interval_secs = 0", "worker_scan_interval_secs"),
            (
                "worker_scan_interval_secs = 86401",
                "worker_scan_interval_secs",
            ),
            ("worker_batch_size = 0", "worker_batch_size"),
            ("worker_batch_size = 257", "worker_batch_size"),
        ] {
            let error = Config::from_toml(&format!("[search.daemon]\n{input}\n"))
                .expect_err("unbounded repair configuration must fail")
                .to_string();
            assert!(error.contains(key), "{input}: {error}");
        }
        assert!(original.diff_for_hot_reload(&original).allowed);
        for key in [
            "search.daemon.worker_scan_interval_secs",
            "search.daemon.worker_batch_size",
        ] {
            let record = config_key_wiring_inventory()
                .iter()
                .find(|record| record.key == key)
                .unwrap();
            assert_eq!(record.status, ConfigKeyWiringStatus::Consumed);
            assert!(record.validation.contains("restart required"));
        }
    }

    #[test]
    fn pack_overrides_work() {
        let toml = r#"
[patterns]
packs = ["builtin:core", "builtin:codex"]

[patterns.pack_overrides.codex]
disabled_rules = ["codex.usage_warning"]
"#;
        let config = Config::from_toml(toml).expect("Failed to parse");

        assert_eq!(config.patterns.packs.len(), 2);
        let codex_override = config.patterns.pack_overrides.get("codex");
        assert!(codex_override.is_some());
        assert_eq!(
            codex_override.unwrap().disabled_rules,
            vec!["codex.usage_warning"]
        );
    }

    #[test]
    fn effective_paths_expand_tilde() {
        let config = Config::default();
        let data_dir = config.effective_data_dir();

        // Should not contain ~
        assert!(!data_dir.to_string_lossy().contains('~'));

        // Should be absolute if HOME is set
        if std::env::var("HOME").is_ok() {
            assert!(data_dir.is_absolute());
        }
    }

    #[test]
    fn effective_db_path_joins_correctly() {
        let mut config = Config::default();
        config.storage.db_path = "test.db".to_string();

        let workspace_root = Path::new("workspace-root");
        let db_path = config.effective_db_path(workspace_root);
        assert_eq!(db_path, workspace_root.join(".ft").join("test.db"));
    }

    #[test]
    fn absolute_db_path_not_joined() {
        let mut config = Config::default();
        config.storage.db_path = "/custom/path/ft.db".to_string();

        let db_path = config.effective_db_path(Path::new("workspace-root"));
        assert_eq!(db_path.to_string_lossy(), "/custom/path/ft.db");
    }

    #[test]
    fn workspace_resolution_prefers_cli_over_env() {
        let cwd = std::env::current_dir().expect("cwd");
        let root = resolve_workspace_root_with_env(
            Some(Path::new("cli-workspace")),
            Some("env-workspace"),
            Some("/configured-workspace"),
        )
        .expect("resolve");
        assert_eq!(root, cwd.join("cli-workspace"));
    }

    #[test]
    fn workspace_resolution_prefers_env_over_cwd() {
        let cwd = std::env::current_dir().expect("cwd");
        let root =
            resolve_workspace_root_with_env(None, Some("env-workspace"), None).expect("resolve");
        assert_eq!(root, cwd.join("env-workspace"));
    }

    /// ft-mgy5t2.17: general.workspace is the root when neither the CLI nor
    /// FT_WORKSPACE names one, and gets the same tilde expansion and
    /// operator-symlink resolution they do.
    #[test]
    fn workspace_resolution_uses_configured_workspace_below_cli_and_env() {
        let cwd = std::env::current_dir().expect("cwd");
        let dir = tempfile::tempdir().expect("tempdir");
        let configured = dir.path().join("configured");
        let configured = configured.to_str().expect("utf8");

        let resolve = |explicit: Option<&Path>, env: Option<&str>| {
            resolve_workspace_root_with_env(explicit, env, Some(configured)).expect("resolve")
        };
        assert_eq!(
            resolve(Some(Path::new("cli-workspace")), Some("env-workspace")),
            cwd.join("cli-workspace")
        );
        assert_eq!(
            resolve(None, Some("env-workspace")),
            cwd.join("env-workspace")
        );
        assert_eq!(resolve(None, None), PathBuf::from(configured));

        if let Some(home) = dirs::home_dir() {
            let from_tilde = resolve_workspace_root_with_env(None, None, Some("~/ft-mgy5t2-17"))
                .expect("resolve");
            assert_eq!(
                from_tilde,
                physical_operator_root(home.join("ft-mgy5t2-17"))
            );
        }

        #[cfg(unix)]
        {
            let real = dir.path().join("real");
            std::fs::create_dir(&real).expect("real dir");
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).expect("link");
            let through_link =
                resolve_workspace_root_with_env(None, None, link.to_str()).expect("resolve");
            assert_eq!(
                through_link,
                std::fs::canonicalize(&real).expect("canonical")
            );
        }
    }

    #[test]
    fn validate_accepts_absolute_or_home_workspace_and_rejects_relative() {
        let absolute = std::env::temp_dir().join("agents");
        let absolute = absolute.to_str().expect("utf8");
        for accepted in [absolute, "~/agents", "~"] {
            let mut config = Config::default();
            config.general.workspace = Some(accepted.to_string());
            config
                .validate()
                .unwrap_or_else(|err| panic!("{accepted:?} should validate: {err}"));
        }
        for rejected in ["", " ", "agents", "./agents", "~agents"] {
            let mut config = Config::default();
            config.general.workspace = Some(rejected.to_string());
            let err = config
                .validate()
                .expect_err("relative workspace must be rejected")
                .to_string();
            assert!(err.contains("general.workspace"), "{rejected:?}: {err}");
        }
    }

    /// ft-bzu2o: a root named through the operator's own symlink resolves to
    /// its physical path, existing or not yet created, from the CLI or the
    /// environment. One reached only through the system's links keeps its
    /// spelling (a temporary directory is under macOS's `/var`).
    #[cfg(unix)]
    #[test]
    fn named_workspace_through_an_operator_symlink_is_physical_ft_bzu2o() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("real dir");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let physical = std::fs::canonicalize(&real).expect("canonical");

        let resolve = |explicit: Option<&Path>, env: Option<&str>| {
            resolve_workspace_root_with_env(explicit, env, None).expect("resolve")
        };
        assert_eq!(resolve(Some(&link), None), physical);
        assert_eq!(
            resolve(Some(&link.join("new").join("app")), None),
            physical.join("new").join("app")
        );
        assert_eq!(resolve(None, link.to_str()), physical);
        assert_eq!(resolve(Some(&real), None), real);
        assert_eq!(resolve(Some(&real.join("new")), None), real.join("new"));

        // Scrollback opens under the resolved root, while the no-follow walk
        // still refuses the link itself.
        let open_scrollback = |root: &Path| {
            crate::scrollback_mmap_writer::MmapScrollback::open(
                crate::scrollback_mmap_writer::MmapScrollbackConfig::new(
                    root.join(".ft").join("scrollback"),
                    "pane-bzu2o",
                ),
            )
        };
        assert!(open_scrollback(&resolve(Some(&link), None)).is_ok());
        assert!(open_scrollback(&link).is_err());
    }

    #[test]
    fn workspace_resolution_defaults_to_cwd() {
        let cwd = std::env::current_dir().expect("cwd");
        let root = resolve_workspace_root_with_env(None, None, None).expect("resolve");
        assert_eq!(root, cwd);
    }

    /// A workspace deep enough that `.ft/ipc.sock` exceeds `sun_path` gets a
    /// stable short socket in a private per-user directory; a shared or
    /// foreign-owned directory is never used.
    #[cfg(unix)]
    #[test]
    fn deep_workspace_ipc_socket_moves_to_a_private_short_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let private = tempfile::tempdir().unwrap();
        std::fs::set_permissions(private.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let shared = tempfile::tempdir().unwrap();
        std::fs::set_permissions(shared.path(), std::fs::Permissions::from_mode(0o777)).unwrap();

        let deep = PathBuf::from(format!("/{}/.ft/ipc.sock", "d".repeat(120)));
        let short = short_private_socket_path(&deep, &[private.path().to_path_buf()])
            .expect("private dir accepts the socket");
        assert_eq!(short.parent(), Some(private.path()));
        assert!(short.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
        assert_eq!(
            short,
            short_private_socket_path(&deep, &[private.path().to_path_buf()]).unwrap(),
            "watcher and clients derive the same name"
        );
        let other = PathBuf::from(format!("/{}/.ft/ipc.sock", "e".repeat(120)));
        assert_ne!(
            short_private_socket_path(&other, &[private.path().to_path_buf()]),
            Some(short)
        );
        assert_eq!(
            short_private_socket_path(&deep, &[shared.path().to_path_buf()]),
            None,
            "a group/world-writable directory is never used"
        );

        let ipc = IpcConfig::default();
        let shallow = resolve_ipc_socket_path(Path::new("/w/.ft"), &ipc);
        assert_eq!(shallow, PathBuf::from("/w/.ft/ipc.sock"));
    }

    #[test]
    fn workspace_layout_paths_are_scoped() {
        let mut config = Config::default();
        config.storage.db_path = "ft.db".to_string();
        let root = PathBuf::from("workspace-root");
        let layout = WorkspaceLayout::new(root.clone(), &config.storage, &config.ipc);

        assert_eq!(layout.root, root);
        assert_eq!(layout.ft_dir, PathBuf::from("workspace-root").join(".ft"));
        assert_eq!(
            layout.db_path,
            PathBuf::from("workspace-root").join(".ft").join("ft.db")
        );
        assert!(layout.lock_path.ends_with("watch.lock"));
        assert!(layout.ipc_socket_path.ends_with("ipc.sock"));
        assert!(layout.log_path.ends_with("ft-watch.log"));
        assert_eq!(
            layout.checkpoint_artifacts_dir(),
            PathBuf::from("workspace-root")
                .join(".ft")
                .join("checkpoint-artifacts")
        );
    }

    // ─── br-ft-at5kq: storage.db_path workspace containment ──────────
    //
    // Untrusted ft.toml in a checked-out workspace must not be able
    // to redirect SQLite writes outside the workspace .ft directory.
    // The check lives in StorageConfig::validate via the helper
    // `check_db_path_workspace_safety`. Tests inject the override
    // bool directly to dodge `std::env::set_var` (unsafe in Rust
    // 2024) + cross-test races on the process-global env.

    #[test]
    fn db_path_default_validates() {
        let cfg = StorageConfig::default();
        assert_eq!(cfg.db_path, "ft.db");
        cfg.validate().expect("default 'ft.db' must validate");
    }

    #[test]
    fn db_path_relative_validates() {
        let cfg = StorageConfig {
            db_path: "subdir/ft.db".to_string(),
            ..Default::default()
        };
        cfg.validate().expect("plain relative path must validate");
    }

    #[test]
    fn db_path_absolute_rejected() {
        let err = check_db_path_workspace_safety("/tmp/escape.db", false)
            .expect_err("absolute path must reject");
        assert!(
            err.contains("must be relative"),
            "error must explain the rule, got: {err}",
        );
        assert!(
            err.contains("FT_ALLOW_DB_PATH_OUTSIDE_WORKSPACE"),
            "error must point at the operator escape hatch, got: {err}",
        );
    }

    /// `Path::is_absolute` is false for these, but each leaves the workspace
    /// when joined to it. On Unix they are ordinary relative names.
    #[cfg(windows)]
    #[test]
    fn windows_root_and_drive_relative_paths_leave_the_workspace() {
        for path in [r"\tmp\escape.db", "C:escape.db"] {
            let err = check_db_path_workspace_safety(path, false)
                .expect_err("a root- or drive-relative db_path must reject");
            assert!(
                err.contains("must be relative")
                    && err.contains("FT_ALLOW_DB_PATH_OUTSIDE_WORKSPACE"),
                "{path}: {err}"
            );
        }
        for path in [r"\tmp\ft.sock", "C:ft.sock"] {
            let cfg = ipc_config_with(0o600, path, Vec::new());
            assert!(cfg.socket_path_is_absolute(), "{path}");
            let err = cfg
                .validate()
                .expect_err("a socket outside the workspace needs an auth token");
            assert!(err.contains("auth token"), "{path}: {err}");
        }
    }

    #[test]
    fn db_path_parent_traversal_rejected() {
        let err = check_db_path_workspace_safety("../escape.db", false)
            .expect_err("'..' segment must reject");
        assert!(
            err.contains("'..'"),
            "error must explain the traversal rule, got: {err}",
        );
    }

    #[test]
    fn db_path_mid_traversal_rejected() {
        let err = check_db_path_workspace_safety("subdir/../../escape.db", false)
            .expect_err("mid-path '..' must reject");
        assert!(err.contains("'..'"), "got: {err}");
    }

    #[test]
    fn db_path_empty_rejected() {
        let err = check_db_path_workspace_safety("   ", false)
            .expect_err("empty/whitespace path must reject");
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn db_path_override_allows_absolute() {
        check_db_path_workspace_safety("/tmp/operator-override.db", true)
            .expect("operator override must allow absolute");
    }

    #[test]
    fn db_path_override_allows_traversal() {
        check_db_path_workspace_safety("../operator-override.db", true)
            .expect("operator override must allow traversal");
    }

    #[test]
    fn db_path_validate_invokes_workspace_check() {
        // End-to-end: StorageConfig::validate must surface the
        // br-ft-at5kq containment failure.
        let cfg = StorageConfig {
            db_path: "/etc/passwd-ish.db".to_string(),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("absolute path must fail validate");
        assert!(
            err.contains("must be relative"),
            "validate must surface the containment error, got: {err}",
        );
    }

    #[test]
    fn db_path_validate_accepts_traversal_via_env_override() {
        // We cannot safely set the env var in tests (Rust 2024
        // unsafe), but we can verify the helper accepts the
        // path under the override bool. The full env path is
        // covered by `db_path_override_allows_*`.
        check_db_path_workspace_safety("../../escape.db", true)
            .expect("override must short-circuit all checks");
    }

    #[test]
    fn db_path_load_with_overrides_rejects_untrusted_absolute() {
        // Simulate an untrusted ft.toml that redirects SQLite
        // writes via an absolute path. This is the primary
        // attack surface br-ft-at5kq closes.
        let toml = r#"
[storage]
db_path = "/tmp/attacker.db"
"#;
        let parsed: std::result::Result<Config, _> = toml::from_str(toml);
        let cfg = parsed.expect("parse must succeed; rejection happens at validate");
        let err = cfg
            .validate()
            .expect_err("untrusted absolute db_path must be rejected by validate");
        let msg = format!("{err}");
        assert!(
            msg.contains("must be relative") || msg.contains("db_path"),
            "validate error must reference db_path containment, got: {msg}",
        );
    }

    #[test]
    fn load_with_overrides_validates_after_cli_overrides() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("ft.toml");
        std::fs::write(
            &config_path,
            r#"
[storage]
db_path = "/tmp/attacker.db"
"#,
        )
        .expect("write ft.toml");

        let config = Config::load_with_overrides(
            Some(&config_path),
            true,
            &ConfigOverrides {
                storage_db_path: Some("ft.db".to_string()),
                ..ConfigOverrides::default()
            },
        )
        .expect("CLI override must be applied before validation");

        assert_eq!(config.storage.db_path, "ft.db");
    }

    #[test]
    fn normalize_paths_expands_tilde() {
        if dirs::home_dir().is_none() {
            return;
        }
        let mut config = Config::default();
        config.general.data_dir = "~/wa-data".to_string();
        config.storage.db_path = "~/ft.db".to_string();
        config.ipc.socket_path = "~/wa-ipc.sock".to_string();
        config.vendored.mux_socket_path = Some("~/wa-mux.sock".to_string());
        config.vendored.sharding.socket_paths = vec![
            "~/wa-shard-0.sock".to_string(),
            "~/wa-shard-1.sock".to_string(),
        ];
        config.backup.scheduled.destination = Some("~/wa-backups".to_string());
        config.sync.allow_paths = vec!["~/wa-allow".to_string()];
        config.sync.deny_paths = vec!["~/wa-deny".to_string()];
        config.sync.targets = vec![SyncTargetConfig {
            name: "primary".to_string(),
            transport: "ssh".to_string(),
            endpoint: "user@host".to_string(),
            root: "~/wa-sync".to_string(),
            ..SyncTargetConfig::default()
        }];
        config.normalize_paths();

        assert!(!config.general.data_dir.contains('~'));
        assert!(!config.storage.db_path.contains('~'));
        assert!(!config.ipc.socket_path.contains('~'));
        assert!(
            config
                .vendored
                .mux_socket_path
                .as_ref()
                .is_some_and(|path| !path.contains('~'))
        );
        assert!(
            config
                .vendored
                .sharding
                .socket_paths
                .iter()
                .all(|path| !path.contains('~'))
        );
        assert!(
            config
                .backup
                .scheduled
                .destination
                .as_ref()
                .is_some_and(|path| !path.contains('~'))
        );
        assert!(
            config
                .sync
                .targets
                .first()
                .is_some_and(|target| !target.root.contains('~'))
        );
        assert!(
            config
                .sync
                .allow_paths
                .iter()
                .all(|path| !path.contains('~'))
        );
        assert!(
            config
                .sync
                .deny_paths
                .iter()
                .all(|path| !path.contains('~'))
        );
    }

    #[test]
    fn env_overrides_apply_before_cli_overrides() {
        let mut config = Config::default();
        let env_overrides = EnvOverrides {
            log_level: Some("debug".to_string()),
            log_format: None,
            log_file: None,
            storage_db_path: Some("env.db".to_string()),
            metrics_enabled: Some(false),
            metrics_bind: None,
            metrics_prefix: None,
        };
        env_overrides.apply(&mut config);

        let cli_overrides = ConfigOverrides {
            log_level: Some("info".to_string()),
            log_format: None,
            log_file: None,
            storage_db_path: Some("cli.db".to_string()),
            metrics_enabled: Some(true),
            metrics_bind: None,
            metrics_prefix: None,
        };
        cli_overrides.apply(&mut config);

        assert_eq!(config.general.log_level, "info");
        assert_eq!(config.storage.db_path, "cli.db");
        assert!(config.metrics.enabled);
    }

    #[test]
    fn parse_env_bool_accepts_values() {
        assert!(parse_env_bool("true").unwrap());
        assert!(parse_env_bool("1").unwrap());
        assert!(!parse_env_bool("false").unwrap());
        assert!(!parse_env_bool("0").unwrap());
        assert!(parse_env_bool("Yes").unwrap());
        assert!(!parse_env_bool("off").unwrap());
    }

    #[test]
    fn validate_rejects_bad_poll_intervals() {
        let mut config = Config::default();
        config.ingest.min_poll_interval_ms = 100;
        config.ingest.poll_interval_ms = 50;
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("poll_interval_ms"));
    }

    #[test]
    fn validate_rejects_invalid_search_quality_weight() {
        let mut config = Config::default();
        config.search.quality_weight = 1.5;

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("search.quality_weight"));
    }

    fn policy_rule(id: &str, command_patterns: Vec<String>) -> PolicyRule {
        PolicyRule {
            id: id.to_string(),
            description: None,
            priority: default_priority(),
            match_on: PolicyRuleMatch {
                command_patterns,
                ..PolicyRuleMatch::default()
            },
            decision: PolicyRuleDecision::Deny,
            message: None,
        }
    }

    #[test]
    fn validate_rejects_policy_rule_invalid_command_regex() {
        // A typo'd command_patterns regex must be surfaced at config-load time
        // rather than loading silently and never-matching at evaluation time.
        let mut config = Config::default();
        config
            .safety
            .rules
            .rules
            .push(policy_rule("bad-regex", vec!["[invalid".to_string()]));
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("invalid command_patterns regex"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_empty_policy_rule_id() {
        let mut config = Config::default();
        config
            .safety
            .rules
            .rules
            .push(policy_rule("   ", Vec::new()));
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("Policy rule id cannot be empty"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_rejects_duplicate_policy_rule_ids() {
        let mut config = Config::default();
        config
            .safety
            .rules
            .rules
            .push(policy_rule("dup", Vec::new()));
        config
            .safety
            .rules
            .rules
            .push(policy_rule("dup", Vec::new()));
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("Duplicate policy rule id"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_accepts_valid_policy_rules_including_catch_all() {
        // A valid command regex AND an intentional catch-all (empty match_on)
        // both pass: catch-all is a documented first-class concept, not an error.
        let mut config = Config::default();
        config
            .safety
            .rules
            .rules
            .push(policy_rule("deny-rm-rf", vec![r"^rm\s+-rf".to_string()]));
        config
            .safety
            .rules
            .rules
            .push(policy_rule("catch-all", Vec::new()));
        assert!(config.validate().is_ok(), "{:?}", config.validate());
    }

    #[test]
    fn kitty_graphics_default_tracks_rollout_phase() {
        let config = Config::default();

        assert_eq!(
            KittyGraphicsConfig::rollout_phase(),
            crate::kitty_graphics_alt_text::RolloutPhase::OptIn
        );
        assert!(!config.kitty_graphics.enable_kitty_graphics);
    }

    #[test]
    fn load_with_overrides_accepts_kitty_graphics_opt_in() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("ft.toml");
        std::fs::write(
            &config_path,
            r"
[kitty_graphics]
enable_kitty_graphics = true
",
        )
        .expect("write ft.toml");

        let config =
            Config::load_with_overrides(Some(&config_path), true, &ConfigOverrides::default())
                .expect("load config");
        assert!(config.kitty_graphics.enable_kitty_graphics);
    }

    #[test]
    fn hot_reload_reports_kitty_graphics_flag_change() {
        let old_config = Config::default();
        let mut new_config = Config::default();
        new_config.kitty_graphics.enable_kitty_graphics = true;

        let diff = old_config.diff_for_hot_reload(&new_config);

        assert!(diff.allowed);
        assert!(
            diff.changes
                .iter()
                .any(|change| change.name == "kitty_graphics.enable_kitty_graphics")
        );
    }

    /// ft-172av: a classifier-only edit used to be reported as "no
    /// configuration changes detected" and never reached the live bridge.
    #[test]
    fn hot_reload_detects_classifier_only_change_without_echoing_settings() {
        let old_config = Config::default();
        let mut new_config = Config::default();
        new_config.safety.data_classifier.hash_salt = "operator-secret-salt".to_string();
        new_config
            .safety
            .data_classifier
            .policies
            .push(crate::connector_data_classification::ClassificationPolicy::default());

        let diff = old_config.diff_for_hot_reload(&new_config);

        assert!(diff.allowed);
        let change = diff
            .changes
            .iter()
            .find(|change| change.name == "safety.data_classifier")
            .expect("a classifier-only edit is a hot-reload change");
        assert_eq!(change.old_value, "0 operator policies (settings redacted)");
        assert_eq!(change.new_value, "1 operator policies (settings redacted)");
        assert!(!diff.to_string().contains("operator-secret-salt"));
        assert_eq!(
            HotReloadableConfig::from_config(&new_config)
                .unwrap()
                .data_classifier,
            new_config.safety.data_classifier
        );
        assert!(
            Config::default()
                .diff_for_hot_reload(&Config::default())
                .changes
                .is_empty()
        );
    }

    #[test]
    fn load_with_overrides_rejects_invalid_search_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("ft.toml");
        std::fs::write(
            &config_path,
            r"
[search]
enabled = true
quality_weight = 1.5
",
        )
        .expect("write ft.toml");

        let err =
            Config::load_with_overrides(Some(&config_path), true, &ConfigOverrides::default())
                .unwrap_err()
                .to_string();
        assert!(err.contains("search.quality_weight"));
    }

    #[test]
    fn load_with_overrides_rejects_invalid_tuning_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config_path = temp.path().join("ft.toml");
        std::fs::write(
            &config_path,
            r"
[tuning.wire_protocol]
max_sender_id_len = 0
",
        )
        .expect("write ft.toml");

        let err =
            Config::load_with_overrides(Some(&config_path), true, &ConfigOverrides::default())
                .unwrap_err()
                .to_string();
        assert!(err.contains("tuning.wire_protocol.max_sender_id_len"));
    }

    #[test]
    fn validate_rejects_invalid_distributed_allow_agent_id() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.token_env = Some("FT_TEST_TOKEN".to_string());
        config.distributed.allow_agent_ids = vec!["agent:bad".to_string()];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("distributed.allow_agent_ids"));
        assert!(err.contains("sender contains invalid characters"));
    }

    #[test]
    fn validate_rejects_tuned_overlong_distributed_allow_agent_id() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.token_env = Some("FT_TEST_TOKEN".to_string());
        config.tuning.wire_protocol.max_sender_id_len = 32;
        config.distributed.allow_agent_ids = vec!["a".repeat(33)];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("distributed.allow_agent_ids"));
        assert!(err.contains("sender exceeds max length"));
    }

    #[test]
    fn validate_rejects_duplicate_distributed_allow_agent_id_after_normalization() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.token_env = Some("FT_TEST_TOKEN".to_string());
        config.distributed.allow_agent_ids = vec!["Agent-1".to_string(), "agent-1".to_string()];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("distributed.allow_agent_ids"));
        assert!(err.contains("duplicate entry"));
    }

    #[test]
    fn validate_sharding_requires_at_least_two_socket_paths() {
        let mut config = Config::default();
        config.vendored.sharding.enabled = true;
        config.vendored.sharding.socket_paths = vec!["/tmp/wa-shard-0.sock".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("requires at least 2 socket_paths"));
    }

    #[test]
    fn validate_rejects_zero_vendored_mux_pool_bounds() {
        type ZeroMuxPoolBound = (&'static str, fn(&mut Config));

        let cases: [ZeroMuxPoolBound; 5] = [
            ("max_connections", |config: &mut Config| {
                config.vendored.mux_pool.max_connections = 0;
            }),
            ("pipeline_depth", |config: &mut Config| {
                config.vendored.mux_pool.pipeline_depth = 0;
            }),
            ("max_frame_bytes", |config: &mut Config| {
                config.vendored.mux_pool.max_frame_bytes = 0;
            }),
            ("max_outbound_codec_bytes", |config: &mut Config| {
                config.vendored.mux_pool.max_outbound_codec_bytes = 0;
            }),
            ("max_outbound_in_flight_requests", |config: &mut Config| {
                config.vendored.mux_pool.max_outbound_in_flight_requests = 0;
            }),
        ];
        for (field, set_zero) in cases {
            let mut config = Config::default();
            set_zero(&mut config);
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains(field), "unexpected error for {field}: {err}");
        }
    }

    #[test]
    fn validate_sharding_rejects_empty_socket_path_entries() {
        let mut config = Config::default();
        config.vendored.sharding.enabled = true;
        config.vendored.sharding.socket_paths =
            vec!["/tmp/wa-shard-0.sock".to_string(), "  ".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("socket_paths entries must not be empty"));
    }

    #[test]
    fn validate_sharding_accepts_two_non_empty_socket_paths() {
        let mut config = Config::default();
        config.vendored.sharding.enabled = true;
        config.vendored.sharding.socket_paths = vec![
            "/tmp/wa-shard-0.sock".to_string(),
            "/tmp/wa-shard-1.sock".to_string(),
        ];
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_sharding_rejects_socket_paths_over_encoding_capacity() {
        let mut config = Config::default();
        config.vendored.sharding.enabled = true;
        let max = crate::sharding::MAX_SHARD_ID + 1;
        config.vendored.sharding.socket_paths = (0..=max)
            .map(|idx| format!("/tmp/wa-shard-{idx}.sock"))
            .collect();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("supports at most"));
    }

    #[test]
    fn compaction_prompt_config_rejects_unknown_placeholder() {
        let mut config = Config::default();
        config.workflows.compaction_prompts.default = "Please review {{unknown_token}}".to_string();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("Unknown placeholder"));
    }

    #[test]
    fn compaction_prompt_config_rejects_empty_prompt() {
        let mut config = Config::default();
        config.workflows.compaction_prompts.default = "   ".to_string();
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("compaction_prompts.default"));
    }

    #[test]
    fn redaction_patterns_are_valid_regex() {
        let config = Config::default();
        for pattern in &config.safety.redaction.patterns {
            assert!(
                fancy_regex::Regex::new(pattern).is_ok(),
                "Invalid regex pattern: {pattern}"
            );
        }
    }

    // ── ft-1t4o4: fail-closed rejection of unhonored [safety.*] customizations ──

    #[test]
    fn validate_accepts_default_safety_blocks() {
        // Defaults must NOT be rejected — existing default deployments unaffected.
        assert!(
            Config::default().validate().is_ok(),
            "default config must validate cleanly"
        );
    }

    #[test]
    fn validate_accepts_customized_safety_redaction_patterns_and_rejects_invalid_regex() {
        // ft-mgy5t2.17: custom patterns and custom placeholders are wired into
        // PolicyEngine's Redactor and must validate cleanly when well-formed.
        let mut config = Config::default();
        config
            .safety
            .redaction
            .patterns
            .push("custom-secret-[0-9]+".to_string());
        config.safety.redaction.placeholder = "[SCRUBBED]".to_string();
        assert!(
            config.validate().is_ok(),
            "valid custom safety.redaction patterns and placeholder must validate"
        );

        // Planted negative 1: ordinary CLI loading fails closed without
        // exposing a private pattern through Display or Debug diagnostics.
        let error = Config::from_toml(
            r"
            [safety.redaction]
            patterns = ['custom-secret-[0-9]+', 'private-literal-[unclosed-group']
            ",
        )
        .unwrap_err();
        for err in [error.to_string(), format!("{error:?}")] {
            assert!(
                err.contains("safety.redaction.patterns") && err.contains("invalid regex"),
                "{err}"
            );
            assert!(
                !err.contains("private-literal")
                    && !err.contains("unclosed-group")
                    && !err.contains("regex parse error"),
                "redaction validation must not disclose private patterns: {err}"
            );
        }

        // Planted negative 2: blank placeholder fails closed
        let mut empty_placeholder = Config::default();
        empty_placeholder.safety.redaction.placeholder = "   ".to_string();
        let err = empty_placeholder.validate().unwrap_err().to_string();
        assert!(err.contains("safety.redaction.placeholder"), "{err}");
    }

    #[test]
    fn validate_rejects_disabled_safety_redaction() {
        // Disabling redaction is unhonored (it always runs); fail closed rather
        // than let the operator believe redaction is off when it is not.
        let mut config = Config::default();
        config.safety.redaction.enabled = false;
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("ft-1t4o4") && err.contains("safety.redaction"),
            "{err}"
        );
    }

    #[test]
    fn validate_accepts_wired_input_capabilities() {
        for allow_control_chars in [false, true] {
            for allow_arbitrary_text in [false, true] {
                let mut config = Config::default();
                config.safety.capabilities.allow_control_chars = allow_control_chars;
                config.safety.capabilities.allow_arbitrary_text = allow_arbitrary_text;
                config
                    .validate()
                    .expect("wired capability controls are accepted");
            }
        }
    }

    #[test]
    fn hot_reload_requires_restart_for_input_capability_changes() {
        let current = Config::default();
        let mut updated = current.clone();
        updated.safety.capabilities.allow_control_chars = false;
        updated.safety.capabilities.allow_arbitrary_text = false;
        updated.validate().expect("valid operator restrictions");
        let diff = current.diff_for_hot_reload(&updated);
        assert!(!diff.allowed);
        for key in [
            "safety.capabilities.allow_control_chars",
            "safety.capabilities.allow_arbitrary_text",
        ] {
            assert!(diff.forbidden.iter().any(|change| change.name == key));
        }
    }

    #[test]
    fn validate_rejects_unwired_input_capabilities_individually() {
        for key in ["allow_non_agent_panes", "confirm_dangerous_patterns"] {
            let mut config = Config::default();
            config.safety.capabilities.allow_control_chars = false;
            config.safety.capabilities.allow_arbitrary_text = false;
            if key == "allow_non_agent_panes" {
                config.safety.capabilities.allow_non_agent_panes = true;
            } else {
                config.safety.capabilities.confirm_dangerous_patterns = false;
            }
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("ft-1t4o4") && err.contains(key), "{err}");
            assert!(!err.contains("allow_control_chars"), "{err}");
            assert!(!err.contains("allow_arbitrary_text"), "{err}");
        }
    }

    #[test]
    fn validate_accepts_configured_reservation_ttls() {
        let mut config = Config::default();
        config.safety.reservations.default_ttl_secs = 7;
        config.safety.reservations.max_ttl_secs = 11;
        config
            .validate()
            .expect("configured reservation TTLs are honored");
    }

    #[test]
    fn reservation_ttl_changes_require_restart() {
        let original = Config::default();
        let mut updated = original.clone();
        updated.safety.reservations.default_ttl_secs = 7;
        updated.safety.reservations.max_ttl_secs = 11;
        let result = original.diff_for_hot_reload(&updated);
        for key in [
            "safety.reservations.default_ttl_secs",
            "safety.reservations.max_ttl_secs",
        ] {
            assert!(result.forbidden.iter().any(|change| change.name == key));
            assert!(!result.changes.iter().any(|change| change.name == key));
        }
    }

    #[test]
    fn validate_accepts_workflow_reservation_auto_release_toggle() {
        for enabled in [false, true] {
            let mut config = Config::default();
            config.safety.reservations.auto_release_on_complete = enabled;
            config
                .validate()
                .expect("workflow reservation cleanup supports both settings");
        }
    }

    #[test]
    fn workflow_reservation_auto_release_changes_require_restart() {
        let key = "safety.reservations.auto_release_on_complete";
        for enabled in [false, true] {
            let mut original = Config::default();
            original.safety.reservations.auto_release_on_complete = enabled;
            assert!(original.diff_for_hot_reload(&original).allowed);

            let mut updated = original.clone();
            updated.safety.reservations.auto_release_on_complete = !enabled;
            updated
                .validate()
                .expect("valid reservation completion policy");
            let result = original.diff_for_hot_reload(&updated);
            assert!(!result.allowed);
            assert!(result.forbidden.iter().any(|change| change.name == key));
            assert!(!result.changes.iter().any(|change| change.name == key));
        }
    }

    #[test]
    fn validate_rejects_invalid_reservation_ttls() {
        for (default_ttl_secs, max_ttl_secs) in [
            (0, 3600),
            (300, 0),
            (301, 300),
            (1, u64::MAX),
            (u64::MAX, u64::MAX),
        ] {
            let mut config = Config::default();
            config.safety.reservations.default_ttl_secs = default_ttl_secs;
            config.safety.reservations.max_ttl_secs = max_ttl_secs;
            let err = config.validate().unwrap_err().to_string();
            assert!(err.contains("safety.reservations"), "{err}");
        }
    }

    #[test]
    fn validate_rejects_unwired_reservation_conflict_behavior() {
        for auto_release_on_complete in [false, true] {
            let mut config = Config::default();
            config.safety.reservations.default_ttl_secs = 7;
            config.safety.reservations.max_ttl_secs = 11;
            config.safety.reservations.auto_release_on_complete = auto_release_on_complete;
            config.safety.reservations.conflict_behavior = "force".to_string();
            let err = config.validate().unwrap_err().to_string();
            assert!(
                err.contains("ft-1t4o4") && err.contains("conflict_behavior"),
                "{err}"
            );
            assert!(!err.contains("auto_release_on_complete"), "{err}");
            assert!(!err.contains("default_ttl_secs"), "{err}");
            assert!(!err.contains("max_ttl_secs"), "{err}");
        }
    }

    #[test]
    fn validate_rejects_require_reapproval_on_failure_override() {
        let mut config = Config::default();
        config.safety.approval.require_reapproval_on_failure =
            !config.safety.approval.require_reapproval_on_failure;
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("ft-1t4o4") && err.contains("require_reapproval_on_failure"),
            "{err}"
        );
    }

    // ── ft-ta5as: fail-closed rejection of unhonored [ingest] customizations ──

    #[test]
    fn validate_accepts_positive_ingest_backpressure_thresholds() {
        for threshold in [1, 2, 1000, 1024, u32::MAX] {
            let config = Config::from_toml(&format!(
                "[ingest]\nbackpressure_threshold = {threshold}\n\
                 [storage]\nwriter_queue_size = 8\n"
            ))
            .expect("positive thresholds are bounded by the live writer capacity");
            assert_eq!(config.ingest.backpressure_threshold, threshold);
            assert_eq!(
                config
                    .hot_reloadable()
                    .expect("hot config")
                    .ingest_backpressure_threshold,
                threshold
            );
        }
    }

    #[test]
    fn validate_rejects_zero_ingest_backpressure_threshold() {
        let error = Config::from_toml("[ingest]\nbackpressure_threshold = 0\n")
            .expect_err("zero must not permanently pause all capture")
            .to_string();
        assert!(error.contains("ingest.backpressure_threshold must be > 0"));
    }

    #[test]
    fn hot_reload_carries_ingest_backpressure_threshold() {
        let current = Config::default();
        let mut updated = current.clone();
        updated.ingest.backpressure_threshold = 4;
        let diff = current.diff_for_hot_reload(&updated);
        assert!(diff.allowed);
        let change = diff
            .changes
            .iter()
            .find(|change| change.name == "ingest.backpressure_threshold")
            .expect("pressure-only edits must reach the watcher");
        assert_eq!(change.old_value, "1000");
        assert_eq!(change.new_value, "4");
        assert_eq!(
            updated
                .hot_reloadable()
                .expect("hot config")
                .ingest_backpressure_threshold,
            4
        );
    }

    #[test]
    fn validate_rejects_disabled_ingest_gap_detection() {
        // Disabling gap detection is unhonored (recording is unconditional);
        // fail closed rather than let the operator believe gaps are off.
        let mut config = Config::default();
        config.ingest.gap_detection = false;
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("ft-ta5as") && err.contains("gap_detection"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_customized_ingest_gap_detection_threshold_percent() {
        let mut config = Config::default();
        config.ingest.gap_detection_threshold_percent = config
            .ingest
            .gap_detection_threshold_percent
            .wrapping_add(1);
        let err = config.validate().unwrap_err().to_string();
        assert!(
            err.contains("ft-ta5as") && err.contains("gap_detection_threshold_percent"),
            "{err}"
        );
    }

    #[test]
    fn validate_accepts_bounded_ingest_segment_customization() {
        for max_segment_bytes in [1024, 4096, 65536, u32::MAX] {
            let mut config = Config::default();
            config.ingest.max_segment_bytes = max_segment_bytes;
            config
                .validate()
                .expect("wired segment bound must be accepted");
        }
        for max_segment_bytes in [0, 1, 1023] {
            let mut config = Config::default();
            config.ingest.max_segment_bytes = max_segment_bytes;
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("ingest.max_segment_bytes must be >= 1024"));
        }
    }

    #[test]
    fn hot_reload_carries_ingest_segment_limit() {
        let current = Config::default();
        let mut updated = current.clone();
        updated.ingest.max_segment_bytes = 4096;
        let diff = current.diff_for_hot_reload(&updated);
        assert!(diff.allowed);
        let change = diff
            .changes
            .iter()
            .find(|change| change.name == "ingest.max_segment_bytes")
            .expect("segment-only edits must reach the watcher");
        assert_eq!(change.old_value, "65536");
        assert_eq!(change.new_value, "4096");
        assert_eq!(
            updated
                .hot_reloadable()
                .expect("hot config")
                .max_segment_bytes,
            4096
        );
    }

    #[test]
    fn safety_defaults_are_conservative() {
        let config = Config::default();

        // Should require prompt by default
        assert!(config.safety.require_prompt_active);

        // Should block alt-screen by default
        assert!(config.safety.block_alt_screen);

        // Should not allow non-agent panes by default
        assert!(!config.safety.capabilities.allow_non_agent_panes);

        // Should require confirmation for dangerous patterns
        assert!(config.safety.capabilities.confirm_dangerous_patterns);

        // Redaction should be enabled
        assert!(config.safety.redaction.enabled);
    }

    #[test]
    fn distributed_defaults_are_safe() {
        let config = Config::default();
        assert!(!config.distributed.enabled);
        assert_eq!(config.distributed.bind_addr, "127.0.0.1:4141");
        assert!(!config.distributed.allow_insecure);
        assert!(config.distributed.require_tls_for_non_loopback);
    }

    #[test]
    fn distributed_requires_tls_for_non_loopback() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.bind_addr = "0.0.0.0:4141".to_string();
        config.distributed.token_env = Some("FT_TEST_TOKEN".to_string());
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("tls.enabled"));
    }

    #[test]
    fn distributed_allows_insecure_override() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.bind_addr = "0.0.0.0:4141".to_string();
        config.distributed.allow_insecure = true;
        config.distributed.token_env = Some("FT_TEST_TOKEN".to_string());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn distributed_tls_requires_cert_and_key() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.token_env = Some("FT_TEST_TOKEN".to_string());
        config.distributed.tls.enabled = true;
        config.distributed.tls.cert_path = None;
        config.distributed.tls.key_path = None;
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("cert_path"));
    }

    #[test]
    fn distributed_mtls_requires_client_ca() {
        let mut config = Config::default();
        config.distributed.enabled = true;
        config.distributed.auth_mode = DistributedAuthMode::Mtls;
        config.distributed.tls.enabled = true;
        config.distributed.tls.cert_path = Some("/tmp/server.crt".to_string());
        config.distributed.tls.key_path = Some("/tmp/server.key".to_string());
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("client_ca_path"));
    }

    // =========================================================================
    // Pane Filter Tests
    // =========================================================================

    #[test]
    fn pane_filter_default_allows_all() {
        let filter = PaneFilterConfig::default();
        assert!(filter.include.is_empty());
        assert!(filter.exclude.is_empty());
        assert!(!filter.has_rules());

        // With no rules, all panes should be observed
        assert!(filter.check_pane("local", "bash", "/home/user").is_none());
        assert!(filter.check_pane("SSH:remote", "vim", "/tmp").is_none());
    }

    #[test]
    fn pane_filter_exclude_wins_over_include() {
        let mut filter = PaneFilterConfig::default();

        // Include all SSH panes
        filter
            .include
            .push(PaneFilterRule::new("include_ssh").with_domain("SSH:*"));

        // But exclude those with private in cwd
        filter
            .exclude
            .push(PaneFilterRule::new("exclude_private").with_cwd("/home/user/private*"));

        // SSH pane in normal cwd - allowed
        assert!(
            filter
                .check_pane("SSH:remote", "bash", "/home/user/work")
                .is_none()
        );

        // SSH pane in private cwd - excluded (exclude wins)
        let result = filter.check_pane("SSH:remote", "bash", "/home/user/private/secrets");
        assert_eq!(result, Some("exclude_private".to_string()));

        // Local pane - excluded (not in include list)
        let result = filter.check_pane("local", "bash", "/home/user");
        assert_eq!(result, Some("no_include_match".to_string()));
    }

    #[test]
    fn pane_filter_rule_domain_exact_match() {
        let rule = PaneFilterRule::new("test_domain").with_domain("local");

        assert!(rule.matches("local", "any", "any"));
        assert!(!rule.matches("LOCAL", "any", "any")); // case-sensitive
        assert!(!rule.matches("local2", "any", "any"));
        assert!(!rule.matches("SSH:local", "any", "any"));
    }

    #[test]
    fn pane_filter_rule_domain_glob() {
        let rule = PaneFilterRule::new("ssh_glob").with_domain("SSH:*");

        assert!(rule.matches("SSH:remote", "any", "any"));
        assert!(rule.matches("SSH:server.example.com", "any", "any"));
        assert!(!rule.matches("local", "any", "any"));
        assert!(!rule.matches("ssh:remote", "any", "any")); // case-sensitive
    }

    #[test]
    fn pane_filter_rule_title_substring() {
        let rule = PaneFilterRule::new("vim_title").with_title("vim");

        assert!(rule.matches("any", "vim", "any"));
        assert!(rule.matches("any", "nvim - file.rs", "any"));
        assert!(rule.matches("any", "VIM", "any")); // case-insensitive
        assert!(rule.matches("any", "using NEOVIM for editing", "any"));
        assert!(!rule.matches("any", "bash", "any"));
    }

    #[test]
    fn pane_filter_rule_title_regex() {
        let rule = PaneFilterRule::new("bash_regex").with_title("re:^bash.*$");

        assert!(rule.matches("any", "bash", "any"));
        assert!(rule.matches("any", "bash --login", "any"));
        assert!(!rule.matches("any", "using bash here", "any")); // regex anchored to start
        assert!(!rule.matches("any", "zsh", "any"));
    }

    #[test]
    fn pane_filter_rule_cwd_prefix() {
        let rule = PaneFilterRule::new("tmp_cwd").with_cwd("/tmp");

        assert!(rule.matches("any", "any", "/tmp"));
        assert!(rule.matches("any", "any", "/tmp/subdir"));
        assert!(rule.matches("any", "any", "/tmp/deep/nested/path"));
        assert!(!rule.matches("any", "any", "/home/tmp"));
        assert!(!rule.matches("any", "any", "/tmpfile"));
    }

    #[test]
    fn pane_filter_rule_cwd_glob() {
        let rule = PaneFilterRule::new("home_glob").with_cwd("/home/*/private");

        assert!(rule.matches("any", "any", "/home/user/private"));
        assert!(rule.matches("any", "any", "/home/admin/private"));
        assert!(!rule.matches("any", "any", "/home/user/public"));
        assert!(!rule.matches("any", "any", "/home/user"));
    }

    #[test]
    fn pane_filter_rule_and_logic() {
        // Rule with multiple matchers uses AND logic
        let rule = PaneFilterRule::new("ssh_vim")
            .with_domain("SSH:*")
            .with_title("vim");

        // Both match - true
        assert!(rule.matches("SSH:remote", "vim editor", "/home"));

        // Only domain matches - false
        assert!(!rule.matches("SSH:remote", "bash", "/home"));

        // Only title matches - false
        assert!(!rule.matches("local", "vim editor", "/home"));
    }

    #[test]
    fn pane_filter_rule_empty_matches_nothing() {
        let rule = PaneFilterRule::default();

        // Rule with no matchers should match nothing
        assert!(!rule.matches("local", "bash", "/home"));
        assert!(!rule.matches("SSH:remote", "vim", "/tmp"));
    }

    #[test]
    fn pane_filter_rule_validation() {
        // Valid rule
        let valid = PaneFilterRule::new("test").with_domain("local");
        assert!(valid.validate().is_ok());

        // Empty ID
        let mut empty_id = PaneFilterRule::new("test").with_domain("local");
        empty_id.id = String::new();
        assert!(empty_id.validate().is_err());

        // Blank ID
        let mut blank_id = PaneFilterRule::new("test").with_domain("local");
        blank_id.id = " \t".to_string();
        assert!(blank_id.validate().is_err());

        // No matchers
        let no_matchers = PaneFilterRule::new("test");
        assert!(no_matchers.validate().is_err());

        // Empty matcher values
        assert!(
            PaneFilterRule::new("empty_domain")
                .with_domain(" ")
                .validate()
                .is_err()
        );
        assert!(
            PaneFilterRule::new("empty_title")
                .with_title("\t")
                .validate()
                .is_err()
        );
        assert!(
            PaneFilterRule::new("empty_cwd")
                .with_cwd("\n")
                .validate()
                .is_err()
        );

        // Invalid regex
        let invalid_regex = PaneFilterRule::new("test").with_title("re:[invalid(regex");
        assert!(invalid_regex.validate().is_err());
    }

    #[test]
    fn pane_filter_config_toml_roundtrip() {
        let toml = r#"
[ingest]
poll_interval_ms = 100

[ingest.panes]
[[ingest.panes.include]]
id = "observe_ssh"
domain = "SSH:*"

[[ingest.panes.exclude]]
id = "skip_private"
cwd = "/home/*/private"

[[ingest.panes.exclude]]
id = "skip_vim"
title = "vim"
"#;
        let config = Config::from_toml(toml).expect("Failed to parse");

        assert_eq!(config.ingest.poll_interval_ms, 100);
        assert_eq!(config.ingest.panes.include.len(), 1);
        assert_eq!(config.ingest.panes.exclude.len(), 2);

        let include = &config.ingest.panes.include[0];
        assert_eq!(include.id, "observe_ssh");
        assert_eq!(include.domain, Some("SSH:*".to_string()));

        let exclude1 = &config.ingest.panes.exclude[0];
        assert_eq!(exclude1.id, "skip_private");
        assert_eq!(exclude1.cwd, Some("/home/*/private".to_string()));

        let exclude2 = &config.ingest.panes.exclude[1];
        assert_eq!(exclude2.id, "skip_vim");
        assert_eq!(exclude2.title, Some("vim".to_string()));
    }

    #[test]
    fn pane_filter_config_serialization() {
        let mut config = Config::default();
        config
            .ingest
            .panes
            .include
            .push(PaneFilterRule::new("test_include").with_domain("local"));
        config
            .ingest
            .panes
            .exclude
            .push(PaneFilterRule::new("test_exclude").with_cwd("/tmp"));

        let toml = config.to_toml().expect("Failed to serialize");
        let parsed = Config::from_toml(&toml).expect("Failed to parse");

        assert_eq!(parsed.ingest.panes.include.len(), 1);
        assert_eq!(parsed.ingest.panes.exclude.len(), 1);
        assert_eq!(parsed.ingest.panes.include[0].id, "test_include");
        assert_eq!(parsed.ingest.panes.exclude[0].id, "test_exclude");
    }

    #[test]
    fn pane_priority_and_budget_toml_roundtrip() {
        let toml = r#"
[ingest.priorities]
default_priority = 120

[[ingest.priorities.rules]]
id = "high_codex"
priority = 10
title = "codex"

[ingest.budgets]
max_captures_per_sec = 50
max_bytes_per_sec = 1048576
"#;

        let config = Config::from_toml(toml).expect("Failed to parse");

        assert_eq!(config.ingest.priorities.default_priority, 120);
        assert_eq!(config.ingest.priorities.rules.len(), 1);
        assert_eq!(config.ingest.priorities.rules[0].priority, 10);
        assert_eq!(
            config.ingest.priorities.rules[0].matcher.title,
            Some("codex".to_string())
        );
        assert_eq!(config.ingest.budgets.max_captures_per_sec, 50);
        assert_eq!(config.ingest.budgets.max_bytes_per_sec, 1_048_576);
    }

    #[test]
    fn pane_priority_validation_duplicate_ids() {
        let mut config = Config::default();
        config.ingest.priorities.rules = vec![
            PanePriorityRule {
                matcher: PaneFilterRule::new("dup").with_title("codex"),
                priority: 10,
            },
            PanePriorityRule {
                matcher: PaneFilterRule::new("dup").with_title("claude"),
                priority: 20,
            },
        ];

        let err = config.validate().expect_err("Expected validation failure");
        assert!(
            err.to_string().contains("Duplicate pane priority rule id"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn pane_filter_validation_rejects_invalid_rules() {
        let mut config = Config::default();
        config
            .ingest
            .panes
            .include
            .push(PaneFilterRule::new("blank_title").with_title(" \t"));

        let err = config
            .validate()
            .expect_err("Expected pane filter validation failure");
        assert!(
            err.to_string().contains("empty title matcher"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn pane_filter_validation_rejects_duplicate_ids() {
        let mut config = Config::default();
        config
            .ingest
            .panes
            .include
            .push(PaneFilterRule::new("dup").with_title("codex"));
        config
            .ingest
            .panes
            .exclude
            .push(PaneFilterRule::new("dup").with_title("vim"));

        let err = config
            .validate()
            .expect_err("Expected duplicate pane filter rule validation failure");
        assert!(
            err.to_string().contains("Duplicate pane filter rule id"),
            "Unexpected error: {err}"
        );
    }

    #[test]
    fn pane_filter_glob_special_chars() {
        // Test that special regex characters in domain/cwd are properly escaped
        let rule = PaneFilterRule::new("special").with_domain("domain.with.dots");

        assert!(rule.matches("domain.with.dots", "any", "any"));
        assert!(!rule.matches("domainXwithXdots", "any", "any"));
    }

    #[test]
    fn pane_filter_question_mark_glob() {
        let rule = PaneFilterRule::new("single_char").with_domain("SSH:?");

        assert!(rule.matches("SSH:a", "any", "any"));
        assert!(rule.matches("SSH:1", "any", "any"));
        assert!(!rule.matches("SSH:ab", "any", "any"));
        assert!(!rule.matches("SSH:", "any", "any"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dir_sets_secure_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "wa_perm_dir_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        ensure_dir(&dir).expect("ensure_dir");

        let mode = std::fs::metadata(&dir)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn collect_permission_warnings_flags_open_modes() {
        let root = std::env::temp_dir().join(format!(
            "wa_perm_root_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        let config = Config::default();
        let layout = WorkspaceLayout::new(root.clone(), &config.storage, &config.ipc);

        std::fs::create_dir_all(&layout.ft_dir).expect("create ft_dir");
        std::fs::set_permissions(&layout.ft_dir, std::fs::Permissions::from_mode(0o755))
            .expect("set ft_dir perms");

        std::fs::create_dir_all(layout.db_path.parent().expect("db parent"))
            .expect("create db parent");
        std::fs::File::create(&layout.db_path).expect("create db file");
        std::fs::set_permissions(&layout.db_path, std::fs::Permissions::from_mode(0o644))
            .expect("set db perms");

        let warnings = collect_permission_warnings(&layout, None, None, &config.ipc);
        assert!(warnings.iter().any(|w| w.label == "workspace dir"));
        assert!(warnings.iter().any(|w| w.label == "database"));

        let _ = std::fs::remove_file(&layout.db_path);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ==========================================================================
    // Hot Reload Tests
    // ==========================================================================

    #[test]
    fn hot_reload_allows_poll_interval_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.ingest.poll_interval_ms = 500;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].name, "ingest.poll_interval_ms");
        assert_eq!(result.changes[0].old_value, "200");
        assert_eq!(result.changes[0].new_value, "500");
        assert!(result.forbidden.is_empty());
    }

    #[test]
    fn hot_reload_allows_log_level_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.general.log_level = "debug".to_string();

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].name, "general.log_level");
        assert_eq!(result.changes[0].old_value, "info");
        assert_eq!(result.changes[0].new_value, "debug");
    }

    #[test]
    fn hot_reload_allows_retention_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.storage.retention_days = 60;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].name, "storage.retention_days");
    }

    #[test]
    fn hot_reload_allows_gc_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.gc.interval_seconds = 900;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert_eq!(result.changes.len(), 1);
        assert_eq!(result.changes[0].name, "gc.interval_seconds");
    }

    #[test]
    fn hot_reload_allows_pattern_packs_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.patterns.packs = vec!["builtin:core".to_string()];

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert!(result.changes.iter().any(|c| c.name == "patterns.packs"));
    }

    #[test]
    fn hot_reload_allows_trauma_guard_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.safety.trauma_guard.enabled = false;
        config2.safety.trauma_guard.max_consecutive_failures = 7;
        config2.safety.trauma_guard.similarity_threshold = 0.93;
        config2.safety.trauma_guard.window_size = 222;
        config2.safety.trauma_guard.recurrence_window_secs = 600;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "safety.trauma_guard.enabled")
        );
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "safety.trauma_guard.max_consecutive_failures")
        );
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "safety.trauma_guard.similarity_threshold")
        );
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "safety.trauma_guard.window_size")
        );
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "safety.trauma_guard.recurrence_window_secs")
        );
    }

    #[test]
    fn hot_reload_forbids_db_path_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.storage.db_path = "/new/path/ft.db".to_string();

        let result = config1.diff_for_hot_reload(&config2);

        assert!(!result.allowed);
        assert_eq!(result.forbidden.len(), 1);
        assert_eq!(result.forbidden[0].name, "storage.db_path");
        assert!(
            result.forbidden[0]
                .reason
                .contains("cannot be changed at runtime")
        );
    }

    #[test]
    fn hot_reload_forbids_data_dir_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.general.data_dir = "/new/data/dir".to_string();

        let result = config1.diff_for_hot_reload(&config2);

        assert!(!result.allowed);
        assert!(
            result
                .forbidden
                .iter()
                .any(|f| f.name == "general.data_dir")
        );
    }

    #[test]
    fn hot_reload_forbids_writer_queue_size_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.storage.writer_queue_size = 50000;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(!result.allowed);
        assert!(
            result
                .forbidden
                .iter()
                .any(|f| f.name == "storage.writer_queue_size")
        );
    }

    #[test]
    fn hot_reload_forbids_recorder_backend_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.storage.recorder_backend =
            crate::recorder_storage::RecorderBackendKind::FrankenSqlite;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(!result.allowed);
        assert!(
            result
                .forbidden
                .iter()
                .any(|f| f.name == "storage.recorder_backend")
        );
    }

    #[test]
    fn hot_reload_forbids_mcp_client_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.mcp_client.enabled = true;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(!result.allowed);
        assert!(result.forbidden.iter().any(|f| f.name == "mcp_client"));
    }

    #[test]
    fn hot_reload_requires_restart_for_every_redaction_policy_change() {
        let mut original = Config::default();
        original.safety.redaction.patterns = vec![
            "private-old-[0-9]+".to_string(),
            "private-second-[0-9]+".to_string(),
        ];
        original.safety.redaction.placeholder = "[PRIVATE_OLD_MARKER]".to_string();
        original.validate().expect("valid startup redaction policy");

        for case in [
            "add_pattern",
            "remove_pattern",
            "replace_pattern",
            "reorder_patterns",
            "placeholder",
            "enabled",
            "redact_audit",
            "redact_segments",
        ] {
            let mut updated = original.clone();
            match case {
                "add_pattern" => updated
                    .safety
                    .redaction
                    .patterns
                    .push("private-new-[0-9]+".to_string()),
                "remove_pattern" => updated.safety.redaction.patterns.clear(),
                "replace_pattern" => {
                    updated.safety.redaction.patterns[0] = "private-new-[0-9]+".to_string();
                }
                "reorder_patterns" => updated.safety.redaction.patterns.reverse(),
                "placeholder" => {
                    updated.safety.redaction.placeholder = "[PRIVATE_NEW_MARKER]".to_string();
                }
                // These are rejected at config loading too, but the diff must
                // stay fail-closed for programmatically constructed configs.
                "enabled" => updated.safety.redaction.enabled = false,
                "redact_audit" => updated.safety.redaction.redact_audit = false,
                "redact_segments" => updated.safety.redaction.redact_segments = false,
                _ => unreachable!("known redaction policy test case"),
            }

            let result = original.diff_for_hot_reload(&updated);
            assert!(!result.allowed, "{case} must require a restart");
            assert_eq!(result.forbidden.len(), 1, "{case}");
            assert_eq!(result.forbidden[0].name, "safety.redaction", "{case}");
            assert!(result.forbidden[0].reason.contains("restart"), "{case}");
            assert!(result.changes.is_empty(), "{case}");
            for diagnostic in [result.to_string(), format!("{result:?}")] {
                for secret in [
                    "private-old",
                    "private-second",
                    "private-new",
                    "PRIVATE_OLD_MARKER",
                    "PRIVATE_NEW_MARKER",
                ] {
                    assert!(
                        !diagnostic.contains(secret),
                        "{case} must not reflect redaction policy contents"
                    );
                }
            }
        }
    }

    #[test]
    fn unchanged_redaction_policy_preserves_allowed_reload_but_mixed_changes_fail_closed() {
        let original = Config::from_toml(
            r"
            [safety.redaction]
            patterns = ['operator-only-[0-9]+']
            placeholder = '[CUSTOM_MASK]'
            ",
        )
        .expect("valid custom startup policy");
        let unchanged = original.diff_for_hot_reload(&original.clone());
        assert!(unchanged.allowed);
        assert!(unchanged.changes.is_empty());
        assert!(unchanged.forbidden.is_empty());

        let mut updated = original.clone();
        updated.general.log_level = "debug".to_string();
        let allowed = original.diff_for_hot_reload(&updated);
        assert!(allowed.allowed);
        assert_eq!(allowed.changes.len(), 1);
        assert_eq!(allowed.changes[0].name, "general.log_level");
        assert!(allowed.forbidden.is_empty());

        updated
            .safety
            .redaction
            .patterns
            .push("extra-private".to_string());
        let mixed = original.diff_for_hot_reload(&updated);
        assert!(!mixed.allowed);
        assert_eq!(mixed.forbidden.len(), 1);
        assert_eq!(mixed.forbidden[0].name, "safety.redaction");
        assert_eq!(mixed.changes.len(), 1);
        assert_eq!(mixed.changes[0].name, "general.log_level");
    }

    #[test]
    fn hot_reload_forbids_backpressure_policy_change() {
        let original = Config::default();
        for input in [
            "enabled = false",
            "yellow_capture = 0.1",
            "red_capture = 0.9",
            "yellow_write = 0.1",
            "red_write = 0.9",
            "hysteresis_ms = 60000",
        ] {
            let changed = Config::from_toml(&format!("[backpressure]\n{input}\n"))
                .expect("valid startup pressure policy");
            let result = original.diff_for_hot_reload(&changed);
            assert!(!result.allowed, "{input} needs a controller restart");
            assert!(result.forbidden.iter().any(|change| {
                change.name == "backpressure" && change.reason.contains("restart")
            }));
        }
    }

    #[test]
    fn hot_reload_forbids_fleet_scrollback_budget_change() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.fleet_scrollback.per_pane_budget_bytes = 65_536;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(!result.allowed);
        assert!(
            result
                .forbidden
                .iter()
                .any(|change| change.name == "fleet_scrollback")
        );
    }

    #[test]
    fn hot_reload_no_changes_detected() {
        let config1 = Config::default();
        let config2 = Config::default();

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert!(result.changes.is_empty());
        assert!(result.forbidden.is_empty());
    }

    #[test]
    fn hot_reload_multiple_allowed_changes() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.general.log_level = "debug".to_string();
        config2.ingest.poll_interval_ms = 500;
        config2.storage.retention_days = 60;

        let result = config1.diff_for_hot_reload(&config2);

        assert!(result.allowed);
        assert_eq!(result.changes.len(), 3);
        assert!(result.changes.iter().any(|c| c.name == "general.log_level"));
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "ingest.poll_interval_ms")
        );
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "storage.retention_days")
        );
    }

    #[test]
    fn hot_reload_mixed_allowed_and_forbidden() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.general.log_level = "debug".to_string(); // Allowed
        config2.storage.db_path = "/new/path/ft.db".to_string(); // Forbidden

        let result = config1.diff_for_hot_reload(&config2);

        // Should be forbidden overall
        assert!(!result.allowed);
        // But should still report what would have been allowed
        assert!(result.changes.iter().any(|c| c.name == "general.log_level"));
        assert!(result.forbidden.iter().any(|f| f.name == "storage.db_path"));
    }

    #[test]
    fn hot_reloadable_config_extracts_correctly() {
        let mut config = Config::default();
        config.general.log_level = "debug".to_string();
        config.ingest.poll_interval_ms = 500;
        config.ingest.priorities.default_priority = 42;
        config.ingest.budgets.max_captures_per_sec = 25;
        config.storage.retention_days = 45;
        config.gc.enabled = false;
        config.gc.interval_seconds = 900;
        config.gc.vacuum_threshold = 0.33;
        config.gc.log_report = false;
        config.patterns.packs = vec!["builtin:core".to_string()];
        config.safety.trauma_guard.enabled = false;
        config.safety.trauma_guard.max_consecutive_failures = 5;
        config.safety.trauma_guard.similarity_threshold = 0.9;
        config.safety.trauma_guard.window_size = 222;
        // ft-tkke8: a custom tier policy must flow through the hot-reload
        // channel so the maintenance loop's cleanup_apply honours it.
        config.storage.retention_tiers = vec![RetentionTier {
            name: "audit-keep".to_string(),
            retention_days: 365,
            severities: vec!["critical".to_string()],
            event_types: vec![],
            handled: None,
        }];

        let hot = config
            .hot_reloadable()
            .expect("compile hot-reload retention policy");

        assert_eq!(hot.log_level, "debug");
        assert_eq!(hot.poll_interval_ms, 500);
        assert_eq!(hot.retention_policy.tiers().len(), 1);
        assert_eq!(hot.retention_policy.tiers()[0].name, "audit-keep");
        assert_eq!(hot.retention_policy.tiers()[0].retention_days, 365);
        assert_eq!(hot.pane_priorities.default_priority, 42);
        assert_eq!(hot.capture_budgets.max_captures_per_sec, 25);
        assert_eq!(hot.retention_days, 45);
        assert!(!hot.gc.enabled);
        assert_eq!(hot.gc.interval_seconds, 900);
        assert!((hot.gc.vacuum_threshold - 0.33).abs() < f64::EPSILON);
        assert!(!hot.gc.log_report);
        assert_eq!(hot.patterns.packs, vec!["builtin:core".to_string()]);
        assert!(!hot.trauma_guard.enabled);
        assert_eq!(hot.trauma_guard.max_consecutive_failures, 5);
        assert!((hot.trauma_guard.similarity_threshold - 0.9).abs() < f64::EPSILON);
        assert_eq!(hot.trauma_guard.window_size, 222);
    }

    #[test]
    fn hot_reload_result_display_format() {
        let config1 = Config::default();
        let mut config2 = Config::default();
        config2.ingest.poll_interval_ms = 500;
        config2.storage.db_path = "/forbidden/path".to_string();

        let result = config1.diff_for_hot_reload(&config2);
        let output = format!("{result}");

        assert!(output.contains("Forbidden changes"));
        assert!(output.contains("storage.db_path"));
        assert!(output.contains("Hot-reloadable changes"));
        assert!(output.contains("ingest.poll_interval_ms"));
    }

    #[test]
    fn mcp_client_toml_parses() {
        let cfg = Config::from_toml(
            r#"
[mcp_client]
enabled = true
discovery_enabled = true
include_default_paths = false
discovery_paths = ["~/.config/mcp/custom.json", "/tmp/mcp.json"]
preferred_servers = ["filesystem", "git"]
timeout_ms = 45000
max_retries = 2
retry_delay_ms = 250
proxy_enabled = true
proxy_prefix = "remote"
proxy_mount_all_discovered = false
proxy_servers = ["filesystem", "git"]
proxy_strict = false
proxy_fallback_to_local = true
proxy_allow_mutating_tools = false
"#,
        )
        .expect("parse mcp_client config");

        assert!(cfg.mcp_client.enabled);
        assert!(cfg.mcp_client.discovery_enabled);
        assert!(!cfg.mcp_client.include_default_paths);
        assert_eq!(cfg.mcp_client.discovery_paths.len(), 2);
        assert_eq!(
            cfg.mcp_client.preferred_servers,
            vec!["filesystem".to_string(), "git".to_string()]
        );
        assert_eq!(cfg.mcp_client.timeout_ms, 45_000);
        assert_eq!(cfg.mcp_client.max_retries, 2);
        assert_eq!(cfg.mcp_client.retry_delay_ms, 250);
        assert!(cfg.mcp_client.proxy_enabled);
        assert_eq!(cfg.mcp_client.proxy_prefix, "remote");
        assert!(!cfg.mcp_client.proxy_mount_all_discovered);
        assert_eq!(
            cfg.mcp_client.proxy_servers,
            vec!["filesystem".to_string(), "git".to_string()]
        );
        assert!(!cfg.mcp_client.proxy_strict);
        assert!(cfg.mcp_client.proxy_fallback_to_local);
        assert!(!cfg.mcp_client.proxy_allow_mutating_tools);
    }

    #[test]
    fn mcp_client_validation_rejects_zero_timeout() {
        let mut config = Config::default();
        config.mcp_client.enabled = true;
        config.mcp_client.timeout_ms = 0;

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("mcp_client.timeout_ms"));
    }

    #[test]
    fn mcp_client_validation_rejects_empty_discovery_path() {
        let mut config = Config::default();
        config.mcp_client.enabled = true;
        config.mcp_client.discovery_paths = vec!["  ".to_string()];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("mcp_client.discovery_paths[0]"));
    }

    #[test]
    fn mcp_client_validation_rejects_proxy_when_disabled() {
        let mut config = Config::default();
        config.mcp_client.enabled = false;
        config.mcp_client.proxy_enabled = true;

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("mcp_client.proxy_enabled requires mcp_client.enabled=true"));
    }

    #[test]
    fn mcp_client_validation_rejects_contradictory_proxy_failure_policy() {
        // ft-b877r: proxy_strict and proxy_fallback_to_local must be inverses;
        // equal values are contradictory (both collapse to fail_fast=true).
        for &flag in &[true, false] {
            let mut config = Config::default();
            config.mcp_client.enabled = true;
            config.mcp_client.proxy_enabled = true;
            config.mcp_client.proxy_strict = flag;
            config.mcp_client.proxy_fallback_to_local = flag;

            let err = config.validate().unwrap_err().to_string();
            assert!(
                err.contains(
                    "mcp_client.proxy_strict and mcp_client.proxy_fallback_to_local must be opposites"
                ),
                "expected contradiction error when both are {flag}, got: {err}"
            );
        }
    }

    #[test]
    fn mcp_client_validation_accepts_inverse_proxy_failure_policy() {
        // ft-b877r: the two coherent combos (exactly one flag set) validate.
        for (strict, fallback) in [(true, false), (false, true)] {
            let mut config = Config::default();
            config.mcp_client.enabled = true;
            config.mcp_client.proxy_enabled = true;
            config.mcp_client.proxy_strict = strict;
            config.mcp_client.proxy_fallback_to_local = fallback;

            assert!(
                config.validate().is_ok(),
                "inverse proxy failure policy (strict={strict}, fallback={fallback}) must validate"
            );
        }
    }

    #[test]
    fn mcp_client_validation_rejects_proxy_prefix_with_slash() {
        let mut config = Config::default();
        config.mcp_client.enabled = true;
        config.mcp_client.proxy_enabled = true;
        config.mcp_client.proxy_prefix = "remote/prod".to_string();

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("mcp_client.proxy_prefix"));
    }

    #[test]
    fn mcp_client_validation_redacts_secret_shaped_duplicate_preferred_server() {
        let mut config = Config::default();
        config.mcp_client.enabled = true;
        let server_name = format!(
            "{}-{}",
            ["sk", "ant", "api03"].join("-"),
            "AAAAAAAAAAAAAAAAAAAAAAAA"
        );
        config.mcp_client.preferred_servers =
            vec![server_name.to_string(), server_name.to_ascii_uppercase()];

        let err = config.validate().unwrap_err().to_string();

        assert!(err.contains("mcp_client.preferred_servers contains duplicate server name"));
        assert!(
            !err.contains(&server_name),
            "raw preferred server secret leaked in validation error: {err}"
        );
        assert!(
            err.contains("[REDACTED]"),
            "expected redaction marker in validation error: {err}"
        );
    }

    #[test]
    fn mcp_client_validation_rejects_duplicate_proxy_servers() {
        let mut config = Config::default();
        config.mcp_client.enabled = true;
        config.mcp_client.proxy_enabled = true;
        config.mcp_client.proxy_servers = vec!["alpha".to_string(), "ALPHA".to_string()];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("mcp_client.proxy_servers contains duplicate server name"));
    }

    #[test]
    fn mcp_client_validation_redacts_secret_shaped_duplicate_proxy_server() {
        let mut config = Config::default();
        config.mcp_client.enabled = true;
        config.mcp_client.proxy_enabled = true;
        let server_name = format!(
            "{}-{}",
            ["sk", "ant", "api03"].join("-"),
            "BBBBBBBBBBBBBBBBBBBBBBBB"
        );
        config.mcp_client.proxy_servers =
            vec![server_name.to_string(), server_name.to_ascii_uppercase()];

        let err = config.validate().unwrap_err().to_string();

        assert!(err.contains("mcp_client.proxy_servers contains duplicate server name"));
        assert!(
            !err.contains(&server_name),
            "raw proxy server secret leaked in validation error: {err}"
        );
        assert!(
            err.contains("[REDACTED]"),
            "expected redaction marker in validation error: {err}"
        );
    }

    #[test]
    fn mcp_client_normalize_paths_expands_tilde() {
        let Some(home) = dirs::home_dir() else {
            return;
        };

        let mut config = Config::default();
        config.mcp_client.discovery_paths = vec!["~/.config/mcp/custom.json".to_string()];
        config.normalize_paths();

        let expanded = PathBuf::from(&config.mcp_client.discovery_paths[0]);
        assert_eq!(expanded, home.join(".config/mcp/custom.json"));
    }

    // ========================================================================
    // NotificationConfig tests (wa-psm.3)
    // ========================================================================

    #[test]
    fn notification_config_defaults() {
        let nc = NotificationConfig::default();
        assert!(nc.enabled);
        assert_eq!(nc.cooldown_ms, 30_000);
        assert_eq!(nc.dedup_window_ms, 300_000);
        assert_eq!(nc.include, [] as [std::string::String; 0]);
        assert_eq!(nc.exclude, [] as [std::string::String; 0]);
        assert!(nc.min_severity.is_none());
        assert_eq!(nc.agent_types, [] as [std::string::String; 0]);
    }

    #[test]
    fn notification_config_in_default_config() {
        let config = Config::default();
        assert!(config.notifications.enabled);
    }

    #[test]
    fn notification_config_toml_roundtrip() {
        let toml_str = r#"
[notifications]
enabled = true
cooldown_ms = 5000
dedup_window_ms = 60000
include = ["*.error", "codex.*"]
exclude = ["test.*"]
min_severity = "warning"
agent_types = ["codex", "claude_code"]
"#;
        let config: Config = toml::from_str(toml_str).expect("parse");
        assert!(config.notifications.enabled);
        assert_eq!(config.notifications.cooldown_ms, 5000);
        assert_eq!(config.notifications.dedup_window_ms, 60000);
        assert_eq!(config.notifications.include, vec!["*.error", "codex.*"]);
        assert_eq!(config.notifications.exclude, vec!["test.*"]);
        assert_eq!(
            config.notifications.min_severity,
            Some("warning".to_string())
        );
        assert_eq!(
            config.notifications.agent_types,
            vec!["codex", "claude_code"]
        );
    }

    #[test]
    fn notification_config_builds_event_filter() {
        let nc = NotificationConfig {
            enabled: true,
            notify_only: false,
            cooldown_ms: 1000,
            dedup_window_ms: 5000,
            include: vec!["codex.*".to_string()],
            exclude: vec!["*.debug".to_string()],
            min_severity: Some("warning".to_string()),
            agent_types: vec!["codex".to_string()],
            webhooks: Vec::new(),
            desktop: crate::desktop_notify::DesktopNotifyConfig::default(),
            email: crate::email_notify::EmailNotifyConfig::default(),
        };
        let filter = nc.to_event_filter();
        assert!(!filter.is_permissive());
    }

    #[test]
    fn notification_config_builds_gate() {
        let nc = NotificationConfig::default();
        let _gate = nc.to_notification_gate();
        // Smoke test: gate creation doesn't panic
    }

    #[test]
    fn notification_config_missing_section_uses_defaults() {
        // Config with no [notifications] section
        let toml_str = r#"
[general]
log_level = "debug"
"#;
        let config: Config = toml::from_str(toml_str).expect("parse");
        assert!(config.notifications.enabled);
        assert_eq!(config.notifications.cooldown_ms, 30_000);
    }

    #[test]
    fn notification_config_validation_rejects_bad_min_severity() {
        let mut config = Config::default();
        config.notifications.min_severity = Some("loud".to_string());
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("notifications.min_severity"));
    }

    #[test]
    fn notification_config_validation_rejects_bad_agent_type() {
        let mut config = Config::default();
        config.notifications.agent_types = vec!["codex".to_string(), "nonsense".to_string()];
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("notifications.agent_types[1]"));
    }

    #[test]
    fn notification_config_validation_rejects_duplicate_webhook_names() {
        use std::collections::HashMap;

        let mut config = Config::default();
        config.notifications.webhooks = vec![
            crate::webhook::WebhookEndpointConfig {
                name: "alerts".to_string(),
                url: "https://example.com/one".to_string(),
                template: crate::webhook::WebhookTemplate::Generic,
                events: Vec::new(),
                headers: HashMap::new(),
                enabled: true,
            },
            crate::webhook::WebhookEndpointConfig {
                name: "alerts".to_string(),
                url: "https://example.com/two".to_string(),
                template: crate::webhook::WebhookTemplate::Generic,
                events: Vec::new(),
                headers: HashMap::new(),
                enabled: true,
            },
        ];

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("duplicate name"));
    }

    #[test]
    fn notification_config_webhook_url_rejects_malformed_endpoints() {
        for endpoint in [
            "",
            "   ",
            "http://",
            "https://",
            "https://:443/hook",
            "https://bad host.invalid/hook",
            "https://[::1/hook",
            "https://example.invalid:not-a-port/hook",
            "https://example.invalid:65536/hook",
            "https://example.invalid:/hook",
            "/relative/hook",
            "ftp://example.invalid/hook",
            "file:///tmp/hook",
            "https:/example.invalid/hook",
            "https:///example.invalid/hook",
            " https://example.invalid/hook",
            "https://@example.invalid/hook",
            "https://user:password@example.invalid/hook",
            "https://%75ser:password@example.invalid/hook",
            "https://user%40example.invalid/hook",
        ] {
            let mut config = Config::default();
            config
                .notifications
                .webhooks
                .push(crate::webhook::WebhookEndpointConfig {
                    name: "alerts".to_string(),
                    url: endpoint.to_string(),
                    template: crate::webhook::WebhookTemplate::Generic,
                    events: Vec::new(),
                    headers: std::collections::HashMap::new(),
                    enabled: true,
                });
            let error = config.validate().expect_err("reject malformed webhook URL");
            assert!(error.to_string().contains("notifications.webhooks[0].url"));
        }
    }

    #[test]
    fn notification_config_webhook_url_accepts_supported_parsed_endpoints() {
        for endpoint in [
            "http://example.invalid/hook",
            "https://example.invalid:8443/path?query=value",
            "http://localhost:8080/hook",
            "http://127.0.0.1:8080/hook",
            "https://[::1]:8443/hook",
            "https://example.invalid?query=value",
            "https://example.invalid/path%40name?query=user%40value",
            // The scheme is case-insensitive (RFC 3986 section 3.1), and the
            // HTTP transport honors that since asupersync 0.6.
            "hTtPs://example.invalid/hook",
        ] {
            let mut config = Config::default();
            config
                .notifications
                .webhooks
                .push(crate::webhook::WebhookEndpointConfig {
                    name: "alerts".to_string(),
                    url: endpoint.to_string(),
                    template: crate::webhook::WebhookTemplate::Generic,
                    events: Vec::new(),
                    headers: std::collections::HashMap::new(),
                    enabled: true,
                });
            config
                .validate()
                .expect("accept supported parsed webhook URL");
        }
    }

    #[test]
    fn notification_config_webhook_url_errors_do_not_echo_credentials() {
        for endpoint in [
            "https://synthetic-user:synthetic-password@bad host.invalid/private-path?private-query=value",
            "https://synthetic-user:synthetic-password@example.invalid/private-path?private-query=value",
            "ftp://synthetic-user:synthetic-password@example.invalid/private-path?private-query=value",
        ] {
            let mut config = Config::default();
            config
                .notifications
                .webhooks
                .push(crate::webhook::WebhookEndpointConfig {
                    name: "alerts".to_string(),
                    url: endpoint.to_string(),
                    template: crate::webhook::WebhookTemplate::Generic,
                    events: Vec::new(),
                    headers: std::collections::HashMap::new(),
                    enabled: true,
                });
            let error = config
                .validate()
                .expect_err("reject invalid webhook URL")
                .to_string();
            assert!(error.contains("notifications.webhooks[0].url"));
            for private_part in [
                "synthetic-user",
                "synthetic-password",
                "private-path",
                "private-query",
            ] {
                assert!(!error.contains(private_part));
            }
        }
    }

    #[test]
    fn notification_config_validation_rejects_invalid_email_settings() {
        let mut config = Config::default();
        config.notifications.email.enabled = true;
        config.notifications.email.smtp_host = "smtp.example.com".to_string();
        config.notifications.email.from = "wa@example.com".to_string();
        config.notifications.email.to = vec!["ops@example.com".to_string()];
        config.notifications.email.username = Some("mailer".to_string());

        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("notifications.email.username"));
        assert!(err.contains("notifications.email.password"));
    }

    #[test]
    fn default_config_serializes_notifications_section() {
        let config = Config::default();
        let toml = config.to_toml().expect("Failed to serialize");
        assert!(toml.contains("[notifications]"));
    }

    // =========================================================================
    // Retention Tiers Tests
    // =========================================================================

    #[test]
    fn default_retention_tiers_exist() {
        let config = StorageConfig::default();
        #[cfg(unix)]
        let expected_backend = crate::recorder_storage::RecorderBackendKind::AppendLog;
        #[cfg(not(unix))]
        let expected_backend = crate::recorder_storage::RecorderBackendKind::Rusqlite;
        assert_eq!(config.recorder_backend, expected_backend);
        assert_eq!(config.retention_tiers.len(), 3);
        assert_eq!(config.retention_tiers[0].name, "critical");
        assert_eq!(config.retention_tiers[0].retention_days, 90);
        assert_eq!(config.retention_tiers[1].name, "warning");
        assert_eq!(config.retention_tiers[1].retention_days, 30);
        assert_eq!(config.retention_tiers[2].name, "info");
        assert_eq!(config.retention_tiers[2].retention_days, 7);
    }

    #[test]
    fn storage_recorder_backend_toml_accepts_rusqlite() {
        let config = Config::from_toml(
            r#"
[storage]
recorder_backend = "rusqlite"
"#,
        )
        .expect("rusqlite backend should parse and validate");
        assert_eq!(
            config.storage.recorder_backend,
            crate::recorder_storage::RecorderBackendKind::Rusqlite
        );
        assert_eq!(
            config.recorder_backend_selection().unwrap(),
            crate::recorder_storage::RecorderBackendSelection::Rusqlite
        );
    }

    #[test]
    fn storage_fts_config_roundtrips_and_reaches_the_writer_owner() {
        let default = Config::default();
        assert!(!default.storage.fts.deferred);
        assert!(
            !crate::storage::StorageConfig::from(&default)
                .background_fts
                .deferred
        );
        let configured = Config::from_toml(
            "[storage.fts]\ndeferred = true\nsync_interval_ms = 250\nbatch_size = 8\nmax_batch_bytes = 4096\nintegrity_interval_secs = 60\n",
        ).unwrap();
        let writer = crate::storage::StorageConfig::from(&configured);
        assert!(writer.background_fts.deferred);
        assert!(
            !writer.defer_fts_triggers,
            "only the live owner may activate deferral"
        );
        assert_eq!(writer.background_fts, configured.storage.fts);
        assert_eq!(writer.background_fts.sync_config().batch_size, 8);
        let roundtrip = Config::from_toml(&configured.to_toml().unwrap()).unwrap();
        assert_eq!(roundtrip.storage.fts, configured.storage.fts);
        let diff = default.diff_for_hot_reload(&configured);
        assert!(!diff.allowed);
        assert!(
            diff.forbidden
                .iter()
                .any(|change| change.name == "storage.fts")
        );
    }

    #[test]
    fn storage_fts_config_rejects_unbounded_or_misspelled_controls() {
        for value in [
            "sync_interval_ms = 0",
            "sync_interval_ms = 60001",
            "batch_size = 0",
            "batch_size = 4097",
            "max_batch_bytes = 0",
            "max_batch_bytes = 16777217",
            "integrity_interval_secs = 0",
            "integrity_interval_secs = 86401",
            "defered = true",
        ] {
            assert!(
                Config::from_toml(&format!("[storage.fts]\n{value}\n")).is_err(),
                "{value}"
            );
        }
        let config = Config::from_toml(
            "[storage.fts]\nsync_interval_ms = 100\nbatch_size = 4096\nmax_batch_bytes = 16777216\nintegrity_interval_secs = 86400\n",
        ).unwrap();
        assert!(config.storage.fts.validate().is_ok());
    }

    #[test]
    fn storage_recorder_retention_defaults_preserve_watcher_limits() {
        let storage = StorageConfig::default();
        let (append_log, rusqlite) = storage.recorder_retention_policies().unwrap();
        assert_eq!(
            append_log,
            crate::recorder_storage::AppendLogRetention::WATCHER_DEFAULT
        );
        assert_eq!(
            rusqlite,
            crate::recorder_storage::RusqliteRetention::WATCHER_DEFAULT
        );
        storage.validate().unwrap();
    }

    #[test]
    fn storage_recorder_retention_toml_resolves_custom_and_maximum_limits() {
        for (total_mb, roll_mb) in [(8_u32, 2_u32), (u32::MAX, u32::MAX)] {
            let config = Config::from_toml(&format!(
                "[storage]\nrecorder_max_total_mb = {total_mb}\nrecorder_roll_mb = {roll_mb}\n"
            ))
            .unwrap();
            let (append_log, rusqlite) = config.storage.recorder_retention_policies().unwrap();
            assert_eq!(
                append_log.max_total_bytes,
                u64::from(total_mb) * 1024 * 1024
            );
            assert_eq!(append_log.roll_at_bytes, u64::from(roll_mb) * 1024 * 1024);
            assert_eq!(rusqlite.max_total_bytes, append_log.max_total_bytes);
            let roundtrip = Config::from_toml(&config.to_toml().unwrap()).unwrap();
            assert_eq!(roundtrip.storage.recorder_max_total_mb, total_mb);
            assert_eq!(roundtrip.storage.recorder_roll_mb, roll_mb);
        }
    }

    #[test]
    fn storage_recorder_retention_rejects_zero_reversed_and_out_of_range_limits() {
        for (values, expected_key) in [
            ("recorder_max_total_mb = 0", "recorder_max_total_mb"),
            ("recorder_roll_mb = 0", "recorder_roll_mb"),
            (
                "recorder_max_total_mb = 1\nrecorder_roll_mb = 2",
                "recorder_roll_mb",
            ),
            (
                "recorder_max_total_mb = 4294967296",
                "recorder_max_total_mb",
            ),
            ("recorder_roll_mb = -1", "recorder_roll_mb"),
        ] {
            let error = Config::from_toml(&format!("[storage]\n{values}\n"))
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected_key), "{values}: {error}");
        }
    }

    #[test]
    fn storage_recorder_retention_changes_require_watcher_restart() {
        let original = Config::default();
        assert!(original.diff_for_hot_reload(&original).allowed);
        for key in ["storage.recorder_max_total_mb", "storage.recorder_roll_mb"] {
            let mut changed = original.clone();
            if key == "storage.recorder_max_total_mb" {
                changed.storage.recorder_max_total_mb = 4096;
            } else {
                changed.storage.recorder_roll_mb = 512;
            }
            let diff = original.diff_for_hot_reload(&changed);
            assert!(!diff.allowed);
            assert!(
                diff.forbidden
                    .iter()
                    .any(|change| change.name == key && change.reason.contains("restart"))
            );
        }
    }

    #[test]
    fn storage_recorder_time_retention_config_requires_usable_append_log_policy() {
        let config = Config::from_toml(
            "[storage]\nrecorder_backend = 'append_log'\nrecorder_max_age_hours = 168\nrecorder_roll_interval_secs = 3600\n",
        )
        .unwrap();
        let (policy, _) = config.storage.recorder_retention_policies().unwrap();
        assert_eq!(policy.max_age_ms, Some(168 * 3_600_000));
        assert_eq!(policy.roll_after_ms, Some(3_600_000));
        assert!(policy.has_time_policy());
        let restored = Config::from_toml(&config.to_toml().unwrap()).unwrap();
        assert_eq!(restored.storage.recorder_max_age_hours, 168);
        assert_eq!(restored.storage.recorder_roll_interval_secs, 3600);

        for values in [
            "recorder_backend = 'rusqlite'\nrecorder_max_age_hours = 1\nrecorder_roll_interval_secs = 1",
            "recorder_backend = 'rusqlite'\nrecorder_roll_interval_secs = 1",
            "recorder_backend = 'append_log'\nrecorder_max_age_hours = 1",
            "recorder_backend = 'append_log'\nrecorder_max_age_hours = 1\nrecorder_roll_interval_secs = 3601",
            "recorder_backend = 'append_log'\nrecorder_max_age_hours = -1",
            "recorder_backend = 'append_log'\nrecorder_roll_interval_secs = 4294967296",
        ] {
            assert!(
                Config::from_toml(&format!("[storage]\n{values}\n")).is_err(),
                "{values}"
            );
        }

        let largest = StorageConfig {
            recorder_backend: crate::recorder_storage::RecorderBackendKind::AppendLog,
            recorder_max_age_hours: u32::MAX,
            recorder_roll_interval_secs: u32::MAX,
            ..StorageConfig::default()
        };
        let (policy, _) = largest.recorder_retention_policies().unwrap();
        assert_eq!(policy.max_age_ms, Some(u64::from(u32::MAX) * 3_600_000));
        assert_eq!(policy.roll_after_ms, Some(u64::from(u32::MAX) * 1000));
    }

    #[test]
    fn storage_recorder_time_retention_requires_restart_and_defaults_off() {
        let original = Config::default();
        let (policy, _) = original.storage.recorder_retention_policies().unwrap();
        assert!(!policy.has_time_policy());
        for (key, age, interval) in [
            ("storage.recorder_max_age_hours", 1, 0),
            ("storage.recorder_roll_interval_secs", 0, 60),
        ] {
            let mut changed = original.clone();
            changed.storage.recorder_max_age_hours = age;
            changed.storage.recorder_roll_interval_secs = interval;
            let diff = original.diff_for_hot_reload(&changed);
            assert!(!diff.allowed);
            assert!(diff.forbidden.iter().any(|change| change.name == key));
        }
    }

    #[cfg(not(feature = "frankensqlite-recorder"))]
    #[test]
    fn storage_recorder_backend_toml_rejects_frankensqlite_through_shared_selector() {
        // The not-yet-implemented backend is still deserializable so config
        // inspection can report it precisely, but the validated production
        // path must reject it.
        let mut config = Config::from_toml_unvalidated(
            r#"
[storage]
recorder_backend = "frankensqlite"
"#,
        )
        .expect("frankensqlite backend parses");
        let temp = tempfile::tempdir().expect("create config validation tempdir");
        let sentinel_path = temp.path().join("must-not-be-mutated.sqlite3");
        let sentinel = b"config-validation-sentinel";
        std::fs::write(&sentinel_path, sentinel).expect("write sentinel");
        config.storage.db_path = sentinel_path.to_string_lossy().into_owned();
        let config_selection_error = config.recorder_backend_selection().unwrap_err();
        let direct_selection_error = crate::recorder_storage::select_recorder_backend(
            crate::recorder_storage::RecorderBackendKind::FrankenSqlite,
        )
        .unwrap_err();
        assert_eq!(config_selection_error, direct_selection_error);

        let validation_error = config.validate().unwrap_err();
        let crate::Error::Config(crate::error::ConfigError::RecorderBackendSelection(
            typed_validation_error,
        )) = &validation_error
        else {
            panic!("unexpected validation error: {validation_error}");
        };
        assert_eq!(*typed_validation_error, config_selection_error);
        let err = validation_error.to_string();
        assert!(
            err.contains(&config_selection_error.to_string()),
            "unexpected error: {err}"
        );
        assert!(err.contains("rusqlite"), "unexpected error: {err}");
        let after = std::fs::read(&sentinel_path).expect("read sentinel after validation");
        assert_eq!(after.as_slice(), sentinel);
    }

    #[cfg(feature = "frankensqlite-recorder")]
    #[test]
    fn storage_recorder_backend_toml_accepts_frankensqlite_when_wired() {
        let config = Config::from_toml_unvalidated(
            r#"
[storage]
recorder_backend = "frankensqlite"
"#,
        )
        .expect("frankensqlite backend parses");
        assert_eq!(
            config.storage.recorder_backend,
            crate::recorder_storage::RecorderBackendKind::FrankenSqlite
        );
        assert_eq!(
            config.recorder_backend_selection().expect("frankensqlite selected"),
            crate::recorder_storage::RecorderBackendSelection::FrankenSqlite
        );
        config.validate().expect("frankensqlite config validates");
    }

    #[test]
    fn storage_recorder_backend_toml_rejects_legacy_alias_at_parse_time() {
        let legacy = Config::from_toml_unvalidated(
            r#"
[storage]
recorder_backend = "franken_sqlite"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(
            legacy.contains("unknown variant"),
            "unexpected error: {legacy}"
        );
        assert!(
            legacy.contains("frankensqlite"),
            "unexpected error: {legacy}"
        );
    }

    #[test]
    fn storage_recorder_backend_selector_typo_fails_closed_instead_of_using_default() {
        let error = Config::from_toml_unvalidated(
            r#"
[storage]
recorder_backed = "rusqlite"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown field"), "unexpected error: {error}");
        assert!(
            error.contains("recorder_backed"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("recorder_backend"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn resolve_retention_days_matches_severity() {
        let config = StorageConfig::default();
        assert_eq!(
            config.resolve_retention_days("critical", "error.crash", false),
            90
        );
        assert_eq!(
            config.resolve_retention_days("warning", "usage.limit", true),
            30
        );
        assert_eq!(config.resolve_retention_days("info", "detection", false), 7);
    }

    #[test]
    fn resolve_retention_days_falls_back_to_global() {
        let config = StorageConfig {
            retention_tiers: vec![],
            retention_days: 60,
            ..StorageConfig::default()
        };
        assert_eq!(
            config.resolve_retention_days("critical", "error", false),
            60
        );
        assert_eq!(config.resolve_retention_days("info", "detection", true), 60);
    }

    #[test]
    fn resolve_retention_days_unknown_severity_falls_back() {
        let config = StorageConfig::default();
        // "debug" is not in any tier → global fallback
        assert_eq!(
            config.resolve_retention_days("debug", "something", false),
            config.retention_days
        );
    }

    #[test]
    fn retention_tier_event_type_prefix_match() {
        let config = StorageConfig {
            retention_tiers: vec![RetentionTier {
                name: "errors".to_string(),
                retention_days: 120,
                severities: vec![],
                event_types: vec!["error.".to_string()],
                handled: None,
            }],
            retention_days: 30,
            ..StorageConfig::default()
        };
        assert_eq!(
            config.resolve_retention_days("info", "error.crash", false),
            120
        );
        assert_eq!(
            config.resolve_retention_days("critical", "error.oom", true),
            120
        );
        assert_eq!(
            config.resolve_retention_days("info", "detection.pattern", false),
            30
        );
    }

    #[test]
    fn retention_tier_handled_filter() {
        let config = StorageConfig {
            retention_tiers: vec![
                RetentionTier {
                    name: "unhandled-critical".to_string(),
                    retention_days: 180,
                    severities: vec!["critical".to_string()],
                    event_types: vec![],
                    handled: Some(false),
                },
                RetentionTier {
                    name: "handled-critical".to_string(),
                    retention_days: 30,
                    severities: vec!["critical".to_string()],
                    event_types: vec![],
                    handled: Some(true),
                },
            ],
            retention_days: 14,
            ..StorageConfig::default()
        };
        assert_eq!(
            config.resolve_retention_days("critical", "error", false),
            180
        );
        assert_eq!(config.resolve_retention_days("critical", "error", true), 30);
        assert_eq!(
            config.resolve_retention_days("info", "detection", false),
            14
        );
    }

    #[test]
    fn retention_tier_first_match_wins() {
        let config = StorageConfig {
            retention_tiers: vec![
                RetentionTier {
                    name: "catch-all".to_string(),
                    retention_days: 1,
                    severities: vec![],
                    event_types: vec![],
                    handled: None,
                },
                RetentionTier {
                    name: "critical".to_string(),
                    retention_days: 365,
                    severities: vec!["critical".to_string()],
                    event_types: vec![],
                    handled: None,
                },
            ],
            retention_days: 30,
            ..StorageConfig::default()
        };
        // Catch-all tier matches everything first
        assert_eq!(config.resolve_retention_days("critical", "error", false), 1);
        assert_eq!(config.resolve_retention_days("info", "detection", false), 1);
    }

    #[test]
    fn retention_tier_severity_case_insensitive() {
        let config = StorageConfig {
            retention_tiers: vec![RetentionTier {
                name: "crit".to_string(),
                retention_days: 90,
                severities: vec!["Critical".to_string()],
                event_types: vec![],
                handled: None,
            }],
            retention_days: 7,
            ..StorageConfig::default()
        };
        assert_eq!(
            config.resolve_retention_days("critical", "error", false),
            90
        );
        assert_eq!(
            config.resolve_retention_days("CRITICAL", "error", false),
            90
        );
    }

    #[test]
    fn retention_tier_rejects_nul_bearing_severity_filters() {
        let config = StorageConfig {
            retention_tiers: vec![RetentionTier {
                name: "invalid-nul-severity".to_string(),
                retention_days: 7,
                severities: vec!["warning\0suffix".to_string()],
                event_types: Vec::new(),
                handled: None,
            }],
            ..StorageConfig::default()
        };

        let error = config
            .compile_retention_policy()
            .expect_err("SQLite NOCASE cannot represent NUL-bearing severity filters exactly");
        assert!(error.contains("severities[0] must not contain NUL"));
    }

    #[test]
    fn retention_tiers_toml_roundtrip() {
        let config = Config::default();
        let toml = config.to_toml().expect("serialize");
        let parsed = Config::from_toml(&toml).expect("parse");
        assert_eq!(
            config.storage.retention_tiers.len(),
            parsed.storage.retention_tiers.len()
        );
        for (a, b) in config
            .storage
            .retention_tiers
            .iter()
            .zip(parsed.storage.retention_tiers.iter())
        {
            assert_eq!(a.name, b.name);
            assert_eq!(a.retention_days, b.retention_days);
            assert_eq!(a.severities, b.severities);
        }
    }

    #[test]
    fn retention_tiers_hot_reload_detects_change() {
        let config_a = Config::default();
        let mut config_b = Config::default();
        config_b.storage.retention_tiers[0].retention_days = 999;

        let result = config_a.diff_for_hot_reload(&config_b);
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.name == "storage.retention_tiers")
        );
    }

    #[test]
    fn retention_tier_hot_reload_summary_is_bounded_and_never_reflects_content() {
        let secret_name = "operator-secret-tier-name";
        let secret_filter = "operator-secret-filter-prefix";
        let mut config_a = Config::default();
        config_a.storage.retention_tiers = Vec::new();
        let mut config_b = Config::default();
        config_b.storage.retention_tiers = vec![RetentionTier {
            name: secret_name.to_string(),
            retention_days: 7,
            severities: vec!["warning".to_string()],
            event_types: vec![secret_filter.to_string()],
            handled: Some(false),
        }];

        let result = config_a.diff_for_hot_reload(&config_b);
        let change = result
            .changes
            .iter()
            .find(|change| change.name == "storage.retention_tiers")
            .expect("retention tier change summary");
        assert_eq!(
            change.new_value,
            format!(
                "tiers=1, filters=2, bind_cost=3, utf8_bytes={}",
                secret_name.len() + "warning".len() + secret_filter.len()
            )
        );
        for summary in [&change.old_value, &change.new_value] {
            assert!(
                summary.len() <= 96,
                "summary must stay log-bounded: {summary}"
            );
            assert!(!summary.contains(secret_name));
            assert!(!summary.contains(secret_filter));
        }
    }

    #[test]
    fn retention_tiers_hot_reload_no_change() {
        let config = Config::default();
        let result = config.diff_for_hot_reload(&config);
        assert!(
            !result
                .changes
                .iter()
                .any(|c| c.name == "storage.retention_tiers")
        );
    }

    #[test]
    fn retention_tiers_empty_config_uses_global() {
        let toml_str = "
[storage]
retention_days = 45
retention_tiers = []
";
        let config = Config::from_toml(toml_str).expect("parse");
        assert!(config.storage.retention_tiers.is_empty());
        assert_eq!(
            config
                .storage
                .resolve_retention_days("critical", "error", false),
            45
        );
    }

    #[test]
    fn compiled_retention_predicate_joins_every_filter_combination_correctly() {
        for has_severity in [false, true] {
            for has_event_type in [false, true] {
                for has_handled in [false, true] {
                    let tier = RetentionTier {
                        name: "predicate-shape".to_string(),
                        retention_days: 7,
                        severities: if has_severity {
                            vec!["warn".to_string()]
                        } else {
                            Vec::new()
                        },
                        event_types: if has_event_type {
                            vec!["workflow.".to_string()]
                        } else {
                            Vec::new()
                        },
                        handled: has_handled.then_some(true),
                    };
                    let mut sql = String::new();
                    let mut binds = Vec::new();

                    append_compiled_retention_tier_predicate(&mut sql, &mut binds, &tier);

                    assert!(!sql.starts_with(" AND "), "invalid leading join: {sql}");
                    assert!(!sql.ends_with(" AND "), "invalid trailing join: {sql}");
                    assert_eq!(
                        binds.len(),
                        usize::from(u8::from(has_severity))
                            + 2 * usize::from(u8::from(has_event_type))
                    );
                    if !has_severity && !has_event_type && !has_handled {
                        assert_eq!(sql, "1=1");
                    }
                    if has_severity && has_event_type {
                        assert!(sql.contains(") AND ("), "missing filter join: {sql}");
                    }
                    if has_handled && (has_severity || has_event_type) {
                        assert!(
                            sql.contains(") AND handled_at IS NOT NULL"),
                            "missing handled join: {sql}"
                        );
                    } else if has_handled {
                        assert_eq!(sql, "handled_at IS NOT NULL");
                    }
                }
            }
        }
    }

    #[test]
    fn retention_policy_validation_accepts_exact_caps_and_rejects_cap_plus_one() {
        let tier =
            |name: String, severities: Vec<String>, event_types: Vec<String>| RetentionTier {
                name,
                retention_days: 7,
                severities,
                event_types,
                handled: None,
            };

        let mut exact_tiers = StorageConfig::default();
        exact_tiers.retention_tiers = (0..RETENTION_POLICY_MAX_TIERS)
            .map(|index| tier(format!("tier-{index}"), Vec::new(), Vec::new()))
            .collect();
        exact_tiers.validate().expect("exact tier cap is valid");
        exact_tiers
            .retention_tiers
            .push(tier("tier-overflow".to_string(), Vec::new(), Vec::new()));
        let tier_error = exact_tiers.validate().expect_err("tier cap + 1 must fail");
        assert!(tier_error.contains(&format!("{} tiers", RETENTION_POLICY_MAX_TIERS + 1)));
        assert!(tier_error.contains(&format!("maximum is {RETENTION_POLICY_MAX_TIERS}")));

        let exact_filters = (0..RETENTION_POLICY_MAX_FILTERS_PER_TIER)
            .map(|index| format!("severity-{index}"))
            .collect::<Vec<_>>();
        let mut filter_config = StorageConfig {
            retention_tiers: vec![tier("filter-cap".to_string(), exact_filters, Vec::new())],
            ..StorageConfig::default()
        };
        filter_config
            .validate()
            .expect("exact per-tier filter cap is valid");
        filter_config.retention_tiers[0]
            .severities
            .push("severity-overflow".to_string());
        let filter_error = filter_config
            .validate()
            .expect_err("filter cap + 1 must fail");
        assert!(filter_error.contains(&format!(
            "{} filters",
            RETENTION_POLICY_MAX_FILTERS_PER_TIER + 1
        )));

        let mut bind_tiers = Vec::new();
        let mut remaining = RETENTION_POLICY_MAX_SQL_BIND_COST;
        let mut tier_index = 0usize;
        while remaining > 0 {
            let filter_count = remaining.min(RETENTION_POLICY_MAX_FILTERS_PER_TIER);
            bind_tiers.push(tier(
                format!("bind-tier-{tier_index}"),
                (0..filter_count)
                    .map(|filter_index| format!("bind-{tier_index}-{filter_index}"))
                    .collect(),
                Vec::new(),
            ));
            remaining -= filter_count;
            tier_index += 1;
        }
        let mut bind_config = StorageConfig {
            retention_tiers: bind_tiers,
            ..StorageConfig::default()
        };
        let exact_bind_plan = bind_config
            .compile_retention_policy()
            .expect("exact aggregate bind cap is valid");
        assert_eq!(
            exact_bind_plan.stats().input_sql_bind_cost,
            RETENTION_POLICY_MAX_SQL_BIND_COST
        );
        bind_config.retention_tiers.push(tier(
            "bind-overflow".to_string(),
            vec!["one-more-bind".to_string()],
            Vec::new(),
        ));
        let bind_error = bind_config
            .validate()
            .expect_err("aggregate bind cap + 1 must fail");
        assert!(bind_error.contains(&format!(
            "{} filter SQL binds",
            RETENTION_POLICY_MAX_SQL_BIND_COST + 1
        )));

        let exact_byte_filter = "x".repeat(RETENTION_POLICY_MAX_UTF8_BYTES - 1);
        let mut byte_config = StorageConfig {
            retention_tiers: vec![tier("b".to_string(), vec![exact_byte_filter], Vec::new())],
            ..StorageConfig::default()
        };
        let exact_byte_plan = byte_config
            .compile_retention_policy()
            .expect("exact aggregate byte cap is valid");
        assert_eq!(
            exact_byte_plan.stats().input_utf8_bytes,
            RETENTION_POLICY_MAX_UTF8_BYTES
        );
        byte_config.retention_tiers[0].severities[0].push('x');
        let byte_error = byte_config
            .validate()
            .expect_err("aggregate byte cap + 1 must fail");
        assert!(byte_error.contains(&format!(
            "{} UTF-8 bytes",
            RETENTION_POLICY_MAX_UTF8_BYTES + 1
        )));
    }

    #[test]
    fn retention_policy_compilation_is_linear_canonical_and_reusable() {
        let config = StorageConfig {
            retention_tiers: vec![RetentionTier {
                name: "first operator display name".to_string(),
                retention_days: 42,
                severities: vec![
                    "Warning".to_string(),
                    "warning".to_string(),
                    "INFO".to_string(),
                    "info".to_string(),
                ],
                event_types: vec!["rate.".to_string(), "rate.".to_string()],
                handled: Some(false),
            }],
            ..StorageConfig::default()
        };
        let expected_input_bytes = config
            .retention_tiers
            .iter()
            .map(|tier| {
                tier.name.len()
                    + tier.severities.iter().map(String::len).sum::<usize>()
                    + tier.event_types.iter().map(String::len).sum::<usize>()
            })
            .sum();
        let plan = config
            .compile_retention_policy()
            .expect("compile canonical retention plan");
        assert_eq!(plan.tiers()[0].name, "first operator display name");
        assert_eq!(plan.tiers()[0].retention_days, 42);
        assert_eq!(plan.tiers()[0].severities, vec!["Warning", "INFO"]);
        assert_eq!(plan.tiers()[0].event_types, vec!["rate."]);
        assert_eq!(
            plan.stats(),
            RetentionPolicyCompileStats {
                tiers_visited: 1,
                filters_visited: 6,
                canonical_filters: 3,
                input_sql_bind_cost: 8,
                compiled_sql_bind_cost: 4,
                input_utf8_bytes: expected_input_bytes,
            }
        );
        assert!(
            plan.stats().compiled_sql_bind_cost + RETENTION_POLICY_MAX_FIXED_BINDS
                < SQLITE_PORTABLE_VARIABLE_LIMIT
        );

        assert_eq!(plan.sql_execution_count(), 0);
        plan.note_sql_execution();
        plan.note_sql_execution();
        assert_eq!(
            plan.sql_execution_count(),
            2,
            "one immutable compilation must be reusable across repeated cleanup SQL executions"
        );
    }

    #[test]
    fn empty_retention_policy_uses_a_valid_literal_fallback_classifier() {
        let plan = compile_retention_policy_tiers(&[]).expect("compile empty retention policy");

        assert_eq!(plan.fallback_branch_index(), 0);
        assert!(plan.bind_values().is_empty());
        for sql in [
            plan.count_sql(),
            plan.candidate_sql(),
            plan.all_branch_count_sql(),
            plan.all_branch_candidate_sql(),
        ] {
            assert!(sql.contains("(0)"), "missing literal classifier: {sql}");
            assert!(!sql.contains("CASE ELSE"), "invalid empty CASE: {sql}");
        }
    }

    // =========================================================================
    // expand_tilde Tests
    // =========================================================================

    #[test]
    fn expand_tilde_bare_tilde() {
        let result = expand_tilde("~");
        let home = dirs::home_dir();
        if let Some(home) = home {
            assert_eq!(result, home);
        }
    }

    #[test]
    fn expand_tilde_tilde_slash_path() {
        let result = expand_tilde("~/Documents/file.txt");
        if let Some(home) = dirs::home_dir() {
            assert_eq!(result, home.join("Documents/file.txt"));
        }
    }

    #[test]
    fn expand_tilde_absolute_path_unchanged() {
        let result = expand_tilde("/usr/bin/test");
        assert_eq!(result, PathBuf::from("/usr/bin/test"));
    }

    #[test]
    fn expand_tilde_relative_path_unchanged() {
        let result = expand_tilde("relative/path");
        assert_eq!(result, PathBuf::from("relative/path"));
    }

    #[test]
    fn expand_tilde_tilde_no_slash_unchanged() {
        let result = expand_tilde("~user/path");
        assert_eq!(result, PathBuf::from("~user/path"));
    }

    #[test]
    fn expand_tilde_empty_string() {
        let result = expand_tilde("");
        assert_eq!(result, PathBuf::from(""));
    }

    // =========================================================================
    // bind_addr_is_loopback Tests
    // =========================================================================

    #[test]
    fn bind_addr_is_loopback_ipv4_loopback() {
        assert!(bind_addr_is_loopback("127.0.0.1:8080").unwrap());
    }

    #[test]
    fn bind_addr_is_loopback_ipv6_loopback() {
        assert!(bind_addr_is_loopback("[::1]:8080").unwrap());
    }

    #[test]
    fn bind_addr_is_loopback_non_loopback() {
        assert!(!bind_addr_is_loopback("0.0.0.0:8080").unwrap());
    }

    #[test]
    fn bind_addr_is_loopback_localhost() {
        assert!(bind_addr_is_loopback("localhost:8080").unwrap());
    }

    #[test]
    fn bind_addr_is_loopback_invalid() {
        assert!(bind_addr_is_loopback("not-a-valid-addr").is_err());
    }

    #[test]
    fn bind_addr_is_loopback_localhost_invalid_port() {
        assert!(bind_addr_is_loopback("localhost:notaport").is_err());
    }

    // =========================================================================
    // parse_env_bool Tests
    // =========================================================================

    #[test]
    fn parse_env_bool_truthy_values() {
        assert!(parse_env_bool("1").unwrap());
        assert!(parse_env_bool("true").unwrap());
        assert!(parse_env_bool("yes").unwrap());
        assert!(parse_env_bool("on").unwrap());
        assert!(parse_env_bool("TRUE").unwrap());
        assert!(parse_env_bool("Yes").unwrap());
        assert!(parse_env_bool("ON").unwrap());
    }

    #[test]
    fn parse_env_bool_falsy_values() {
        assert!(!parse_env_bool("0").unwrap());
        assert!(!parse_env_bool("false").unwrap());
        assert!(!parse_env_bool("no").unwrap());
        assert!(!parse_env_bool("off").unwrap());
        assert!(!parse_env_bool("FALSE").unwrap());
        assert!(!parse_env_bool("No").unwrap());
    }

    #[test]
    fn parse_env_bool_whitespace_trimmed() {
        assert!(parse_env_bool("  true  ").unwrap());
        assert!(!parse_env_bool(" false ").unwrap());
    }

    #[test]
    fn parse_env_bool_invalid() {
        assert!(parse_env_bool("maybe").is_err());
        assert!(parse_env_bool("").is_err());
        assert!(parse_env_bool("2").is_err());
    }

    // =========================================================================
    // LogFormat Tests
    // =========================================================================

    #[test]
    fn log_format_display() {
        assert_eq!(LogFormat::Pretty.to_string(), "pretty");
        assert_eq!(LogFormat::Json.to_string(), "json");
    }

    #[test]
    fn log_format_from_str_valid() {
        assert_eq!("pretty".parse::<LogFormat>().unwrap(), LogFormat::Pretty);
        assert_eq!("json".parse::<LogFormat>().unwrap(), LogFormat::Json);
        assert_eq!("PRETTY".parse::<LogFormat>().unwrap(), LogFormat::Pretty);
        assert_eq!("JSON".parse::<LogFormat>().unwrap(), LogFormat::Json);
    }

    #[test]
    fn log_format_from_str_invalid_batch2() {
        assert!("xml".parse::<LogFormat>().is_err());
        assert!("".parse::<LogFormat>().is_err());
    }

    #[test]
    fn log_format_default_is_pretty_batch2() {
        assert_eq!(LogFormat::default(), LogFormat::Pretty);
    }

    #[test]
    fn log_format_serde_roundtrip() {
        let json = serde_json::to_string(&LogFormat::Json).unwrap();
        let parsed: LogFormat = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, LogFormat::Json);
    }

    #[test]
    fn log_format_traits() {
        let a = LogFormat::Pretty;
        let b = a;
        let c = a;
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_ne!(LogFormat::Pretty, LogFormat::Json);
        let dbg = format!("{:?}", LogFormat::Pretty);
        assert!(dbg.contains("Pretty"));
    }

    // =========================================================================
    // validate_compaction_prompt_template Tests
    // =========================================================================

    #[test]
    fn validate_compaction_prompt_valid() {
        let template = "Hello {{agent_type}}, pane {{pane_id}} at {{pane_cwd}}";
        assert!(validate_compaction_prompt_template(template).is_ok());
    }

    #[test]
    fn validate_compaction_prompt_all_tokens() {
        let template = "{{agent_type}} {{pane_id}} {{pane_domain}} {{pane_title}} {{pane_cwd}}";
        assert!(validate_compaction_prompt_template(template).is_ok());
    }

    #[test]
    fn validate_compaction_prompt_no_tokens() {
        assert!(validate_compaction_prompt_template("plain string").is_ok());
    }

    #[test]
    fn validate_compaction_prompt_unknown_token() {
        let err = validate_compaction_prompt_template("{{unknown_token}}").unwrap_err();
        assert!(err.contains("unknown_token"));
    }

    #[test]
    fn validate_compaction_prompt_unterminated() {
        let err = validate_compaction_prompt_template("{{agent_type").unwrap_err();
        assert!(err.contains("Unterminated"));
    }

    #[test]
    fn validate_compaction_prompt_empty_placeholder() {
        let err = validate_compaction_prompt_template("{{}}").unwrap_err();
        assert!(err.contains("Empty"));
    }

    // =========================================================================
    // extract_prompt_placeholders Tests
    // =========================================================================

    #[test]
    fn extract_prompt_placeholders_multiple() {
        let result = extract_prompt_placeholders("{{agent_type}} and {{pane_id}}").unwrap();
        assert_eq!(result, vec!["agent_type", "pane_id"]);
    }

    #[test]
    fn extract_prompt_placeholders_none() {
        let result = extract_prompt_placeholders("no placeholders").unwrap();
        assert_eq!(result, [] as [std::string::String; 0]);
    }

    #[test]
    fn extract_prompt_placeholders_whitespace_trimmed() {
        let result = extract_prompt_placeholders("{{ agent_type }}").unwrap();
        assert_eq!(result, vec!["agent_type"]);
    }

    // =========================================================================
    // is_valid_agent_key Tests
    // =========================================================================

    #[test]
    fn is_valid_agent_key_valid() {
        assert!(is_valid_agent_key("codex"));
        assert!(is_valid_agent_key("claude_code"));
        assert!(is_valid_agent_key("gemini"));
        assert!(is_valid_agent_key("unknown"));
    }

    #[test]
    fn is_valid_agent_key_invalid() {
        assert!(!is_valid_agent_key("wezterm"));
        assert!(!is_valid_agent_key("gpt4"));
        assert!(!is_valid_agent_key(""));
        assert!(!is_valid_agent_key("CODEX"));
    }

    // =========================================================================
    // Sub-config Default Tests
    // =========================================================================

    #[test]
    fn ingest_config_defaults() {
        let config = IngestConfig::default();
        assert_eq!(config.poll_interval_ms, 200);
        assert_eq!(config.min_poll_interval_ms, 50);
        assert_eq!(config.max_concurrent_captures, 10);
        assert_eq!(config.backpressure_threshold, 1000);
        assert!(config.gap_detection);
        assert_eq!(config.gap_detection_threshold_percent, 50);
        assert_eq!(config.max_segment_bytes, 65536);
    }

    #[test]
    fn storage_config_defaults() {
        let config = StorageConfig::default();
        assert!(config.retention_days > 0);
        assert!(config.checkpoint_interval_secs > 0);
        // br-ft-z4u60 substrate: per-pane mmap scrollback cap
        // defaults to 50 MB per the bead's spec.
        assert_eq!(config.scrollback_mmap_cap_mb, 50);
    }

    #[test]
    fn storage_config_scrollback_mmap_cap_mb_round_trips_via_toml() {
        // br-ft-z4u60: the wired-pass mmap writer reads this field
        // from `frankenterm.toml [storage]`. Confirm both the
        // default-when-absent path and the explicit-override path
        // serialize / deserialize cleanly.
        let default_cfg: StorageConfig = toml::from_str("").unwrap();
        assert_eq!(default_cfg.scrollback_mmap_cap_mb, 50);

        let custom_cfg: StorageConfig = toml::from_str("scrollback_mmap_cap_mb = 200\n").unwrap();
        assert_eq!(custom_cfg.scrollback_mmap_cap_mb, 200);

        let zero_cfg: StorageConfig = toml::from_str("scrollback_mmap_cap_mb = 0\n").unwrap();
        // 0 explicitly disables per-pane scrollback ring persistence.
        assert_eq!(zero_cfg.scrollback_mmap_cap_mb, 0);

        let default_policy = default_cfg.effective_scrollback_mmap_policy();
        assert_eq!(default_policy.state, ScrollbackMmapPolicyState::Active);
        assert_eq!(default_policy.effective_cap_bytes, Some(50 * 1024 * 1024));
        assert!(default_policy.reason.is_none());

        let custom_policy = custom_cfg.effective_scrollback_mmap_policy();
        assert_eq!(custom_policy.state, ScrollbackMmapPolicyState::Active);
        assert_eq!(custom_policy.effective_cap_bytes, Some(200 * 1024 * 1024));

        let zero_policy = zero_cfg.effective_scrollback_mmap_policy();
        assert_eq!(zero_policy.state, ScrollbackMmapPolicyState::Disabled);
        assert_eq!(zero_policy.effective_cap_bytes, None);
        assert!(zero_policy.reason.is_some());

        let oversized_cfg: StorageConfig =
            toml::from_str("scrollback_mmap_cap_mb = 2048\n").unwrap();
        let oversized_policy = oversized_cfg.effective_scrollback_mmap_policy();
        assert_eq!(
            oversized_policy.state,
            ScrollbackMmapPolicyState::Unavailable
        );
        assert_eq!(oversized_policy.effective_cap_bytes, None);
        assert!(oversized_policy.reason.is_some());

        let mut base = Config::default();
        let mut updated = base.clone();
        updated.storage.scrollback_mmap_cap_mb = 16;
        let diff = base.diff_for_hot_reload(&updated);
        assert!(!diff.allowed);
        assert!(
            diff.forbidden
                .iter()
                .any(|c| c.name == "storage.scrollback_mmap_cap_mb"),
            "expected scrollback_mmap_cap_mb change to require restart, got {:?}",
            diff.forbidden
        );
        base.storage.scrollback_mmap_cap_mb = 16;
        assert!(base.diff_for_hot_reload(&updated).allowed);
    }

    #[test]
    fn storage_config_cold_erasure_rs_is_default_off_and_opt_in() {
        let default_cfg: StorageConfig = toml::from_str("").unwrap();
        assert_eq!(default_cfg.cold.erasure, StorageColdErasureMode::Off);

        let custom_cfg: StorageConfig = toml::from_str("[cold]\nerasure = \"rs\"\n").unwrap();
        assert_eq!(custom_cfg.cold.erasure, StorageColdErasureMode::Rs);

        let full_cfg: Config = toml::from_str("[storage.cold]\nerasure = \"rs\"\n").unwrap();
        assert_eq!(full_cfg.storage.cold.erasure, StorageColdErasureMode::Rs);
    }

    #[test]
    fn gc_config_defaults() {
        let config = crate::gc::CacheGcSettings::default();
        assert!(config.enabled);
        assert_eq!(config.interval_seconds, 3600);
        assert!((config.vacuum_threshold - 0.20).abs() < f64::EPSILON);
        assert!(config.log_report);
    }

    #[test]
    fn backup_config_defaults() {
        let config = BackupConfig::default();
        assert!(!config.scheduled.enabled);
        assert_ne!(config.scheduled.schedule, "");
    }

    #[test]
    fn search_config_defaults() {
        let config = SearchConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.mode, ConfiguredSearchMode::Lexical);
        assert_eq!(config.rrf_k, 60);
        assert!((config.quality_weight - 0.7).abs() < 0.001);
        assert_eq!(config.quality_timeout_ms, 200);
        assert!(!config.fast_only);
        assert_eq!(config.fusion_backend, "frankensearch");
        assert_eq!(config.indexing.index_dir, "~/.ft/search_index");
        assert_eq!(config.indexing.max_index_mb, 500);
        assert_eq!(config.indexing.ttl_days, 30);
    }

    #[test]
    fn search_indexing_config_defaults() {
        let config = SearchIndexingConfig::default();
        assert_eq!(config.index_dir, "~/.ft/search_index");
        assert_eq!(config.max_index_mb, 500);
        assert_eq!(config.ttl_days, 30);
        assert_eq!(config.flush_interval_secs, 5);
        assert_eq!(config.flush_docs_threshold, 50);
        assert_eq!(config.max_docs_per_second, 100);
    }

    #[test]
    fn search_daemon_config_defaults() {
        let config = SearchDaemonConfig::default();
        assert!(!config.enabled);
        assert!(config.auto_spawn);
        assert_eq!(config.worker_scan_interval_secs, 30);
        assert_eq!(config.worker_batch_size, 64);
    }

    #[test]
    fn general_config_defaults() {
        let config = GeneralConfig::default();
        assert_eq!(config.log_level, "info");
        assert_eq!(config.log_format, LogFormat::Pretty);
        assert!(config.log_file.is_none());
        assert!(config.workspace.is_none());
    }

    // =========================================================================
    // resolve_path Tests
    // =========================================================================

    /// `unix_path` as an absolute path on this platform: unchanged on Unix,
    /// and on drive C: on Windows, where a path starting with `/` is
    /// root-relative rather than absolute.
    fn platform_absolute(unix_path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{}", unix_path.replace('/', "\\")))
        } else {
            PathBuf::from(unix_path)
        }
    }

    #[test]
    fn resolve_path_absolute() {
        let path = platform_absolute("/usr/bin/test");
        assert_eq!(resolve_path(&path).unwrap(), path);
    }

    #[test]
    fn resolve_path_tilde_expansion() {
        if dirs::home_dir().is_some() {
            let result = resolve_path(Path::new("~/test")).unwrap();
            assert!(result.is_absolute());
            assert!(result.to_string_lossy().contains("test"));
        }
    }

    #[test]
    fn resolve_path_relative_becomes_absolute() {
        let result = resolve_path(Path::new("relative/path")).unwrap();
        assert!(result.is_absolute());
    }

    #[test]
    fn default_config_dir_always_targets_ft_without_literal_tilde() {
        let path = default_config_dir();
        assert!(path.ends_with("ft"));
        assert!(!path.to_string_lossy().contains('~'));
    }

    #[test]
    fn relative_fallback_config_dir_is_safe_literal_path() {
        assert_eq!(
            relative_fallback_config_dir(),
            PathBuf::from(".config").join("ft")
        );
    }

    // =========================================================================
    // resolve_workspace_root_with_env Tests
    // =========================================================================

    #[test]
    fn resolve_workspace_root_with_explicit_path() {
        let root = platform_absolute("/tmp/test-workspace");
        let result = resolve_workspace_root_with_env(Some(&root), None, None).unwrap();
        assert_eq!(result, root);
    }

    #[test]
    fn resolve_workspace_root_with_env_path() {
        let root = platform_absolute("/tmp/env-workspace");
        let result = resolve_workspace_root_with_env(None, root.to_str(), None).unwrap();
        assert_eq!(result, root);
    }

    #[test]
    fn resolve_workspace_root_explicit_overrides_env() {
        let explicit = platform_absolute("/tmp/explicit");
        let env = platform_absolute("/tmp/env");
        let result = resolve_workspace_root_with_env(Some(&explicit), env.to_str(), None).unwrap();
        assert_eq!(result, explicit);
    }

    #[test]
    fn resolve_workspace_root_fallback_to_cwd() {
        let result = resolve_workspace_root_with_env(None, None, None).unwrap();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(result, cwd);
    }

    // =========================================================================
    // Misc Helper Tests
    // =========================================================================

    #[test]
    fn path_to_string_works() {
        assert_eq!(path_to_string(Path::new("/foo/bar")), "/foo/bar");
        assert_eq!(path_to_string(Path::new("")), "");
    }

    #[test]
    fn default_data_dir_is_non_empty() {
        let dir = default_data_dir();
        assert_ne!(dir, "");
        #[cfg(target_os = "macos")]
        assert!(dir.contains("Library"));
        #[cfg(windows)]
        assert!(Path::new(&dir).ends_with("ft"), "{dir}");
        #[cfg(not(any(target_os = "macos", windows)))]
        assert!(dir.contains(".local/share"));
    }

    #[test]
    fn ensure_dir_creates_missing_directory() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("new_dir");
        assert!(!target.exists());
        ensure_dir(&target).unwrap();
        assert!(target.exists());
        assert!(target.is_dir());
        #[cfg(unix)]
        {
            let perms = std::fs::metadata(&target).unwrap().permissions();
            assert_eq!(perms.mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn ensure_dir_existing_directory_is_noop() {
        let temp = tempfile::tempdir().unwrap();
        ensure_dir(temp.path()).unwrap();
        assert!(temp.path().exists());
    }

    // =========================================================================
    // Additional Coverage Tests
    // =========================================================================

    #[test]
    fn ipc_scope_allows_hierarchy() {
        // All scope allows everything
        assert!(IpcScope::All.allows(IpcScope::Read));
        assert!(IpcScope::All.allows(IpcScope::Write));
        assert!(IpcScope::All.allows(IpcScope::All));

        // Write scope allows Write and Read
        assert!(IpcScope::Write.allows(IpcScope::Read));
        assert!(IpcScope::Write.allows(IpcScope::Write));
        assert!(!IpcScope::Write.allows(IpcScope::All));

        // Read scope allows only Read
        assert!(IpcScope::Read.allows(IpcScope::Read));
        assert!(!IpcScope::Read.allows(IpcScope::Write));
        assert!(!IpcScope::Read.allows(IpcScope::All));
    }

    // ----------------------------------------------------------------
    // br-ft-td8c0 [HIGH SECURITY] regression tests for IpcConfig validation
    // ----------------------------------------------------------------

    fn ipc_config_with(
        permissions: u32,
        socket_path: &str,
        tokens: Vec<IpcAuthToken>,
    ) -> IpcConfig {
        IpcConfig {
            enabled: true,
            socket_path: socket_path.to_string(),
            permissions,
            tokens,
        }
    }

    fn ipc_token(value: &str) -> IpcAuthToken {
        IpcAuthToken {
            token: value.to_string(),
            scopes: vec![IpcScope::All],
            expires_at_ms: None,
            visibility_scope: None,
        }
    }

    #[test]
    fn ipc_config_duplicate_token_errors_do_not_disclose_shared_secrets() {
        // Arbitrary shared secrets need not match any secret-scanning pattern.
        let secret = "opaque-ipc-auth-canary\nforged-diagnostic";
        let ipc = ipc_config_with(
            0o600,
            "ipc.sock",
            vec![ipc_token(secret), ipc_token(secret)],
        );
        let error = ipc.validate().expect_err("duplicate token must reject");
        assert_eq!(error, "ipc.tokens contains duplicate token values");

        let config = Config {
            ipc,
            ..Config::default()
        };
        let error = config.validate().expect_err("duplicate token must reject");
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(rendered.contains("ipc.tokens contains duplicate token values"));
            assert!(!rendered.contains("opaque-ipc-auth-canary"));
            assert!(!rendered.contains("forged-diagnostic"));
        }
    }

    #[test]
    fn ipc_token_debug_redacts_shared_secret_in_nested_config() {
        let secret = "opaque-ipc-debug-canary";
        let token = IpcAuthToken {
            token: secret.to_string(),
            scopes: vec![IpcScope::Read],
            expires_at_ms: Some(1234),
            visibility_scope: None,
        };
        let rendered = format!("{token:?}");
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("Read"));
        assert!(rendered.contains("1234"));
        assert!(!rendered.contains(secret));

        let config = Config {
            ipc: ipc_config_with(0o600, "ipc.sock", vec![token.clone()]),
            ..Config::default()
        };
        for rendered in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(rendered.contains("[REDACTED]"));
            assert!(!rendered.contains(secret));
        }
        // Configuration serialization must still preserve credentials for
        // round trips; only diagnostic rendering is redacted.
        let serialized = serde_json::to_string(&token).expect("serialize IPC token");
        let restored: IpcAuthToken = serde_json::from_str(&serialized).expect("parse IPC token");
        assert_eq!(restored, token);
        config.validate().expect("a unique token remains valid");
    }

    #[test]
    fn ipc_config_default_0600_workspace_socket_validates() {
        // The shipping default — owner-only mode + relative path
        // under workspace `.ft` + no tokens — must remain
        // accepted. No regression for the safe default.
        let cfg = IpcConfig::default();
        assert_eq!(cfg.permissions, 0o600);
        assert!(!cfg.permits_non_owner_access());
        assert!(!cfg.socket_path_is_absolute());
        assert!(!cfg.socket_path_traverses());
        cfg.validate().expect("default IpcConfig must validate");
    }

    #[test]
    fn ipc_config_0666_with_no_tokens_rejected() {
        // The bead's marquee scenario: world-writable socket
        // with empty tokens lets every local user invoke the
        // write-capable RPC.
        let cfg = ipc_config_with(0o666, "ipc.sock", Vec::new());
        let err = cfg
            .validate()
            .expect_err("0o666 + empty tokens must reject");
        assert!(
            err.contains("ipc.permissions") && err.contains("auth token"),
            "diagnostic must name permissions + auth token requirement: {err}"
        );
    }

    #[test]
    fn ipc_config_0666_with_tokens_validates() {
        // Operators who genuinely need a wide-permission socket
        // can declare tokens; auth gates the surface.
        let cfg = ipc_config_with(0o666, "ipc.sock", vec![ipc_token("secret-1")]);
        cfg.validate().expect("0o666 + tokens must validate");
    }

    #[test]
    fn ipc_config_0644_with_no_tokens_rejected() {
        // group-readable / world-readable still permits non-owner
        // access (read scope), so still requires tokens.
        let cfg = ipc_config_with(0o644, "ipc.sock", Vec::new());
        cfg.validate()
            .expect_err("0o644 + empty tokens must reject");
    }

    #[test]
    fn ipc_config_0700_with_no_tokens_validates() {
        // Owner-only with execute bits — still owner-scoped, no
        // non-owner access mask bits set. Must validate.
        let cfg = ipc_config_with(0o700, "ipc.sock", Vec::new());
        cfg.validate().expect("0o700 (owner-only) must validate");
    }

    #[test]
    fn ipc_config_absolute_path_with_no_tokens_rejected() {
        // /tmp/ft.sock without auth — exposes RPC to every local
        // user. The bead's named example.
        let cfg = ipc_config_with(0o600, "/tmp/ft.sock", Vec::new());
        let err = cfg
            .validate()
            .expect_err("absolute path + empty tokens must reject");
        assert!(
            err.contains("absolute") && err.contains("auth token"),
            "diagnostic must name absolute + auth token requirement: {err}"
        );
    }

    #[test]
    fn ipc_config_absolute_path_with_tokens_validates() {
        // Operators who need a shared socket can declare tokens.
        let cfg = ipc_config_with(0o600, "/tmp/ft.sock", vec![ipc_token("shared-key")]);
        cfg.validate()
            .expect("absolute path + tokens must validate");
    }

    #[test]
    fn ipc_config_path_traversal_rejected_unconditionally() {
        // Even with tokens, `..` traversal is rejected — there's
        // no legitimate workspace-local path that needs to climb
        // out of `.ft`. Defends against operator-supplied
        // confused configs.
        let cfg = ipc_config_with(0o600, "../escape.sock", vec![ipc_token("k")]);
        let err = cfg
            .validate()
            .expect_err("path traversal must reject regardless of tokens");
        assert!(
            err.contains("traversal") || err.contains(".."),
            "diagnostic must name traversal: {err}"
        );
    }

    #[test]
    fn ipc_config_disabled_skips_validation_gates() {
        // Disabled IPC short-circuits validate() — so a disabled
        // config that would otherwise fail (0o666 + no tokens)
        // still passes. Matches the existing `if !enabled
        // return Ok` contract.
        let cfg = IpcConfig {
            enabled: false,
            socket_path: "/tmp/ft.sock".to_string(),
            permissions: 0o666,
            tokens: Vec::new(),
        };
        cfg.validate()
            .expect("disabled IpcConfig must skip validation gates");
    }

    #[test]
    fn ipc_config_predicates_match_their_conditions() {
        // Locking the helper predicates so a future refactor
        // cannot silently widen them past their intended
        // narrow shape.
        assert!(!IpcConfig::default().permits_non_owner_access());
        assert!(ipc_config_with(0o666, "x", vec![]).permits_non_owner_access());
        assert!(ipc_config_with(0o604, "x", vec![]).permits_non_owner_access());
        assert!(!ipc_config_with(0o700, "x", vec![]).permits_non_owner_access());

        assert!(ipc_config_with(0o600, "/tmp/x.sock", vec![]).socket_path_is_absolute());
        assert!(!ipc_config_with(0o600, "ipc.sock", vec![]).socket_path_is_absolute());

        assert!(ipc_config_with(0o600, "../x", vec![]).socket_path_traverses());
        assert!(ipc_config_with(0o600, "a/../x", vec![]).socket_path_traverses());
        assert!(!ipc_config_with(0o600, "ipc.sock", vec![]).socket_path_traverses());
        assert!(!ipc_config_with(0o600, "sub/dir/ipc.sock", vec![]).socket_path_traverses());
    }

    #[test]
    fn policy_rule_match_specificity_scoring() {
        // Empty match has zero specificity
        let empty = PolicyRuleMatch::default();
        assert_eq!(empty.specificity(), 0);
        assert!(empty.is_catch_all());

        // Single action criterion adds 1
        let with_actions = PolicyRuleMatch {
            actions: vec!["send_text".to_string()],
            ..Default::default()
        };
        assert_eq!(with_actions.specificity(), 1);
        assert!(!with_actions.is_catch_all());

        // Pane IDs add 2 (very specific)
        let with_pane_ids = PolicyRuleMatch {
            pane_ids: vec![42],
            ..Default::default()
        };
        assert_eq!(with_pane_ids.specificity(), 2);

        // Command patterns add 2 (very specific)
        let with_commands = PolicyRuleMatch {
            command_patterns: vec!["rm -rf.*".to_string()],
            ..Default::default()
        };
        assert_eq!(with_commands.specificity(), 2);

        // Multiple criteria accumulate
        let multi = PolicyRuleMatch {
            actions: vec!["send_text".to_string()],   // +1
            actors: vec!["robot".to_string()],        // +1
            surfaces: vec!["connector".to_string()],  // +1
            pane_ids: vec![1],                        // +2
            pane_titles: vec!["bash".to_string()],    // +1
            pane_cwds: vec!["/tmp".to_string()],      // +1
            pane_domains: vec!["local".to_string()],  // +1
            command_patterns: vec!["ls".to_string()], // +2
            agent_types: vec!["codex".to_string()],   // +1
        };
        assert_eq!(multi.specificity(), 11);
        assert!(!multi.is_catch_all());
    }

    #[test]
    fn policy_rule_decision_priority_and_as_str() {
        // Deny has highest priority (lowest number)
        assert_eq!(PolicyRuleDecision::Deny.priority(), 0);
        assert_eq!(PolicyRuleDecision::RequireApproval.priority(), 1);
        assert_eq!(PolicyRuleDecision::Allow.priority(), 2);

        // Deny beats RequireApproval beats Allow
        assert!(
            PolicyRuleDecision::Deny.priority() < PolicyRuleDecision::RequireApproval.priority()
        );
        assert!(
            PolicyRuleDecision::RequireApproval.priority() < PolicyRuleDecision::Allow.priority()
        );

        // as_str returns serde-compatible names
        assert_eq!(PolicyRuleDecision::Allow.as_str(), "allow");
        assert_eq!(PolicyRuleDecision::Deny.as_str(), "deny");
        assert_eq!(
            PolicyRuleDecision::RequireApproval.as_str(),
            "require_approval"
        );
    }

    #[test]
    fn distributed_auth_mode_requires_token_and_mtls() {
        // Token mode requires token but not mTLS
        assert!(DistributedAuthMode::Token.requires_token());
        assert!(!DistributedAuthMode::Token.requires_mtls());

        // Mtls mode requires mTLS but not token
        assert!(!DistributedAuthMode::Mtls.requires_token());
        assert!(DistributedAuthMode::Mtls.requires_mtls());

        // TokenAndMtls requires both
        assert!(DistributedAuthMode::TokenAndMtls.requires_token());
        assert!(DistributedAuthMode::TokenAndMtls.requires_mtls());

        // Default is Token
        assert_eq!(DistributedAuthMode::default(), DistributedAuthMode::Token);
    }

    #[test]
    fn pane_priority_for_pane_returns_matching_rule_or_default() {
        let config = PanePriorityConfig {
            default_priority: 100,
            rules: vec![
                PanePriorityRule {
                    matcher: PaneFilterRule::new("codex_pane").with_title("codex"),
                    priority: 10,
                },
                PanePriorityRule {
                    matcher: PaneFilterRule::new("ssh_pane").with_domain("SSH:*"),
                    priority: 50,
                },
            ],
        };

        // First matching rule wins
        assert_eq!(
            config.priority_for_pane("local", "codex agent", "/home"),
            10
        );
        assert_eq!(config.priority_for_pane("SSH:remote", "bash", "/home"), 50);

        // No match -> default
        assert_eq!(config.priority_for_pane("local", "bash", "/home"), 100);
    }

    #[test]
    fn sync_direction_serde_roundtrip_batch2() {
        // Default is Push
        assert_eq!(SyncDirection::default(), SyncDirection::Push);

        // JSON roundtrip
        let push_json = serde_json::to_string(&SyncDirection::Push).unwrap();
        let pull_json = serde_json::to_string(&SyncDirection::Pull).unwrap();
        assert_eq!(push_json, "\"push\"");
        assert_eq!(pull_json, "\"pull\"");
        let push_parsed: SyncDirection = serde_json::from_str(&push_json).unwrap();
        let pull_parsed: SyncDirection = serde_json::from_str(&pull_json).unwrap();
        assert_eq!(push_parsed, SyncDirection::Push);
        assert_eq!(pull_parsed, SyncDirection::Pull);
    }

    #[test]
    fn snapshot_scheduling_mode_defaults_and_serde() {
        // Default is Intelligent
        assert_eq!(
            SnapshotSchedulingMode::default(),
            SnapshotSchedulingMode::Intelligent
        );

        // TOML roundtrip
        let toml_str = r#"
[snapshots.scheduling]
mode = "periodic"
"#;
        let config = Config::from_toml(toml_str).expect("parse");
        assert_eq!(
            config.snapshots.scheduling.mode,
            SnapshotSchedulingMode::Periodic
        );

        // Default scheduling values
        let sched = SnapshotSchedulingConfig::default();
        assert!((sched.snapshot_threshold - 5.0).abs() < 0.001);
        assert!((sched.hazard_trigger_value - 10.0).abs() < 0.001);
        assert_eq!(sched.periodic_fallback_minutes, 30);
    }

    #[test]
    fn vendored_compression_mode_default_and_serde() {
        // Default is Auto
        assert_eq!(
            VendoredCompressionMode::default(),
            VendoredCompressionMode::Auto
        );

        // JSON roundtrip for all variants
        for mode in [
            VendoredCompressionMode::Auto,
            VendoredCompressionMode::Always,
            VendoredCompressionMode::Never,
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            let parsed: VendoredCompressionMode = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, mode);
        }

        // Verify serde rename_all = lowercase
        let auto_json = serde_json::to_string(&VendoredCompressionMode::Auto).unwrap();
        assert_eq!(auto_json, "\"auto\"");
        let always_json = serde_json::to_string(&VendoredCompressionMode::Always).unwrap();
        assert_eq!(always_json, "\"always\"");
        let never_json = serde_json::to_string(&VendoredCompressionMode::Never).unwrap();
        assert_eq!(never_json, "\"never\"");
    }

    // Batch: DarkBadger wa-1u90p.7.1

    #[test]
    fn log_format_debug_clone_copy_eq() {
        let a = LogFormat::Pretty;
        let b = a; // Copy
        assert_eq!(a, b);
        let c = a;
        assert_eq!(a, c);
        assert_ne!(LogFormat::Pretty, LogFormat::Json);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn log_format_default_is_pretty_v2() {
        assert_eq!(LogFormat::default(), LogFormat::Pretty);
    }

    #[test]
    fn log_format_display_all() {
        assert_eq!(format!("{}", LogFormat::Pretty), "pretty");
        assert_eq!(format!("{}", LogFormat::Json), "json");
    }

    #[test]
    fn log_format_from_str_roundtrip() {
        for variant in [LogFormat::Pretty, LogFormat::Json] {
            let s = format!("{}", variant);
            let parsed: LogFormat = s.parse().unwrap();
            assert_eq!(parsed, variant);
        }
    }

    #[test]
    fn log_format_from_str_case_insensitive() {
        let p: LogFormat = "PRETTY".parse().unwrap();
        assert_eq!(p, LogFormat::Pretty);
        let j: LogFormat = "Json".parse().unwrap();
        assert_eq!(j, LogFormat::Json);
    }

    #[test]
    fn log_format_from_str_invalid_v2() {
        let err = "xml".parse::<LogFormat>();
        assert!(err.is_err());
    }

    #[test]
    fn log_format_serde_rename_lowercase() {
        let json = serde_json::to_string(&LogFormat::Pretty).unwrap();
        assert_eq!(json, "\"pretty\"");
        let json = serde_json::to_string(&LogFormat::Json).unwrap();
        assert_eq!(json, "\"json\"");
    }

    #[test]
    fn sync_direction_debug_clone_copy_eq() {
        let a = SyncDirection::Push;
        let b = a; // Copy
        assert_eq!(a, b);
        let c = a;
        assert_eq!(a, c);
        assert_ne!(SyncDirection::Push, SyncDirection::Pull);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn sync_direction_default_is_push() {
        assert_eq!(SyncDirection::default(), SyncDirection::Push);
    }

    #[test]
    fn sync_direction_serde_roundtrip_v2() {
        for dir in [SyncDirection::Push, SyncDirection::Pull] {
            let json = serde_json::to_string(&dir).unwrap();
            let back: SyncDirection = serde_json::from_str(&json).unwrap();
            assert_eq!(back, dir);
        }
        assert_eq!(
            serde_json::to_string(&SyncDirection::Push).unwrap(),
            "\"push\""
        );
        assert_eq!(
            serde_json::to_string(&SyncDirection::Pull).unwrap(),
            "\"pull\""
        );
    }

    #[test]
    fn distributed_auth_mode_debug_clone_copy_eq() {
        let a = DistributedAuthMode::Token;
        let b = a; // Copy
        assert_eq!(a, b);
        let c = a;
        assert_eq!(a, c);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn distributed_auth_mode_default_is_token() {
        assert_eq!(DistributedAuthMode::default(), DistributedAuthMode::Token);
    }

    #[test]
    fn distributed_auth_mode_requires_token() {
        assert!(DistributedAuthMode::Token.requires_token());
        assert!(!DistributedAuthMode::Mtls.requires_token());
        assert!(DistributedAuthMode::TokenAndMtls.requires_token());
    }

    #[test]
    fn distributed_auth_mode_requires_mtls() {
        assert!(!DistributedAuthMode::Token.requires_mtls());
        assert!(DistributedAuthMode::Mtls.requires_mtls());
        assert!(DistributedAuthMode::TokenAndMtls.requires_mtls());
    }

    #[test]
    fn distributed_auth_mode_serde_roundtrip() {
        let json = serde_json::to_string(&DistributedAuthMode::Token).unwrap();
        assert_eq!(json, "\"token\"");
        let json = serde_json::to_string(&DistributedAuthMode::Mtls).unwrap();
        assert_eq!(json, "\"mtls\"");
        let json = serde_json::to_string(&DistributedAuthMode::TokenAndMtls).unwrap();
        assert_eq!(json, "\"token+mtls\"");
        for mode in [
            DistributedAuthMode::Token,
            DistributedAuthMode::Mtls,
            DistributedAuthMode::TokenAndMtls,
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            let back: DistributedAuthMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
        }
    }

    #[test]
    fn dcg_mode_debug_clone_copy_eq() {
        let a = DcgMode::Native;
        let b = a; // Copy
        assert_eq!(a, b);
        let c = a;
        assert_eq!(a, c);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn dcg_mode_serde_all_variants() {
        let expected = [
            (DcgMode::Disabled, "\"disabled\""),
            (DcgMode::Native, "\"native\""),
            (DcgMode::Opportunistic, "\"opportunistic\""),
            (DcgMode::Required, "\"required\""),
        ];
        for (variant, json_str) in expected {
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, json_str);
            let back: DcgMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn dcg_deny_policy_debug_clone_copy_eq() {
        let a = DcgDenyPolicy::Deny;
        let b = a; // Copy
        assert_eq!(a, b);
        assert_ne!(DcgDenyPolicy::Deny, DcgDenyPolicy::RequireApproval);
        let _ = format!("{:?}", a);
    }

    #[test]
    fn dcg_deny_policy_serde_roundtrip() {
        let expected = [
            (DcgDenyPolicy::Deny, "\"deny\""),
            (DcgDenyPolicy::RequireApproval, "\"require_approval\""),
        ];
        for (variant, json_str) in expected {
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, json_str);
            let back: DcgDenyPolicy = serde_json::from_str(&json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn general_config_default_values() {
        let gc = GeneralConfig::default();
        assert_eq!(gc.log_level, "info");
        assert_eq!(gc.log_format, LogFormat::Pretty);
        assert!(gc.log_file.is_none());
        assert!(gc.workspace.is_none());
        let _ = format!("{:?}", gc);
    }

    #[test]
    fn ft_wn3yc_default_config_uses_ft_branded_defaults() {
        let config = Config::default();
        #[cfg(target_os = "macos")]
        assert_eq!(config.general.data_dir, "~/Library/Application Support/ft");
        // %APPDATA%\ft (ft-plp3c).
        #[cfg(windows)]
        assert_eq!(
            PathBuf::from(&config.general.data_dir),
            dirs::data_dir().unwrap().join("ft")
        );
        #[cfg(not(any(target_os = "macos", windows)))]
        assert_eq!(config.general.data_dir, "~/.local/share/ft");
        assert_eq!(
            config.native.socket_path,
            default_native_events_socket_path()
        );
        assert_eq!(config.metrics.prefix, "ft");
    }

    #[cfg(all(unix, feature = "native-wezterm"))]
    #[test]
    fn native_event_default_is_canonical_and_effective_user_private() {
        let effective_uid = nix::unistd::Uid::effective().as_raw();
        let expected = std::env::temp_dir()
            .join(format!("frankenterm-{effective_uid}"))
            .join("events.sock");
        let actual = PathBuf::from(default_native_events_socket_path());
        assert_eq!(actual, expected);
        assert!(actual.is_absolute());
        assert!(!actual.to_string_lossy().contains("/tmp/ft/events.sock"));
        assert!(!actual.to_string_lossy().contains("/tmp/wa/events.sock"));
    }

    #[test]
    fn native_event_socket_resolution_honors_enablement_and_override_precedence() {
        let configured = "/private/runtime/frankenterm/events.sock";
        assert_eq!(
            resolve_native_events_socket_path(false, None, configured),
            None
        );
        assert_eq!(
            resolve_native_events_socket_path(false, Some("/ignored.sock"), configured),
            None,
            "an environment variable must not bypass native.enabled=false"
        );
        assert_eq!(
            resolve_native_events_socket_path(true, None, configured),
            Some(PathBuf::from(configured))
        );
        assert_eq!(
            resolve_native_events_socket_path(true, Some(""), configured),
            Some(PathBuf::from(configured)),
            "an empty environment variable must not erase the configured path"
        );
        assert_eq!(
            resolve_native_events_socket_path(true, Some("/override.sock"), configured),
            Some(PathBuf::from("/override.sock"))
        );
    }

    #[test]
    fn ingest_config_default_values() {
        let ic = IngestConfig::default();
        assert_eq!(ic.poll_interval_ms, 200);
        assert_eq!(ic.min_poll_interval_ms, 50);
        assert_eq!(ic.max_concurrent_captures, 10);
        assert_eq!(ic.backpressure_threshold, 1000);
        assert!(ic.gap_detection);
        assert_eq!(ic.gap_detection_threshold_percent, 50);
        assert_eq!(ic.max_segment_bytes, 65536);
    }

    #[test]
    fn sync_config_default_values() {
        let sc = SyncConfig::default();
        assert!(!sc.enabled);
        assert!(sc.require_confirmation);
        assert!(!sc.allow_overwrite);
        assert!(!sc.allow_binary);
        assert!(sc.allow_config);
        assert!(sc.allow_snapshots);
        assert_eq!(sc.allow_paths, [] as [std::string::String; 0]);
        assert_eq!(sc.deny_paths, [] as [std::string::String; 0]);
        assert!(sc.targets.is_empty());
    }

    #[test]
    fn distributed_config_default_values() {
        let dc = DistributedConfig::default();
        assert!(!dc.enabled);
        assert_eq!(dc.bind_addr, "127.0.0.1:4141");
        assert!(!dc.allow_insecure);
        assert!(dc.require_tls_for_non_loopback);
        assert_eq!(dc.auth_mode, DistributedAuthMode::Token);
        assert!(dc.token.is_none());
        assert_eq!(dc.allow_agent_ids, [] as [std::string::String; 0]);
    }

    #[test]
    fn distributed_tls_config_default_values() {
        let tc = DistributedTlsConfig::default();
        assert!(!tc.enabled);
        assert!(tc.cert_path.is_none());
        assert!(tc.key_path.is_none());
        assert!(tc.client_ca_path.is_none());
        assert_eq!(tc.min_tls_version, "1.2");
    }

    #[test]
    fn command_gate_config_default_values() {
        let cg = CommandGateConfig::default();
        assert!(cg.enabled);
        assert_eq!(cg.dcg_mode, DcgMode::Native);
        assert_eq!(cg.dcg_deny_policy, DcgDenyPolicy::RequireApproval);
    }

    #[test]
    fn trauma_guard_config_default_values() {
        let tg = TraumaGuardConfig::default();
        assert!(tg.enabled);
        assert_eq!(tg.max_consecutive_failures, 3);
        assert!((tg.similarity_threshold - 0.88).abs() < f64::EPSILON);
        assert_eq!(tg.window_size, 128);
        assert_eq!(tg.recurrence_window_secs, 60);
        assert_eq!(
            tg.to_trauma_config().signature_window.window_duration_ms,
            crate::trauma_guard::TraumaConfig::default()
                .signature_window
                .window_duration_ms,
            "the default window is the runtime's own"
        );
    }

    #[test]
    fn trauma_guard_config_maps_to_runtime_trauma_config() {
        let tg = TraumaGuardConfig {
            enabled: true,
            max_consecutive_failures: 5,
            similarity_threshold: 0.91,
            window_size: 200,
            recurrence_window_secs: 900,
        };
        let runtime = tg.to_trauma_config();
        assert_eq!(runtime.loop_threshold, 5);
        assert!((runtime.command_similarity_threshold - 0.91).abs() < f64::EPSILON);
        assert_eq!(runtime.history_limit, 200);
        assert_eq!(runtime.signature_window.window_duration_ms, 900_000);
        let zero = TraumaGuardConfig {
            recurrence_window_secs: 0,
            ..TraumaGuardConfig::default()
        };
        assert_eq!(
            zero.to_trauma_config().signature_window.window_duration_ms,
            1_000
        );
    }

    #[test]
    fn compaction_prompt_config_default_has_agents() {
        let cpc = CompactionPromptConfig::default();
        assert!(cpc.by_agent.contains_key("claude_code"));
        assert!(cpc.by_agent.contains_key("codex"));
        assert!(cpc.by_agent.contains_key("gemini"));
        assert!(cpc.by_agent.contains_key("unknown"));
        assert_eq!(cpc.max_prompt_len, 2000);
        assert_eq!(cpc.max_snippet_len, 400);
        assert_ne!(cpc.default, "");
    }

    #[test]
    fn is_valid_agent_key_accepts_known_keys() {
        assert!(is_valid_agent_key("codex"));
        assert!(is_valid_agent_key("claude_code"));
        assert!(is_valid_agent_key("gemini"));
        assert!(is_valid_agent_key("unknown"));
        assert!(!is_valid_agent_key("gpt4"));
        assert!(!is_valid_agent_key(""));
    }

    #[test]
    fn extract_prompt_placeholders_empty() {
        let r = extract_prompt_placeholders("no placeholders here").unwrap();
        assert_eq!(r, [] as [std::string::String; 0]);
    }

    #[test]
    fn extract_prompt_placeholders_valid() {
        let r = extract_prompt_placeholders("Hello {{agent_type}} on {{pane_id}}").unwrap();
        assert_eq!(r, vec!["agent_type", "pane_id"]);
    }

    #[test]
    fn extract_prompt_placeholders_unterminated() {
        let r = extract_prompt_placeholders("broken {{open");
        assert!(r.is_err());
    }

    #[test]
    fn patterns_config_default_values() {
        let pc = PatternsConfig::default();
        assert_eq!(pc.packs.len(), 5);
        assert!(pc.packs.contains(&"builtin:core".to_string()));
        // ft-ui1xn (round-9): production default flipped OFF — the Bloom prefilter
        // is net-negative on realistic capture deltas (byte-equivalent to disable).
        assert!(!pc.quick_reject_enabled);
        assert!(pc.user_packs_enabled);
        assert!(pc.user_packs_dir.is_none());
    }

    #[test]
    fn pack_override_default_empty() {
        let po = PackOverride::default();
        assert_eq!(po.disabled_rules, [] as [std::string::String; 0]);
        assert!(po.severity_overrides.is_empty());
        assert!(po.extra.is_empty());
        let _ = format!("{:?}", po);
    }

    #[test]
    fn search_config_default_values() {
        let sc = SearchConfig::default();
        assert!(!sc.enabled);
        assert_eq!(sc.mode, ConfiguredSearchMode::Lexical);
        assert_eq!(sc.rrf_k, 60);
        assert!((sc.quality_weight - 0.7).abs() < 0.001);
        assert_eq!(sc.quality_timeout_ms, 200);
        assert!(!sc.fast_only);
        assert_eq!(sc.fusion_backend, "frankensearch");
        assert!(!sc.reranker_enabled);
    }

    #[test]
    fn search_daemon_config_default_values() {
        let sdc = SearchDaemonConfig::default();
        assert!(!sdc.enabled);
        assert!(sdc.auto_spawn);
        assert_eq!(sdc.worker_scan_interval_secs, 30);
        assert_eq!(sdc.worker_batch_size, 64);
    }

    #[test]
    fn safety_config_decision_log_defaults() {
        let safety = SafetyConfig::default();
        assert_eq!(safety.decision_log.max_entries, 10_000);
        assert!(safety.decision_log.record_allows);
    }

    #[test]
    fn safety_config_decision_log_toml_roundtrip() {
        let safety = SafetyConfig {
            decision_log: crate::policy_decision_log::DecisionLogConfig {
                max_entries: 500,
                record_allows: false,
            },
            ..Default::default()
        };
        let toml_str = toml::to_string(&safety).expect("serialize");
        let back: SafetyConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(back.decision_log.max_entries, 500);
        assert!(!back.decision_log.record_allows);
    }

    #[test]
    fn safety_config_missing_decision_log_uses_defaults() {
        // Simulates an old TOML that lacks [safety.decision_log]
        let toml_str = r"
rate_limit_per_pane = 30
rate_limit_global = 100
require_prompt_active = true
block_alt_screen = true
";
        let safety: SafetyConfig = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(safety.decision_log.max_entries, 10_000);
        assert!(safety.decision_log.record_allows);
    }

    // ---- Quarantine config TOML tests ----

    #[test]
    fn safety_config_quarantine_defaults() {
        let safety = SafetyConfig::default();
        assert_eq!(safety.quarantine.max_audit_events, 512);
        assert!(safety.quarantine.auto_expire);
        assert_eq!(
            safety.quarantine.default_severity,
            crate::policy_quarantine::QuarantineSeverity::Restricted
        );
    }

    #[test]
    fn safety_config_quarantine_toml_roundtrip() {
        let mut safety = SafetyConfig::default();
        safety.quarantine.max_audit_events = 1024;
        safety.quarantine.auto_expire = false;
        safety.quarantine.default_severity = crate::policy_quarantine::QuarantineSeverity::Isolated;

        let toml_str = toml::to_string(&safety).expect("serialize");
        let back: SafetyConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(back.quarantine.max_audit_events, 1024);
        assert!(!back.quarantine.auto_expire);
        assert_eq!(
            back.quarantine.default_severity,
            crate::policy_quarantine::QuarantineSeverity::Isolated
        );
    }

    #[test]
    fn safety_config_missing_quarantine_uses_defaults() {
        // Old TOML without [safety.quarantine] should use defaults
        let toml_str = r"
rate_limit_per_pane = 30
rate_limit_global = 100
require_prompt_active = true
block_alt_screen = true
";
        let safety: SafetyConfig = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(safety.quarantine.max_audit_events, 512);
        assert!(safety.quarantine.auto_expire);
    }

    #[test]
    fn safety_config_audit_chain_defaults() {
        let safety = SafetyConfig::default();
        assert_eq!(safety.audit_chain.max_entries, 1024);
        assert!(!safety.audit_chain.record_allows);
    }

    #[test]
    fn safety_config_audit_chain_toml_roundtrip() {
        let mut safety = SafetyConfig::default();
        safety.audit_chain.max_entries = 256;
        safety.audit_chain.record_allows = true;

        let toml_str = toml::to_string(&safety).expect("serialize");
        let back: SafetyConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(back.audit_chain.max_entries, 256);
        assert!(back.audit_chain.record_allows);
    }

    #[test]
    fn safety_config_missing_audit_chain_uses_defaults() {
        let toml_str = r"
rate_limit_per_pane = 30
rate_limit_global = 100
require_prompt_active = true
block_alt_screen = true
";
        let safety: SafetyConfig = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(safety.audit_chain.max_entries, 1024);
        assert!(!safety.audit_chain.record_allows);
    }

    #[test]
    fn safety_config_compliance_defaults() {
        let safety = SafetyConfig::default();
        assert_eq!(safety.compliance.max_violations, 500);
        assert_eq!(safety.compliance.sla_threshold_ms, 3_600_000);
    }

    #[test]
    fn safety_config_compliance_toml_roundtrip() {
        let mut safety = SafetyConfig::default();
        safety.compliance.max_violations = 100;
        safety.compliance.sla_threshold_ms = 60_000;

        let toml_str = toml::to_string(&safety).expect("serialize");
        let back: SafetyConfig = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(back.compliance.max_violations, 100);
        assert_eq!(back.compliance.sla_threshold_ms, 60_000);
    }

    #[test]
    fn safety_config_missing_compliance_uses_defaults() {
        let toml_str = r"
rate_limit_per_pane = 30
rate_limit_global = 100
require_prompt_active = true
block_alt_screen = true
";
        let safety: SafetyConfig = toml::from_str(toml_str).expect("deserialize");
        assert_eq!(safety.compliance.max_violations, 500);
        assert_eq!(safety.compliance.sla_threshold_ms, 3_600_000);
    }

    #[test]
    fn hot_reload_result_display_all_paths() {
        // No changes at all
        let empty = HotReloadResult {
            allowed: true,
            changes: vec![],
            forbidden: vec![],
        };
        assert_eq!(empty.to_string(), "No configuration changes detected");

        // Only hot-reloadable changes
        let changes_only = HotReloadResult {
            allowed: true,
            changes: vec![HotReloadChange {
                name: "poll_interval_ms".into(),
                old_value: "500".into(),
                new_value: "1000".into(),
            }],
            forbidden: vec![],
        };
        let s = changes_only.to_string();
        assert!(s.contains("Hot-reloadable changes:"));
        assert!(s.contains("poll_interval_ms: 500 -> 1000"));
        assert!(!s.contains("Forbidden"));

        // Only forbidden changes
        let forbidden_only = HotReloadResult {
            allowed: false,
            changes: vec![],
            forbidden: vec![ForbiddenChange {
                name: "db_path".into(),
                reason: "requires restart".into(),
            }],
        };
        let s = forbidden_only.to_string();
        assert!(s.contains("Forbidden changes (require restart):"));
        assert!(s.contains("db_path: requires restart"));
        assert!(!s.contains("Hot-reloadable"));

        // Both forbidden and reloadable
        let both = HotReloadResult {
            allowed: false,
            changes: vec![HotReloadChange {
                name: "timeout_ms".into(),
                old_value: "100".into(),
                new_value: "200".into(),
            }],
            forbidden: vec![ForbiddenChange {
                name: "port".into(),
                reason: "bind address locked".into(),
            }],
        };
        let s = both.to_string();
        assert!(s.contains("Forbidden"));
        assert!(s.contains("Hot-reloadable"));
    }

    #[test]
    fn resolve_config_path_explicit_precedence() {
        let temp = tempfile::TempDir::new().unwrap();
        let explicit = temp.path().join("explicit.toml");
        std::fs::write(&explicit, "[general]\nlog_level = \"error\"\n").unwrap();

        let resolved = resolve_config_path_from(Some(&explicit), Some("/other/workspace"));
        assert_eq!(resolved, Some(explicit));
    }

    #[test]
    fn resolve_config_path_workspace_discovers_dot_ft_config_toml() {
        let temp = tempfile::TempDir::new().unwrap();
        let ft_dir = temp.path().join(".ft");
        std::fs::create_dir_all(&ft_dir).unwrap();
        let config_toml = ft_dir.join("config.toml");
        std::fs::write(&config_toml, "[general]\nlog_level = \"debug\"\n").unwrap();

        let resolved = resolve_config_path_from(None, temp.path().to_str());
        assert_eq!(resolved, Some(config_toml));
    }

    #[test]
    fn resolve_config_path_workspace_discovers_ft_toml() {
        let temp = tempfile::TempDir::new().unwrap();
        let ft_toml = temp.path().join("ft.toml");
        std::fs::write(&ft_toml, "[general]\nlog_level = \"trace\"\n").unwrap();

        let resolved = resolve_config_path_from(None, temp.path().to_str());
        assert_eq!(resolved, Some(ft_toml));
    }
}
