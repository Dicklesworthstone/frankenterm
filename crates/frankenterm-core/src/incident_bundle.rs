//! Incident bundle format specification (TARGET schema — not yet adopted).
//!
//! Describes the intended canonical bundle layout, privacy budget, versioning,
//! and replay-mode contracts for ft incident bundles. All types are
//! serializable so the spec can live alongside the code.
//!
//! ADOPTION STATUS (ft-x8e67): production incident bundles are currently written
//! by `crash.rs` using its own ad-hoc types (`SwarmIncidentBundleManifest`,
//! `generate_incident_bundle_readme`, `IncidentPrivacyBudget`, and a
//! Policy/Rules-only `ReplayMode`). The ONLY symbol from this module consumed in
//! production is [`CURRENT_FORMAT_VERSION`]. The types below are the *migration
//! target*, not the live schema, and nothing here enforces the layout yet.
//! Migrating `crash.rs` onto these types is tracked under ft-x8e67.
//!
//! # Bundle directory layout
//!
//! ```text
//! wa_incident_{kind}_{YYYYMMDD_HHMMSS}/
//! ├── incident_manifest.json   # always present — versioned metadata
//! ├── README.md                # human-readable instructions
//! ├── redaction_report.json    # what was redacted (counts only)
//! ├── crash_report.json        # panic info (crash kind only)
//! ├── crash_manifest.json      # crash-time metadata (crash kind only)
//! ├── health_snapshot.json     # last HealthSnapshot (if available)
//! ├── config_summary.toml      # redacted config (if provided)
//! ├── db_metadata.json         # schema + storage stats (if db available)
//! └── recent_events.json       # bounded event summaries (if db + events)
//! ```
//!
//! # Privacy budget
//!
//! Default behaviour is **safe-to-share**.  Hard limits prevent accidental
//! exposure of raw secrets or unbounded data.  Callers may opt-in to
//! `verbose` mode for more data when the bundle is for internal use only.
//!
//! # Replay modes
//!
//! Three modes are defined with explicit input/output contracts:
//! - **Policy** — validates crash/incident consistency and redaction
//! - **Rules** — validates event structure and bounded text
//! - **WorkflowTrace** — validates workflow step logs and timing

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::crash::IncidentKind;

// ───────────────────────────────────────────────────────────────────────────
// Format version
// ───────────────────────────────────────────────────────────────────────────

/// Current bundle format version.
///
/// Replay tooling **refuses** bundles with a different `major` version
/// and **warns** when `minor` is newer than the reader's version.
pub const CURRENT_FORMAT_VERSION: BundleFormatVersion = BundleFormatVersion { major: 1, minor: 0 };

/// Semantic version of the incident bundle format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleFormatVersion {
    /// Incremented on breaking layout/schema changes.
    pub major: u16,
    /// Incremented on backwards-compatible additions.
    pub minor: u16,
}

impl std::fmt::Display for BundleFormatVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Error returned when a bundle's format version is incompatible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleVersionError {
    /// Major version mismatch — the bundle cannot be read.
    IncompatibleMajor {
        reader_major: u16,
        bundle_major: u16,
    },
    /// Bundle has a newer minor version — reads may miss fields.
    NewerMinor {
        reader_minor: u16,
        bundle_minor: u16,
    },
}

impl std::fmt::Display for BundleVersionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncompatibleMajor {
                reader_major,
                bundle_major,
            } => write!(
                f,
                "incompatible bundle format: reader supports major version {reader_major}, \
                 bundle is major version {bundle_major}"
            ),
            Self::NewerMinor {
                reader_minor,
                bundle_minor,
            } => write!(
                f,
                "bundle minor version {bundle_minor} is newer than reader version {reader_minor} \
                 — some fields may be missing"
            ),
        }
    }
}

impl std::error::Error for BundleVersionError {}

impl BundleFormatVersion {
    /// Check whether this reader version can handle a bundle with `bundle_version`.
    ///
    /// - Same major → Ok (newer minor → warning via `NewerMinor`)
    /// - Different major → Err
    pub fn check_compatibility(&self, bundle_version: &Self) -> Result<(), BundleVersionError> {
        if self.major != bundle_version.major {
            return Err(BundleVersionError::IncompatibleMajor {
                reader_major: self.major,
                bundle_major: bundle_version.major,
            });
        }
        if bundle_version.minor > self.minor {
            return Err(BundleVersionError::NewerMinor {
                reader_minor: self.minor,
                bundle_minor: bundle_version.minor,
            });
        }
        Ok(())
    }

    /// True when major versions match (backwards-compatible reads).
    #[must_use]
    pub fn is_compatible_with(&self, other: &Self) -> bool {
        self.major == other.major
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Privacy budget
// ───────────────────────────────────────────────────────────────────────────

/// Configurable limits that bound the data included in a bundle.
///
/// Defaults are conservative ("safe-to-share with a vendor").  Use
/// [`PrivacyBudget::verbose`] when the bundle is for internal debugging
/// and more data is acceptable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyBudget {
    /// Maximum bytes written per individual file.
    pub max_bytes_per_file: usize,
    /// Maximum total bytes for the entire bundle (all files combined).
    pub max_total_bytes: usize,
    /// Maximum lines included per log/text file.
    pub max_lines_per_log: usize,
    /// Maximum characters for any single output excerpt (e.g. `matched_text_preview`).
    pub max_output_excerpt_len: usize,
    /// Maximum backtrace string length (bytes).
    pub max_backtrace_len: usize,
    /// Whether to include DB metadata (schema version, row counts).
    pub include_db_metadata: bool,
    /// Whether to include recent event summaries.
    pub include_recent_events: bool,
    /// Maximum number of recent events to include (when enabled).
    pub max_recent_events: usize,
}

/// Error returned when a [`PrivacyBudget`] contains invalid values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyBudgetError {
    /// Per-file limit exceeds total limit.
    FileExceedsTotal {
        max_bytes_per_file: usize,
        max_total_bytes: usize,
    },
    /// A zero limit that would make the bundle empty.
    ZeroLimit { field: &'static str },
}

impl std::fmt::Display for PrivacyBudgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FileExceedsTotal {
                max_bytes_per_file,
                max_total_bytes,
            } => write!(
                f,
                "max_bytes_per_file ({max_bytes_per_file}) exceeds max_total_bytes ({max_total_bytes})"
            ),
            Self::ZeroLimit { field } => write!(f, "{field} must be > 0"),
        }
    }
}

impl std::error::Error for PrivacyBudgetError {}

impl Default for PrivacyBudget {
    /// Conservative defaults safe for sharing externally.
    fn default() -> Self {
        Self {
            max_bytes_per_file: 256 * 1024, // 256 KiB
            max_total_bytes: 1024 * 1024,   // 1 MiB
            max_lines_per_log: 1_000,
            max_output_excerpt_len: 200,
            max_backtrace_len: 64 * 1024, // 64 KiB
            include_db_metadata: true,
            include_recent_events: true,
            max_recent_events: 50,
        }
    }
}

impl PrivacyBudget {
    /// Strict budget — minimal data, suitable for public/vendor sharing.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            max_bytes_per_file: 64 * 1024, // 64 KiB
            max_total_bytes: 256 * 1024,   // 256 KiB
            max_lines_per_log: 200,
            max_output_excerpt_len: 100,
            max_backtrace_len: 16 * 1024, // 16 KiB
            include_db_metadata: true,
            include_recent_events: false, // no events
            max_recent_events: 0,
        }
    }

    /// Verbose budget — more data for internal debugging.
    #[must_use]
    pub fn verbose() -> Self {
        Self {
            max_bytes_per_file: 1024 * 1024,  // 1 MiB
            max_total_bytes: 4 * 1024 * 1024, // 4 MiB
            max_lines_per_log: 10_000,
            max_output_excerpt_len: 500,
            max_backtrace_len: 128 * 1024, // 128 KiB
            include_db_metadata: true,
            include_recent_events: true,
            max_recent_events: 200,
        }
    }

    /// Validate that budget values are internally consistent.
    pub fn validate(&self) -> Result<(), PrivacyBudgetError> {
        if self.max_bytes_per_file > self.max_total_bytes {
            return Err(PrivacyBudgetError::FileExceedsTotal {
                max_bytes_per_file: self.max_bytes_per_file,
                max_total_bytes: self.max_total_bytes,
            });
        }
        if self.max_total_bytes == 0 {
            return Err(PrivacyBudgetError::ZeroLimit {
                field: "max_total_bytes",
            });
        }
        if self.max_bytes_per_file == 0 {
            return Err(PrivacyBudgetError::ZeroLimit {
                field: "max_bytes_per_file",
            });
        }
        Ok(())
    }

    /// Check whether writing `additional_bytes` would exceed the total budget
    /// given `current_bytes` already written.
    #[must_use]
    pub fn would_exceed_total(&self, current_bytes: usize, additional_bytes: usize) -> bool {
        current_bytes.saturating_add(additional_bytes) > self.max_total_bytes
    }

    /// Truncate `content` to fit within `max_bytes_per_file`, appending a
    /// truncation marker if shortened.
    ///
    /// Per ft-cw0j3 fix: previously reserved a fixed 40 bytes for the
    /// marker, but the marker's actual length depends on the digit
    /// counts of `content.len()` and `max_bytes_per_file`. With 8-9
    /// digit numbers the marker reaches ~46-51 bytes, exceeding the
    /// reservation and pushing the output past `max_bytes_per_file`
    /// by 6-11 bytes — a privacy-budget bypass. Now computes the
    /// marker length first and derives the safe boundary from it.
    #[must_use]
    pub fn truncate_file_content(&self, content: &str) -> String {
        if content.len() <= self.max_bytes_per_file {
            return content.to_string();
        }
        let marker = format!(
            "\n... [truncated at {} bytes, limit {}]",
            content.len(),
            self.max_bytes_per_file
        );
        // Reserve exactly the marker's measured length. If the marker
        // alone would exceed max_bytes_per_file (pathological tiny
        // budget), fall back to an empty body + truncated marker —
        // budget is the hard cap.
        let mut end = self.max_bytes_per_file.saturating_sub(marker.len());
        while end > 0 && !content.is_char_boundary(end) {
            end -= 1;
        }
        let body = &content[..end];
        let combined = format!("{body}{marker}");
        if combined.len() <= self.max_bytes_per_file {
            combined
        } else {
            // Pathological case: marker.len() > max_bytes_per_file.
            // Truncate the marker too. Hard-clip on a UTF-8 boundary.
            let mut clip = self.max_bytes_per_file;
            while clip > 0 && !combined.is_char_boundary(clip) {
                clip -= 1;
            }
            combined[..clip].to_string()
        }
    }

    /// Truncate a text excerpt to `max_output_excerpt_len` characters
    /// total (including the `...` suffix). Output is guaranteed to
    /// satisfy `result.chars().count() <= max_output_excerpt_len`.
    ///
    /// Per ft-6j9ig fix: previously appended `...` AFTER taking
    /// `max_output_excerpt_len` chars, exceeding the documented limit
    /// by 3 chars. Now reserves the marker before truncating.
    #[must_use]
    pub fn truncate_excerpt(&self, text: &str) -> String {
        if text.chars().count() <= self.max_output_excerpt_len {
            return text.to_string();
        }
        // Reserve 3 chars for the "..." suffix. For pathological tiny
        // limits (< 3), keep the marker as the whole output and clip
        // it to fit.
        let body_chars = self.max_output_excerpt_len.saturating_sub(3);
        let truncated: String = text.chars().take(body_chars).collect();
        let combined = format!("{truncated}...");
        if combined.chars().count() <= self.max_output_excerpt_len {
            combined
        } else {
            // max_output_excerpt_len < 3; clip the marker.
            combined.chars().take(self.max_output_excerpt_len).collect()
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Bundle file layout
// ───────────────────────────────────────────────────────────────────────────

/// Known files that may appear in a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleFile {
    /// `incident_manifest.json` — versioned metadata, always present.
    Manifest,
    /// `README.md` — human-readable instructions, always present.
    Readme,
    /// `redaction_report.json` — what was redacted (counts, no secrets).
    RedactionReport,
    /// `crash_report.json` — panic details (crash kind only).
    CrashReport,
    /// `crash_manifest.json` — crash-time metadata (crash kind only).
    CrashManifest,
    /// `health_snapshot.json` — last known runtime health.
    HealthSnapshot,
    /// `config_summary.toml` — redacted configuration.
    ConfigSummary,
    /// `db_metadata.json` — schema + storage statistics.
    DbMetadata,
    /// `recent_events.json` — bounded event summaries.
    RecentEvents,
    /// `workflow_traces.json` — sanitized workflow execution traces and step logs.
    WorkflowTraces,
}

impl BundleFile {
    /// The on-disk filename for this bundle file.
    #[must_use]
    pub fn filename(&self) -> &'static str {
        match self {
            Self::Manifest => "incident_manifest.json",
            Self::Readme => "README.md",
            Self::RedactionReport => "redaction_report.json",
            Self::CrashReport => "crash_report.json",
            Self::CrashManifest => "crash_manifest.json",
            Self::HealthSnapshot => "health_snapshot.json",
            Self::ConfigSummary => "config_summary.toml",
            Self::DbMetadata => "db_metadata.json",
            Self::RecentEvents => "recent_events.json",
            Self::WorkflowTraces => "workflow_traces.json",
        }
    }

    /// Whether this file is mandatory (must be present in every valid bundle).
    #[must_use]
    pub fn is_required(&self) -> bool {
        matches!(self, Self::Manifest | Self::Readme | Self::RedactionReport)
    }

    /// Whether this file type is relevant for the given incident kind.
    #[must_use]
    pub fn applies_to_kind(&self, kind: IncidentKind) -> bool {
        match self {
            Self::Manifest | Self::Readme | Self::RedactionReport => true,
            Self::CrashReport | Self::CrashManifest => kind == IncidentKind::Crash,
            Self::HealthSnapshot
            | Self::ConfigSummary
            | Self::DbMetadata
            | Self::RecentEvents
            | Self::WorkflowTraces => true,
        }
    }

    /// All known bundle file variants.
    pub fn all() -> &'static [BundleFile] {
        &[
            Self::Manifest,
            Self::Readme,
            Self::RedactionReport,
            Self::CrashReport,
            Self::CrashManifest,
            Self::HealthSnapshot,
            Self::ConfigSummary,
            Self::DbMetadata,
            Self::RecentEvents,
            Self::WorkflowTraces,
        ]
    }

    /// Files expected for a given incident kind (required + optional).
    #[must_use]
    pub fn expected_for_kind(kind: IncidentKind) -> Vec<BundleFile> {
        Self::all()
            .iter()
            .copied()
            .filter(|f| f.applies_to_kind(kind))
            .collect()
    }
}

/// Bundle directory naming convention.
///
/// Format: `wa_incident_{kind}_{YYYYMMDD_HHMMSS}`
///
/// The timestamp uses UTC, formatted as `YYYYMMDD_HHMMSS`.  If a directory
/// with the same name already exists, callers should append `_2`, `_3`, etc.
#[must_use]
pub fn bundle_dirname(kind: IncidentKind, timestamp_str: &str) -> String {
    format!("wa_incident_{kind}_{timestamp_str}")
}

// ───────────────────────────────────────────────────────────────────────────
// Enhanced manifest (the TARGET canonical schema — not yet adopted, ft-x8e67)
// ───────────────────────────────────────────────────────────────────────────

/// Incident manifest — the root metadata document intended for every bundle.
///
/// This is the *target* canonical schema meant to replace the ad-hoc
/// `IncidentBundleResult`. It has NOT yet been adopted: production still writes
/// `crash.rs`'s ad-hoc `SwarmIncidentBundleManifest`. Migration is tracked under
/// ft-x8e67. The `format_version` field enables replay tooling to reject
/// incompatible bundles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncidentManifest {
    /// Bundle format version for compatibility checking.
    pub format_version: BundleFormatVersion,
    /// wa binary version that produced the bundle.
    pub wa_version: String,
    /// Kind of incident.
    pub kind: IncidentKind,
    /// ISO-8601 UTC timestamp of bundle creation.
    pub created_at: String,
    /// Files included in the bundle with per-file metadata.
    pub files: Vec<BundleFileEntry>,
    /// Privacy budget summary describing applied limits.
    pub privacy_budget: PrivacyBudgetSummary,
    /// Total bundle size in bytes (all files combined).
    pub total_size_bytes: u64,
    /// Redaction summary (counts only, no secrets).
    pub redaction_summary: Option<RedactionSummary>,
}

/// Per-file entry in the manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleFileEntry {
    /// Filename within the bundle directory.
    pub name: String,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Whether the file contents were passed through the redactor.
    pub redacted: bool,
}

/// Summary of the privacy budget applied to this bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrivacyBudgetSummary {
    /// Which budget tier was used.
    pub tier: String,
    /// Maximum total bytes allowed.
    pub max_total_bytes: usize,
    /// Maximum bytes per file.
    pub max_bytes_per_file: usize,
    /// Whether recent events were included.
    pub includes_events: bool,
    /// Maximum events included (0 if events excluded).
    pub max_events: usize,
}

impl From<&PrivacyBudget> for PrivacyBudgetSummary {
    fn from(budget: &PrivacyBudget) -> Self {
        let tier = if *budget == PrivacyBudget::strict() {
            "strict"
        } else if *budget == PrivacyBudget::verbose() {
            "verbose"
        } else if *budget == PrivacyBudget::default() {
            "default"
        } else {
            "custom"
        };
        Self {
            tier: tier.to_string(),
            max_total_bytes: budget.max_total_bytes,
            max_bytes_per_file: budget.max_bytes_per_file,
            includes_events: budget.include_recent_events,
            max_events: budget.max_recent_events,
        }
    }
}

/// Summary of redactions applied across the bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactionSummary {
    /// Total number of redaction replacements.
    pub total_redactions: usize,
    /// Number of files that had at least one redaction.
    pub files_with_redactions: usize,
}

// ───────────────────────────────────────────────────────────────────────────
// Evidence lifecycle receipts
// ───────────────────────────────────────────────────────────────────────────

/// Stable contract id for evidence lifecycle receipts.
pub const EVIDENCE_LIFECYCLE_CONTRACT_ID: &str = "ft.evidence_lifecycle.v1";

/// Current evidence lifecycle receipt schema version.
pub const EVIDENCE_LIFECYCLE_SCHEMA_VERSION: u16 = 1;

/// Source class for an evidence artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceArtifactKind {
    /// Pane output or captured terminal text.
    PaneOutput,
    /// Runtime or detection event log.
    EventLog,
    /// Policy-denial/audit evidence.
    PolicyDenial,
    /// Submit/steering/transaction receipt.
    Receipt,
    /// Incident bundle artifact.
    IncidentBundle,
    /// Minimized fixture promoted for tests/replay.
    Fixture,
    /// Derived index or cache that can be rebuilt.
    DerivedStore,
    /// Other evidence class not yet modeled.
    Other,
}

impl EvidenceArtifactKind {
    #[must_use]
    fn as_str(self) -> &'static str {
        match self {
            Self::PaneOutput => "pane_output",
            Self::EventLog => "event_log",
            Self::PolicyDenial => "policy_denial",
            Self::Receipt => "receipt",
            Self::IncidentBundle => "incident_bundle",
            Self::Fixture => "fixture",
            Self::DerivedStore => "derived_store",
            Self::Other => "other",
        }
    }
}

/// Inventory row used by the evidence lifecycle planner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceInventoryEntry {
    /// Stable artifact identifier supplied by the caller.
    pub evidence_id: String,
    /// Evidence source class.
    pub kind: EvidenceArtifactKind,
    /// Artifact size in bytes after any current redaction/minimization.
    pub size_bytes: u64,
    /// Whether this artifact has passed through the project redactor.
    pub redacted: bool,
    /// Whether this artifact is already minimized to fixture-safe content.
    pub minimized: bool,
    /// Caller requests promotion into a retained fixture corpus.
    pub fixture_candidate: bool,
    /// Optional active hold deadline. Active holds prevent expiry.
    pub hold_until_ms: Option<u64>,
    /// Optional expiry deadline.
    pub expires_at_ms: Option<u64>,
}

/// Lifecycle policy knobs applied to an inventory batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLifecyclePolicy {
    /// Decision time in epoch milliseconds.
    pub now_ms: u64,
    /// Default TTL assigned to retained artifacts with no explicit expiry.
    pub default_retention_ms: u64,
    /// TTL assigned to newly promoted fixture artifacts.
    pub fixture_retention_ms: u64,
    /// Maximum byte size for fixture promotion.
    pub max_fixture_bytes: u64,
}

impl Default for EvidenceLifecyclePolicy {
    fn default() -> Self {
        Self {
            now_ms: 0,
            default_retention_ms: 7 * 24 * 60 * 60 * 1000,
            fixture_retention_ms: 30 * 24 * 60 * 60 * 1000,
            max_fixture_bytes: 64 * 1024,
        }
    }
}

/// Planned lifecycle action for one evidence artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceLifecycleAction {
    /// Retain as-is under the assigned expiry.
    Retain,
    /// Minimize/redact further before any durable use.
    Minimize,
    /// Promote to a fixture corpus.
    PromoteToFixture,
    /// Keep because an active hold is in force.
    Hold,
    /// Expire/delete according to the caller's destructive-operation policy.
    Expire,
    /// Refuse fixture promotion; evidence remains governed by normal retention.
    RefusePromotion,
}

impl EvidenceLifecycleAction {
    #[must_use]
    fn as_str(self) -> &'static str {
        match self {
            Self::Retain => "retain",
            Self::Minimize => "minimize",
            Self::PromoteToFixture => "promote_to_fixture",
            Self::Hold => "hold",
            Self::Expire => "expire",
            Self::RefusePromotion => "refuse_promotion",
        }
    }
}

/// Machine-readable reason for a lifecycle action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceLifecycleReason {
    /// Artifact already satisfies policy.
    WithinPolicy,
    /// Retention deadline has elapsed and no hold is active.
    RetentionExpired,
    /// Artifact has an active hold.
    HoldActive,
    /// Artifact exceeded the configured privacy budget.
    OverPrivacyBudget,
    /// Artifact is not yet minimized.
    MinimizationRequired,
    /// Fixture promotion requires redacted content.
    PromotionRequiresRedaction,
    /// Fixture promotion requires minimized content.
    PromotionRequiresMinimization,
    /// Fixture promotion exceeds size policy.
    PromotionTooLarge,
    /// No expiry existed, so the planner assigned the default expiry.
    DefaultExpiryAssigned,
}

impl EvidenceLifecycleReason {
    #[must_use]
    fn as_str(self) -> &'static str {
        match self {
            Self::WithinPolicy => "within_policy",
            Self::RetentionExpired => "retention_expired",
            Self::HoldActive => "hold_active",
            Self::OverPrivacyBudget => "over_privacy_budget",
            Self::MinimizationRequired => "minimization_required",
            Self::PromotionRequiresRedaction => "promotion_requires_redaction",
            Self::PromotionRequiresMinimization => "promotion_requires_minimization",
            Self::PromotionTooLarge => "promotion_too_large",
            Self::DefaultExpiryAssigned => "default_expiry_assigned",
        }
    }
}

/// Lifecycle decision for one evidence artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLifecycleDecision {
    /// Artifact identifier from the inventory row.
    pub evidence_id: String,
    /// Evidence source class.
    pub kind: EvidenceArtifactKind,
    /// Planned action.
    pub action: EvidenceLifecycleAction,
    /// Why the action was selected.
    pub reason: EvidenceLifecycleReason,
    /// Effective expiry after this decision, if one applies.
    pub effective_expires_at_ms: Option<u64>,
}

/// Batch receipt for an evidence lifecycle planning pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceLifecycleReceipt {
    /// Stable contract id.
    pub contract_id: String,
    /// Schema version.
    pub schema_version: u16,
    /// Decision time in epoch milliseconds.
    pub generated_at_ms: u64,
    /// Deterministic content-addressed receipt id.
    pub receipt_id: String,
    /// Per-artifact lifecycle decisions.
    pub decisions: Vec<EvidenceLifecycleDecision>,
    /// Count of artifacts planned for minimization.
    pub minimize_count: usize,
    /// Count of artifacts planned for fixture promotion.
    pub promote_count: usize,
    /// Count of fixture promotion requests refused.
    pub refused_promotion_count: usize,
    /// Count of artifacts under active hold.
    pub hold_count: usize,
    /// Count of artifacts whose retention has expired.
    pub expire_count: usize,
}

impl EvidenceLifecycleReceipt {
    /// Deterministic receipt id from stable decision fields.
    #[must_use]
    pub fn compute_receipt_id(&self) -> String {
        let mut payload = Vec::new();
        append_receipt_id_field(&mut payload, b"ft.evidence_lifecycle.receipt_id.v2");
        append_receipt_id_field(&mut payload, self.contract_id.as_bytes());
        append_receipt_id_field(&mut payload, self.schema_version.to_string().as_bytes());
        append_receipt_id_field(&mut payload, self.generated_at_ms.to_string().as_bytes());
        append_receipt_id_field(&mut payload, self.decisions.len().to_string().as_bytes());
        for decision in &self.decisions {
            append_receipt_id_field(&mut payload, decision.evidence_id.as_bytes());
            append_receipt_id_field(&mut payload, decision.kind.as_str().as_bytes());
            append_receipt_id_field(&mut payload, decision.action.as_str().as_bytes());
            append_receipt_id_field(&mut payload, decision.reason.as_str().as_bytes());
            match decision.effective_expires_at_ms {
                Some(expiry) => {
                    append_receipt_id_field(&mut payload, b"some");
                    append_receipt_id_field(&mut payload, expiry.to_string().as_bytes());
                }
                None => append_receipt_id_field(&mut payload, b"none"),
            }
        }
        let digest = hex::encode(Sha256::digest(&payload));
        format!("evidence:lifecycle:{}", &digest[..32])
    }
}

fn append_receipt_id_field(payload: &mut Vec<u8>, field: &[u8]) {
    payload.extend_from_slice(field.len().to_string().as_bytes());
    payload.push(b':');
    payload.extend_from_slice(field);
    payload.push(b';');
}

/// Plan evidence lifecycle actions for an inventory batch.
#[must_use]
pub fn plan_evidence_lifecycle(
    inventory: &[EvidenceInventoryEntry],
    policy: &EvidenceLifecyclePolicy,
    budget: &PrivacyBudget,
) -> EvidenceLifecycleReceipt {
    let mut inventory = inventory.to_vec();
    inventory.sort_by(|a, b| a.evidence_id.cmp(&b.evidence_id));

    let decisions: Vec<EvidenceLifecycleDecision> = inventory
        .iter()
        .map(|entry| plan_evidence_entry(entry, policy, budget))
        .collect();

    let mut receipt = EvidenceLifecycleReceipt {
        contract_id: EVIDENCE_LIFECYCLE_CONTRACT_ID.to_string(),
        schema_version: EVIDENCE_LIFECYCLE_SCHEMA_VERSION,
        generated_at_ms: policy.now_ms,
        receipt_id: String::new(),
        minimize_count: decisions
            .iter()
            .filter(|decision| decision.action == EvidenceLifecycleAction::Minimize)
            .count(),
        promote_count: decisions
            .iter()
            .filter(|decision| decision.action == EvidenceLifecycleAction::PromoteToFixture)
            .count(),
        refused_promotion_count: decisions
            .iter()
            .filter(|decision| decision.action == EvidenceLifecycleAction::RefusePromotion)
            .count(),
        hold_count: decisions
            .iter()
            .filter(|decision| decision.action == EvidenceLifecycleAction::Hold)
            .count(),
        expire_count: decisions
            .iter()
            .filter(|decision| decision.action == EvidenceLifecycleAction::Expire)
            .count(),
        decisions,
    };
    receipt.receipt_id = receipt.compute_receipt_id();
    receipt
}

fn plan_evidence_entry(
    entry: &EvidenceInventoryEntry,
    policy: &EvidenceLifecyclePolicy,
    budget: &PrivacyBudget,
) -> EvidenceLifecycleDecision {
    if entry
        .hold_until_ms
        .is_some_and(|hold_until_ms| hold_until_ms > policy.now_ms)
    {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::Hold,
            EvidenceLifecycleReason::HoldActive,
            entry.hold_until_ms,
        );
    }

    if entry
        .expires_at_ms
        .is_some_and(|expires_at_ms| expires_at_ms <= policy.now_ms)
    {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::Expire,
            EvidenceLifecycleReason::RetentionExpired,
            entry.expires_at_ms,
        );
    }

    if entry.fixture_candidate {
        return plan_fixture_candidate(entry, policy, budget);
    }

    let privacy_cap = privacy_budget_file_cap_bytes(budget);
    if entry.size_bytes > privacy_cap {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::Minimize,
            EvidenceLifecycleReason::OverPrivacyBudget,
            entry.expires_at_ms,
        );
    }
    if !entry.minimized {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::Minimize,
            EvidenceLifecycleReason::MinimizationRequired,
            entry.expires_at_ms,
        );
    }

    let effective_expiry = entry
        .expires_at_ms
        .or_else(|| Some(policy.now_ms.saturating_add(policy.default_retention_ms)));
    let reason = if entry.expires_at_ms.is_some() {
        EvidenceLifecycleReason::WithinPolicy
    } else {
        EvidenceLifecycleReason::DefaultExpiryAssigned
    };
    evidence_decision(
        entry,
        EvidenceLifecycleAction::Retain,
        reason,
        effective_expiry,
    )
}

fn plan_fixture_candidate(
    entry: &EvidenceInventoryEntry,
    policy: &EvidenceLifecyclePolicy,
    budget: &PrivacyBudget,
) -> EvidenceLifecycleDecision {
    if !entry.redacted {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::RefusePromotion,
            EvidenceLifecycleReason::PromotionRequiresRedaction,
            entry.expires_at_ms,
        );
    }
    if !entry.minimized {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::RefusePromotion,
            EvidenceLifecycleReason::PromotionRequiresMinimization,
            entry.expires_at_ms,
        );
    }
    let privacy_cap = privacy_budget_file_cap_bytes(budget);
    if entry.size_bytes > policy.max_fixture_bytes || entry.size_bytes > privacy_cap {
        return evidence_decision(
            entry,
            EvidenceLifecycleAction::RefusePromotion,
            EvidenceLifecycleReason::PromotionTooLarge,
            entry.expires_at_ms,
        );
    }

    evidence_decision(
        entry,
        EvidenceLifecycleAction::PromoteToFixture,
        EvidenceLifecycleReason::WithinPolicy,
        Some(policy.now_ms.saturating_add(policy.fixture_retention_ms)),
    )
}

fn evidence_decision(
    entry: &EvidenceInventoryEntry,
    action: EvidenceLifecycleAction,
    reason: EvidenceLifecycleReason,
    effective_expires_at_ms: Option<u64>,
) -> EvidenceLifecycleDecision {
    EvidenceLifecycleDecision {
        evidence_id: entry.evidence_id.clone(),
        kind: entry.kind,
        action,
        reason,
        effective_expires_at_ms,
    }
}

fn privacy_budget_file_cap_bytes(budget: &PrivacyBudget) -> u64 {
    u64::try_from(budget.max_bytes_per_file).unwrap_or(u64::MAX)
}

// ───────────────────────────────────────────────────────────────────────────
// Replay modes + contracts
// ───────────────────────────────────────────────────────────────────────────

/// Extended replay mode with explicit contracts.
///
/// Each mode defines which files are required and which checks are run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleReplayMode {
    /// Validate crash/incident consistency and redaction correctness.
    ///
    /// **Required files:** `incident_manifest.json`
    /// **Optional files:** `crash_report.json`, `db_metadata.json`,
    ///   `redaction_report.json`
    ///
    /// **Checks:**
    /// 1. `manifest_valid` — manifest parses correctly
    /// 2. `redaction_report_valid` — redaction report is well-formed
    /// 3. `no_secrets_leaked` — no patterns detected in any file
    /// 4. `crash_report_valid` — crash report parses (if present)
    /// 5. `db_metadata_valid` — DB metadata parses (if present)
    /// 6. `files_complete` — all manifest-listed files exist on disk
    /// 7. `version_compatible` — format version is readable
    Policy,

    /// Validate event data structure and bounded text.
    ///
    /// **Required files:** `incident_manifest.json`
    /// **Optional files:** `recent_events.json`, `redaction_report.json`
    ///
    /// **Checks:**
    /// 1. `manifest_valid`
    /// 2. `redaction_report_valid`
    /// 3. `no_secrets_leaked`
    /// 4. `events_structure_valid` — events have required fields
    /// 5. `events_text_bounded` — all text excerpts within budget
    /// 6. `files_complete`
    /// 7. `version_compatible`
    Rules,

    /// Validate workflow step logs and execution traces offline without
    /// re-executing workflow side effects.
    ///
    /// Wired into `ft reproduce replay --mode workflow` (alias
    /// `--mode workflow_trace`) via `crash::ReplayMode::WorkflowTrace`.
    ///
    /// **Required files:** `incident_manifest.json`
    /// **Optional files:** `workflow_traces.json`, `recent_events.json`, `redaction_report.json`
    ///
    /// **Checks:**
    /// 1. `manifest_valid` — manifest parses correctly
    /// 2. `version_compatible` — bundle format and swarm schema versions are supported
    /// 3. `redaction_report_valid` — redaction report is well-formed
    /// 4. `no_secrets_leaked` — no secret patterns detected in any bundle file
    /// 5. `workflow_schema_compatible` — `workflow_traces.json` schema version is supported
    /// 6. `workflow_evidence_present` — required workflow trace records are present
    /// 7. `workflow_steps_valid` — step identities, statuses, and fields are valid
    /// 8. `workflow_order_valid` — step ordering and retries are valid without duplicates
    /// 9. `workflow_timing_valid` — step and workflow timestamps/durations are monotonic
    /// 10. `workflow_no_raw_output` — step/workflow text is bounded with no raw output
    /// 11. `files_complete` — all manifest-listed files exist on disk
    WorkflowTrace,
}

impl std::fmt::Display for BundleReplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Policy => write!(f, "policy"),
            Self::Rules => write!(f, "rules"),
            Self::WorkflowTrace => write!(f, "workflow_trace"),
        }
    }
}

/// Contract definition for a replay mode.
///
/// Describes what each mode requires and what it validates, enabling
/// tooling to report clear errors when prerequisites are missing.
#[derive(Debug, Clone)]
pub struct ReplayContract {
    /// The replay mode this contract describes.
    pub mode: BundleReplayMode,
    /// Files that must be present for this mode to run.
    pub required_files: Vec<BundleFile>,
    /// Files that are used if present but not mandatory.
    pub optional_files: Vec<BundleFile>,
    /// Names of checks that this mode runs.
    pub checks: Vec<&'static str>,
    /// Human-readable description of what this mode validates.
    pub description: &'static str,
}

impl BundleReplayMode {
    /// Return the formal contract for this replay mode.
    #[must_use]
    pub fn contract(&self) -> ReplayContract {
        match self {
            Self::Policy => ReplayContract {
                mode: *self,
                required_files: vec![BundleFile::Manifest],
                optional_files: vec![
                    BundleFile::CrashReport,
                    BundleFile::DbMetadata,
                    BundleFile::RedactionReport,
                    BundleFile::HealthSnapshot,
                ],
                checks: vec![
                    "manifest_valid",
                    "version_compatible",
                    "redaction_report_valid",
                    "no_secrets_leaked",
                    "crash_report_valid",
                    "db_metadata_valid",
                    "files_complete",
                ],
                description: "Validates crash/incident consistency and redaction correctness",
            },
            Self::Rules => ReplayContract {
                mode: *self,
                required_files: vec![BundleFile::Manifest],
                optional_files: vec![BundleFile::RecentEvents, BundleFile::RedactionReport],
                checks: vec![
                    "manifest_valid",
                    "version_compatible",
                    "redaction_report_valid",
                    "no_secrets_leaked",
                    "events_structure_valid",
                    "events_text_bounded",
                    "files_complete",
                ],
                description: "Validates event data structure and bounded text excerpts",
            },
            Self::WorkflowTrace => ReplayContract {
                mode: *self,
                required_files: vec![BundleFile::Manifest],
                optional_files: vec![
                    BundleFile::WorkflowTraces,
                    BundleFile::RecentEvents,
                    BundleFile::RedactionReport,
                ],
                checks: vec![
                    "manifest_valid",
                    "version_compatible",
                    "redaction_report_valid",
                    "no_secrets_leaked",
                    "workflow_schema_compatible",
                    "workflow_evidence_present",
                    "workflow_steps_valid",
                    "workflow_order_valid",
                    "workflow_timing_valid",
                    "workflow_no_raw_output",
                    "files_complete",
                ],
                description: "Validates recorded workflow step identities, order, timing, redaction, schema compatibility, and required evidence without re-executing effects",
            },
        }
    }

    /// Canonical CLI `--mode` flag value for this replay mode.
    #[must_use]
    pub const fn cli_flag_value(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Rules => "rules",
            Self::WorkflowTrace => "workflow",
        }
    }

    /// All CLI `--mode` flag values accepted for this replay mode.
    #[must_use]
    pub const fn cli_aliases(self) -> &'static [&'static str] {
        match self {
            Self::Policy => &["policy"],
            Self::Rules => &["rules"],
            Self::WorkflowTrace => &["workflow", "workflow_trace"],
        }
    }

    /// All replay modes runnable by the current build (`crash::ReplayMode`).
    #[must_use]
    pub const fn supported_by_build() -> &'static [BundleReplayMode] {
        &[Self::Policy, Self::Rules, Self::WorkflowTrace]
    }

    /// All defined replay modes (reconciled with [`Self::supported_by_build`]).
    #[must_use]
    pub const fn all() -> &'static [BundleReplayMode] {
        Self::supported_by_build()
    }
}

// ───────────────────────────────────────────────────────────────────────────
// README generation
// ───────────────────────────────────────────────────────────────────────────

/// Generate a human-readable README.md for an incident bundle.
///
/// The README explains what the bundle contains, how to replay it,
/// and confirms that secrets have been redacted.
#[must_use]
pub fn generate_bundle_readme(manifest: &IncidentManifest) -> String {
    let mut out = String::with_capacity(1024);

    out.push_str("# ft Incident Bundle\n\n");
    out.push_str(&format!(
        "**Kind:** {}  \n**Created:** {}  \n**ft version:** {}  \n**Format version:** {}  \n\n",
        manifest.kind, manifest.created_at, manifest.wa_version, manifest.format_version,
    ));

    out.push_str("## Contents\n\n");
    out.push_str("| File | Size | Redacted |\n");
    out.push_str("|------|------|----------|\n");
    for entry in &manifest.files {
        let size_display = if entry.size_bytes < 1024 {
            format!("{} B", entry.size_bytes)
        } else {
            format!("{:.1} KiB", entry.size_bytes as f64 / 1024.0)
        };
        let redacted = if entry.redacted { "yes" } else { "no" };
        out.push_str(&format!(
            "| {} | {} | {} |\n",
            entry.name, size_display, redacted
        ));
    }
    out.push('\n');

    if let Some(ref summary) = manifest.redaction_summary {
        out.push_str(&format!(
            "**Redaction:** {} secret(s) redacted across {} file(s).  \n",
            summary.total_redactions, summary.files_with_redactions,
        ));
        out.push_str("All secrets have been replaced with `[REDACTED]` markers.\n\n");
    } else {
        out.push_str("**Redaction:** No secrets detected.\n\n");
    }

    out.push_str(&format!(
        "**Privacy budget:** {} (max {} total, {} per file)\n\n",
        manifest.privacy_budget.tier,
        format_bytes(manifest.privacy_budget.max_total_bytes),
        format_bytes(manifest.privacy_budget.max_bytes_per_file),
    ));

    out.push_str("## Replay\n\n");
    out.push_str("Validate this bundle using:\n\n");
    out.push_str("```bash\n");
    for mode in BundleReplayMode::supported_by_build() {
        let comment = match mode {
            BundleReplayMode::Policy => "check consistency + redaction",
            BundleReplayMode::Rules => "check event structure",
            BundleReplayMode::WorkflowTrace => "check workflow trace steps, timing, and schema",
        };
        out.push_str(&format!(
            "ft reproduce replay <bundle-dir> --mode {:<8} # {comment}\n",
            mode.cli_flag_value()
        ));
    }
    out.push_str("```\n\n");

    out.push_str("## Safety\n\n");
    out.push_str(
        "Review the bundle contents and `redaction_report.json` before sharing. \
         Automatic secret detection can miss sensitive data.\n\n",
    );

    out.push_str("--- generated by frankenterm-core ---\n");
    out
}

/// Format a byte count for human display.
fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KiB", bytes / 1024)
    } else {
        format!("{} MiB", bytes / (1024 * 1024))
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // --- Format version ---

    #[test]
    fn format_version_display() {
        assert_eq!(CURRENT_FORMAT_VERSION.to_string(), "1.0");
        let v = BundleFormatVersion { major: 2, minor: 3 };
        assert_eq!(v.to_string(), "2.3");
    }

    #[test]
    fn format_version_same_version_is_compatible() {
        let v = BundleFormatVersion { major: 1, minor: 0 };
        assert!(v.check_compatibility(&v).is_ok());
    }

    #[test]
    fn format_version_older_minor_is_compatible() {
        let reader = BundleFormatVersion { major: 1, minor: 2 };
        let bundle = BundleFormatVersion { major: 1, minor: 1 };
        assert!(reader.check_compatibility(&bundle).is_ok());
    }

    #[test]
    fn format_version_newer_minor_returns_warning() {
        let reader = BundleFormatVersion { major: 1, minor: 0 };
        let bundle = BundleFormatVersion { major: 1, minor: 3 };
        let err = reader.check_compatibility(&bundle).unwrap_err();
        assert!(matches!(err, BundleVersionError::NewerMinor { .. }));
    }

    #[test]
    fn format_version_different_major_is_incompatible() {
        let reader = BundleFormatVersion { major: 1, minor: 0 };
        let bundle = BundleFormatVersion { major: 2, minor: 0 };
        let err = reader.check_compatibility(&bundle).unwrap_err();
        assert!(matches!(err, BundleVersionError::IncompatibleMajor { .. }));
    }

    #[test]
    fn format_version_is_compatible_with() {
        let a = BundleFormatVersion { major: 1, minor: 0 };
        let b = BundleFormatVersion { major: 1, minor: 5 };
        let c = BundleFormatVersion { major: 2, minor: 0 };
        assert!(a.is_compatible_with(&b));
        assert!(!a.is_compatible_with(&c));
    }

    #[test]
    fn format_version_roundtrip_serde() {
        let v = BundleFormatVersion { major: 1, minor: 2 };
        let json = serde_json::to_string(&v).unwrap();
        let parsed: BundleFormatVersion = serde_json::from_str(&json).unwrap();
        assert_eq!(v, parsed);
    }

    // --- Privacy budget ---

    #[test]
    fn default_budget_is_valid() {
        assert!(PrivacyBudget::default().validate().is_ok());
    }

    #[test]
    fn strict_budget_is_valid() {
        assert!(PrivacyBudget::strict().validate().is_ok());
    }

    #[test]
    fn verbose_budget_is_valid() {
        assert!(PrivacyBudget::verbose().validate().is_ok());
    }

    #[test]
    fn budget_file_exceeds_total_is_invalid() {
        let budget = PrivacyBudget {
            max_bytes_per_file: PrivacyBudget::default().max_total_bytes + 1,
            ..Default::default()
        };
        let err = budget.validate().unwrap_err();
        assert!(matches!(err, PrivacyBudgetError::FileExceedsTotal { .. }));
    }

    #[test]
    fn budget_zero_total_is_invalid() {
        let budget = PrivacyBudget {
            max_total_bytes: 0,
            max_bytes_per_file: 0,
            ..Default::default()
        };
        let err = budget.validate().unwrap_err();
        assert!(matches!(err, PrivacyBudgetError::ZeroLimit { .. }));
    }

    #[test]
    fn budget_would_exceed_total() {
        let budget = PrivacyBudget::default();
        assert!(!budget.would_exceed_total(0, 100));
        assert!(budget.would_exceed_total(budget.max_total_bytes, 1));
        assert!(budget.would_exceed_total(budget.max_total_bytes - 10, 20));
    }

    #[test]
    fn budget_truncate_file_content() {
        let budget = PrivacyBudget {
            max_bytes_per_file: 50,
            ..PrivacyBudget::default()
        };
        let short = "hello";
        assert_eq!(budget.truncate_file_content(short), short);

        let long = "a".repeat(100);
        let truncated = budget.truncate_file_content(&long);
        // Per ft-cw0j3 fix: output must be at-or-below the limit,
        // not just within marker-overhead slack.
        assert!(
            truncated.len() <= 50,
            "truncated length {} must not exceed max_bytes_per_file (50)",
            truncated.len()
        );
        assert!(truncated.contains("truncated"));
    }

    /// ft-cw0j3 regression guard: large content/limit numbers expand
    /// the marker beyond the previously hard-coded 40-byte reservation,
    /// causing the output to exceed max_bytes_per_file by 6-11 bytes.
    /// The fix computes marker length first.
    #[test]
    fn budget_truncate_file_content_respects_limit_with_large_numbers() {
        let budget = PrivacyBudget {
            max_bytes_per_file: 1000,
            ..PrivacyBudget::default()
        };
        // 10MB content → 8-digit content.len() + 4-digit limit
        // produces a ~46-byte marker. Old code reserved 40, so
        // output was 960 + 46 = 1006 (over the 1000 limit).
        let huge = "x".repeat(10_000_000);
        let truncated = budget.truncate_file_content(&huge);
        assert!(
            truncated.len() <= budget.max_bytes_per_file,
            "truncated len {} must not exceed max_bytes_per_file ({})",
            truncated.len(),
            budget.max_bytes_per_file
        );
        // Marker still present — we didn't truncate it away.
        assert!(truncated.contains("truncated"));
    }

    /// ft-cw0j3 boundary case: pathological tiny budget where the
    /// marker alone would exceed the limit. Output must still respect
    /// the budget — the marker gets clipped if necessary.
    #[test]
    fn budget_truncate_file_content_respects_limit_with_tiny_budget() {
        let budget = PrivacyBudget {
            max_bytes_per_file: 20,
            ..PrivacyBudget::default()
        };
        let content = "a".repeat(100);
        let truncated = budget.truncate_file_content(&content);
        assert!(
            truncated.len() <= 20,
            "truncated len {} exceeds tiny budget 20",
            truncated.len()
        );
    }

    #[test]
    fn budget_truncate_excerpt() {
        let budget = PrivacyBudget {
            max_output_excerpt_len: 10,
            ..PrivacyBudget::default()
        };
        assert_eq!(budget.truncate_excerpt("short"), "short");
        // Per ft-6j9ig fix: result must fit within the documented
        // limit (10 chars total including the "..." marker). Was
        // previously "this is a ..." (13 chars — exceeding by 3).
        let truncated = budget.truncate_excerpt("this is a longer text");
        assert_eq!(truncated, "this is...");
        assert_eq!(truncated.chars().count(), 10);
    }

    /// ft-6j9ig regression guard: truncate_excerpt must not exceed
    /// max_output_excerpt_len. Previously appended "..." after
    /// taking max_output_excerpt_len chars, overflowing by 3.
    #[test]
    fn budget_truncate_excerpt_respects_limit() {
        for limit in [10, 50, 80, 100, 1000] {
            let budget = PrivacyBudget {
                max_output_excerpt_len: limit,
                ..PrivacyBudget::default()
            };
            let long = "x".repeat(2000);
            let truncated = budget.truncate_excerpt(&long);
            assert!(
                truncated.chars().count() <= limit,
                "limit={limit}: truncated chars().count()={} exceeds",
                truncated.chars().count()
            );
        }
    }

    #[test]
    fn budget_truncate_excerpt_handles_tiny_limit() {
        // Pathological: limit < 3 (the marker length). Output must
        // still respect the limit even if the marker has to clip.
        let budget = PrivacyBudget {
            max_output_excerpt_len: 2,
            ..PrivacyBudget::default()
        };
        let truncated = budget.truncate_excerpt("a much longer text");
        assert!(
            truncated.chars().count() <= 2,
            "limit=2: truncated chars={}",
            truncated.chars().count()
        );
    }

    #[test]
    fn budget_roundtrip_serde() {
        let budget = PrivacyBudget::strict();
        let json = serde_json::to_string(&budget).unwrap();
        let parsed: PrivacyBudget = serde_json::from_str(&json).unwrap();
        assert_eq!(budget, parsed);
    }

    #[test]
    fn strict_budget_is_more_restrictive_than_default() {
        let strict = PrivacyBudget::strict();
        let default = PrivacyBudget::default();
        assert!(strict.max_total_bytes < default.max_total_bytes);
        assert!(strict.max_bytes_per_file < default.max_bytes_per_file);
        assert!(strict.max_lines_per_log < default.max_lines_per_log);
        assert!(!strict.include_recent_events);
    }

    #[test]
    fn verbose_budget_is_more_permissive_than_default() {
        let verbose = PrivacyBudget::verbose();
        let default = PrivacyBudget::default();
        assert!(verbose.max_total_bytes > default.max_total_bytes);
        assert!(verbose.max_bytes_per_file > default.max_bytes_per_file);
        assert!(verbose.max_recent_events > default.max_recent_events);
    }

    // --- Bundle file layout ---

    #[test]
    fn bundle_file_filenames_are_unique() {
        let names: Vec<&str> = BundleFile::all().iter().map(|f| f.filename()).collect();
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(names.len(), unique.len());
    }

    #[test]
    fn required_files_are_always_applicable() {
        for file in BundleFile::all() {
            if file.is_required() {
                assert!(file.applies_to_kind(IncidentKind::Crash));
                assert!(file.applies_to_kind(IncidentKind::Manual));
            }
        }
    }

    #[test]
    fn crash_files_only_apply_to_crash_kind() {
        assert!(BundleFile::CrashReport.applies_to_kind(IncidentKind::Crash));
        assert!(!BundleFile::CrashReport.applies_to_kind(IncidentKind::Manual));
        assert!(BundleFile::CrashManifest.applies_to_kind(IncidentKind::Crash));
        assert!(!BundleFile::CrashManifest.applies_to_kind(IncidentKind::Manual));
    }

    #[test]
    fn expected_for_crash_includes_crash_files() {
        let expected = BundleFile::expected_for_kind(IncidentKind::Crash);
        assert!(expected.contains(&BundleFile::CrashReport));
        assert!(expected.contains(&BundleFile::CrashManifest));
        assert!(expected.contains(&BundleFile::Manifest));
    }

    #[test]
    fn expected_for_manual_excludes_crash_files() {
        let expected = BundleFile::expected_for_kind(IncidentKind::Manual);
        assert!(!expected.contains(&BundleFile::CrashReport));
        assert!(!expected.contains(&BundleFile::CrashManifest));
        assert!(expected.contains(&BundleFile::Manifest));
    }

    #[test]
    fn bundle_dirname_format() {
        let name = bundle_dirname(IncidentKind::Crash, "20260206_183000");
        assert_eq!(name, "wa_incident_crash_20260206_183000");

        let name = bundle_dirname(IncidentKind::Manual, "20260101_120000");
        assert_eq!(name, "wa_incident_manual_20260101_120000");
    }

    // --- Manifest ---

    #[test]
    fn manifest_roundtrip_serde() {
        let manifest = sample_manifest();
        let json = serde_json::to_string_pretty(&manifest).unwrap();
        let parsed: IncidentManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.format_version, manifest.format_version);
        assert_eq!(parsed.kind, manifest.kind);
        assert_eq!(parsed.files.len(), manifest.files.len());
    }

    #[test]
    fn manifest_includes_format_version() {
        let manifest = sample_manifest();
        let json = serde_json::to_string(&manifest).unwrap();
        assert!(json.contains("\"format_version\""));
        assert!(json.contains("\"major\":1"));
    }

    #[test]
    fn privacy_budget_summary_from_default() {
        let summary = PrivacyBudgetSummary::from(&PrivacyBudget::default());
        assert_eq!(summary.tier, "default");
        assert!(summary.includes_events);
    }

    #[test]
    fn privacy_budget_summary_from_strict() {
        let summary = PrivacyBudgetSummary::from(&PrivacyBudget::strict());
        assert_eq!(summary.tier, "strict");
        assert!(!summary.includes_events);
    }

    #[test]
    fn privacy_budget_summary_from_verbose() {
        let summary = PrivacyBudgetSummary::from(&PrivacyBudget::verbose());
        assert_eq!(summary.tier, "verbose");
        assert!(summary.includes_events);
    }

    #[test]
    fn privacy_budget_summary_custom() {
        let budget = PrivacyBudget {
            max_total_bytes: 42,
            max_bytes_per_file: 10,
            ..Default::default()
        };
        let summary = PrivacyBudgetSummary::from(&budget);
        assert_eq!(summary.tier, "custom");
    }

    // --- Evidence lifecycle ---

    #[test]
    fn evidence_lifecycle_plans_inventory_actions() {
        let policy = EvidenceLifecyclePolicy {
            now_ms: 1_000,
            default_retention_ms: 100,
            fixture_retention_ms: 500,
            max_fixture_bytes: 64,
        };
        let budget = PrivacyBudget {
            max_bytes_per_file: 64,
            ..PrivacyBudget::default()
        };
        let inventory = vec![
            evidence_entry("retain-default-expiry", EvidenceArtifactKind::Receipt, 16)
                .with_minimized(true),
            evidence_entry("fixture-ok", EvidenceArtifactKind::PaneOutput, 16)
                .with_redacted(true)
                .with_minimized(true)
                .with_fixture_candidate(true),
            evidence_entry("raw-fixture", EvidenceArtifactKind::PaneOutput, 16)
                .with_minimized(true)
                .with_fixture_candidate(true),
            evidence_entry("needs-minimize", EvidenceArtifactKind::EventLog, 16),
            evidence_entry("expired", EvidenceArtifactKind::DerivedStore, 16)
                .with_minimized(true)
                .with_expires_at_ms(Some(999)),
            evidence_entry("held-expired", EvidenceArtifactKind::IncidentBundle, 16)
                .with_minimized(true)
                .with_expires_at_ms(Some(900))
                .with_hold_until_ms(Some(2_000)),
            evidence_entry("large-fixture", EvidenceArtifactKind::PaneOutput, 65)
                .with_redacted(true)
                .with_minimized(true)
                .with_fixture_candidate(true),
        ];

        let receipt = plan_evidence_lifecycle(&inventory, &policy, &budget);

        assert_eq!(receipt.promote_count, 1);
        assert_eq!(receipt.refused_promotion_count, 2);
        assert_eq!(receipt.minimize_count, 1);
        assert_eq!(receipt.hold_count, 1);
        assert_eq!(receipt.expire_count, 1);
        assert_eq!(
            lifecycle_decision(&receipt, "fixture-ok").action,
            EvidenceLifecycleAction::PromoteToFixture
        );
        assert_eq!(
            lifecycle_decision(&receipt, "fixture-ok").effective_expires_at_ms,
            Some(1_500)
        );
        assert_eq!(
            lifecycle_decision(&receipt, "raw-fixture").reason,
            EvidenceLifecycleReason::PromotionRequiresRedaction
        );
        assert_eq!(
            lifecycle_decision(&receipt, "large-fixture").reason,
            EvidenceLifecycleReason::PromotionTooLarge
        );
        assert_eq!(
            lifecycle_decision(&receipt, "held-expired").action,
            EvidenceLifecycleAction::Hold
        );
        assert_eq!(
            lifecycle_decision(&receipt, "expired").action,
            EvidenceLifecycleAction::Expire
        );
        assert_eq!(
            lifecycle_decision(&receipt, "retain-default-expiry").reason,
            EvidenceLifecycleReason::DefaultExpiryAssigned
        );
        assert_eq!(
            lifecycle_decision(&receipt, "retain-default-expiry").effective_expires_at_ms,
            Some(1_100)
        );
    }

    #[test]
    fn evidence_lifecycle_receipt_id_is_inventory_order_independent() {
        let policy = EvidenceLifecyclePolicy {
            now_ms: 10,
            ..EvidenceLifecyclePolicy::default()
        };
        let budget = PrivacyBudget::strict();
        let first = vec![
            evidence_entry("b", EvidenceArtifactKind::Receipt, 8).with_minimized(true),
            evidence_entry("a", EvidenceArtifactKind::PaneOutput, 8)
                .with_redacted(true)
                .with_minimized(true)
                .with_fixture_candidate(true),
        ];
        let second = vec![first[1].clone(), first[0].clone()];

        let receipt_a = plan_evidence_lifecycle(&first, &policy, &budget);
        let receipt_b = plan_evidence_lifecycle(&second, &policy, &budget);

        assert_eq!(receipt_a.decisions, receipt_b.decisions);
        assert_eq!(receipt_a.receipt_id, receipt_b.receipt_id);
        assert!(receipt_a.receipt_id.starts_with("evidence:lifecycle:"));
    }

    #[test]
    fn evidence_lifecycle_receipt_id_frames_free_text_fields() {
        fn decision(evidence_id: impl Into<String>) -> EvidenceLifecycleDecision {
            EvidenceLifecycleDecision {
                evidence_id: evidence_id.into(),
                kind: EvidenceArtifactKind::Receipt,
                action: EvidenceLifecycleAction::Retain,
                reason: EvidenceLifecycleReason::WithinPolicy,
                effective_expires_at_ms: None,
            }
        }

        fn receipt(decisions: Vec<EvidenceLifecycleDecision>) -> EvidenceLifecycleReceipt {
            EvidenceLifecycleReceipt {
                contract_id: EVIDENCE_LIFECYCLE_CONTRACT_ID.to_string(),
                schema_version: EVIDENCE_LIFECYCLE_SCHEMA_VERSION,
                generated_at_ms: 10,
                receipt_id: String::new(),
                decisions,
                minimize_count: 0,
                promote_count: 0,
                refused_promotion_count: 0,
                hold_count: 0,
                expire_count: 0,
            }
        }

        let two_decisions = receipt(vec![decision("a"), decision("b")]);
        let delimiter_injected_evidence_id = format!(
            "a|{}|{}|{}|\nb",
            EvidenceArtifactKind::Receipt.as_str(),
            EvidenceLifecycleAction::Retain.as_str(),
            EvidenceLifecycleReason::WithinPolicy.as_str()
        );
        let one_decision = receipt(vec![decision(delimiter_injected_evidence_id)]);

        assert_ne!(two_decisions.decisions, one_decision.decisions);
        assert_ne!(
            two_decisions.compute_receipt_id(),
            one_decision.compute_receipt_id()
        );
    }

    #[test]
    fn evidence_lifecycle_receipt_roundtrips_json() {
        let policy = EvidenceLifecyclePolicy {
            now_ms: 42,
            ..EvidenceLifecyclePolicy::default()
        };
        let budget = PrivacyBudget::strict();
        let inventory = vec![
            evidence_entry("fixture", EvidenceArtifactKind::Fixture, 8)
                .with_redacted(true)
                .with_minimized(true)
                .with_fixture_candidate(true),
        ];
        let receipt = plan_evidence_lifecycle(&inventory, &policy, &budget);

        let json = serde_json::to_string(&receipt).unwrap();
        let parsed: EvidenceLifecycleReceipt = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed, receipt);
    }

    // --- Replay modes ---

    #[test]
    fn replay_mode_display() {
        assert_eq!(BundleReplayMode::Policy.to_string(), "policy");
        assert_eq!(BundleReplayMode::Rules.to_string(), "rules");
        assert_eq!(
            BundleReplayMode::WorkflowTrace.to_string(),
            "workflow_trace"
        );
    }

    #[test]
    fn replay_mode_roundtrip_serde() {
        for mode in BundleReplayMode::all() {
            let json = serde_json::to_string(mode).unwrap();
            let parsed: BundleReplayMode = serde_json::from_str(&json).unwrap();
            assert_eq!(*mode, parsed);
        }
    }

    #[test]
    fn policy_contract_requires_manifest() {
        let contract = BundleReplayMode::Policy.contract();
        assert!(contract.required_files.contains(&BundleFile::Manifest));
        assert!(contract.checks.contains(&"no_secrets_leaked"));
        assert!(contract.checks.contains(&"version_compatible"));
    }

    #[test]
    fn rules_contract_checks_events() {
        let contract = BundleReplayMode::Rules.contract();
        assert!(contract.checks.contains(&"events_structure_valid"));
        assert!(contract.checks.contains(&"events_text_bounded"));
    }

    #[test]
    fn workflow_contract_checks_steps_and_timing() {
        let contract = BundleReplayMode::WorkflowTrace.contract();
        assert!(contract.checks.contains(&"workflow_steps_valid"));
        assert!(contract.checks.contains(&"workflow_timing_valid"));
        assert!(contract.checks.contains(&"workflow_no_raw_output"));
    }

    #[test]
    fn all_replay_modes_have_manifest_check() {
        for mode in BundleReplayMode::all() {
            let contract = mode.contract();
            assert!(
                contract.checks.contains(&"manifest_valid"),
                "{mode} missing manifest_valid check"
            );
        }
    }

    #[test]
    fn all_replay_modes_have_secret_leak_check() {
        for mode in BundleReplayMode::all() {
            let contract = mode.contract();
            assert!(
                contract.checks.contains(&"no_secrets_leaked"),
                "{mode} missing no_secrets_leaked check"
            );
        }
    }

    #[test]
    fn all_replay_modes_have_version_check() {
        for mode in BundleReplayMode::all() {
            let contract = mode.contract();
            assert!(
                contract.checks.contains(&"version_compatible"),
                "{mode} missing version_compatible check"
            );
        }
    }

    // --- README generation ---

    #[test]
    fn readme_contains_bundle_metadata() {
        let manifest = sample_manifest();
        let readme = generate_bundle_readme(&manifest);
        assert!(readme.contains("ft Incident Bundle"));
        assert!(readme.contains("crash"));
        assert!(readme.contains("0.1.0-test"));
        assert!(readme.contains("1.0"));
    }

    #[test]
    fn readme_contains_file_table() {
        let manifest = sample_manifest();
        let readme = generate_bundle_readme(&manifest);
        assert!(readme.contains("incident_manifest.json"));
        assert!(readme.contains("crash_report.json"));
        assert!(readme.contains("| File |"));
    }

    #[test]
    fn readme_contains_replay_instructions() {
        let manifest = sample_manifest();
        let readme = generate_bundle_readme(&manifest);
        assert!(readme.contains("ft reproduce"));
        for mode in BundleReplayMode::supported_by_build() {
            let flag = format!("--mode {}", mode.cli_flag_value());
            assert!(
                readme.contains(&flag),
                "README must advertise build-supported replay mode {flag}"
            );
        }
    }

    #[test]
    fn bundle_replay_mode_inventory_matches_crash_replay_modes() {
        let bundle_modes = BundleReplayMode::all();
        assert_eq!(bundle_modes, BundleReplayMode::supported_by_build());
        let crash_modes = crate::crash::ReplayMode::all();
        assert_eq!(bundle_modes.len(), crash_modes.len());
        for (bundle_mode, crash_mode) in bundle_modes.iter().zip(crash_modes.iter()) {
            assert_eq!(crash_mode.to_bundle_mode(), *bundle_mode);
            assert_eq!(
                crate::crash::ReplayMode::from_bundle_mode(*bundle_mode),
                *crash_mode
            );
            for alias in bundle_mode.cli_aliases() {
                assert_eq!(
                    crate::crash::ReplayMode::parse_cli(alias),
                    Some(*crash_mode),
                    "CLI alias `{alias}` must parse to {crash_mode:?}"
                );
            }
        }
    }

    #[test]
    fn readme_mentions_redaction() {
        let manifest = sample_manifest();
        let readme = generate_bundle_readme(&manifest);
        assert!(readme.contains("redact"));
    }

    #[test]
    fn readme_shows_privacy_budget() {
        let manifest = sample_manifest();
        let readme = generate_bundle_readme(&manifest);
        assert!(readme.contains("Privacy budget"));
        assert!(readme.contains("default"));
    }

    #[test]
    fn readme_with_no_redactions() {
        let mut manifest = sample_manifest();
        manifest.redaction_summary = None;
        let readme = generate_bundle_readme(&manifest);
        assert!(readme.contains("No secrets detected"));
    }

    // ── Batch: DarkBadger wa-1u90p.7.1 ──

    #[test]
    fn bundle_format_version_display() {
        let v = BundleFormatVersion { major: 1, minor: 0 };
        assert_eq!(format!("{}", v), "1.0");
    }

    #[test]
    fn bundle_format_version_serde_roundtrip() {
        let v = BundleFormatVersion { major: 2, minor: 3 };
        let json = serde_json::to_string(&v).unwrap();
        let back: BundleFormatVersion = serde_json::from_str(&json).unwrap();
        assert_eq!(v, back);
    }

    #[test]
    fn bundle_version_error_display_incompatible() {
        let err = BundleVersionError::IncompatibleMajor {
            reader_major: 1,
            bundle_major: 2,
        };
        let msg = format!("{}", err);
        assert!(msg.contains("incompatible"));
        assert!(msg.contains("1"));
        assert!(msg.contains("2"));
    }

    #[test]
    fn bundle_version_error_display_newer_minor() {
        let err = BundleVersionError::NewerMinor {
            reader_minor: 0,
            bundle_minor: 5,
        };
        let msg = format!("{}", err);
        assert!(msg.contains("newer"));
        assert!(msg.contains("5"));
    }

    #[test]
    fn bundle_file_hash_in_set() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(BundleFile::Manifest);
        set.insert(BundleFile::Readme);
        set.insert(BundleFile::Manifest);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn bundle_file_copy_semantics() {
        let a = BundleFile::CrashReport;
        let b = a; // Copy
        assert_eq!(a, b);
    }

    #[test]
    fn bundle_file_serde_snake_case() {
        assert_eq!(
            serde_json::to_string(&BundleFile::Manifest).unwrap(),
            "\"manifest\""
        );
        assert_eq!(
            serde_json::to_string(&BundleFile::HealthSnapshot).unwrap(),
            "\"health_snapshot\""
        );
        assert_eq!(
            serde_json::to_string(&BundleFile::DbMetadata).unwrap(),
            "\"db_metadata\""
        );
    }

    #[test]
    fn bundle_file_all_returns_ten() {
        assert_eq!(BundleFile::all().len(), 10);
    }

    #[test]
    fn privacy_budget_validate_file_exceeds_total() {
        let budget = PrivacyBudget {
            max_bytes_per_file: 2_000_000,
            max_total_bytes: 1_000_000,
            ..PrivacyBudget::default()
        };
        let result = budget.validate();
        assert!(
            matches!(&result, Err(PrivacyBudgetError::FileExceedsTotal { .. })),
            "expected FileExceedsTotal, got {result:?}"
        );
    }

    #[test]
    fn privacy_budget_validate_zero_total() {
        let budget = PrivacyBudget {
            max_total_bytes: 0,
            max_bytes_per_file: 0,
            ..PrivacyBudget::default()
        };
        let result = budget.validate();
        assert!(
            matches!(&result, Err(PrivacyBudgetError::ZeroLimit { .. })),
            "expected ZeroLimit, got {result:?}"
        );
        if let Err(PrivacyBudgetError::ZeroLimit { field }) = result {
            assert!(field.contains("total") || field.contains("file"));
        }
    }

    #[test]
    fn privacy_budget_would_exceed_total_boundary() {
        let budget = PrivacyBudget::default();
        let limit = budget.max_total_bytes;
        assert!(!budget.would_exceed_total(0, limit));
        assert!(budget.would_exceed_total(1, limit));
        assert!(budget.would_exceed_total(limit, 1));
    }

    #[test]
    fn privacy_budget_truncate_excerpt_within_limit() {
        let budget = PrivacyBudget::default();
        let short = "hello";
        assert_eq!(budget.truncate_excerpt(short), "hello");
    }

    #[test]
    fn privacy_budget_truncate_excerpt_over_limit() {
        let budget = PrivacyBudget {
            max_output_excerpt_len: 5,
            ..PrivacyBudget::default()
        };
        let long = "hello world this is a long string";
        let truncated = budget.truncate_excerpt(long);
        assert!(truncated.ends_with("..."));
        assert!(truncated.len() < long.len());
    }

    #[test]
    fn bundle_replay_mode_copy_semantics() {
        let a = BundleReplayMode::Policy;
        let b = a; // Copy
        assert_eq!(a, b);
    }

    #[test]
    fn redaction_summary_debug_clone_serde() {
        let rs = RedactionSummary {
            total_redactions: 7,
            files_with_redactions: 2,
        };
        let dbg = format!("{:?}", rs);
        assert!(dbg.contains("RedactionSummary"));
        let c = rs.clone();
        assert_eq!(c.total_redactions, 7);
        let json = serde_json::to_string(&rs).unwrap();
        let back: RedactionSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(back.total_redactions, 7);
        assert_eq!(back.files_with_redactions, 2);
    }

    #[test]
    fn bundle_file_entry_debug_clone_serde() {
        let entry = BundleFileEntry {
            name: "test.json".to_string(),
            size_bytes: 1024,
            redacted: true,
        };
        let dbg = format!("{:?}", entry);
        assert!(dbg.contains("BundleFileEntry"));
        let c = entry.clone();
        assert_eq!(c.name, "test.json");
        let json = serde_json::to_string(&entry).unwrap();
        let back: BundleFileEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.size_bytes, 1024);
        assert!(back.redacted);
    }

    // --- Helpers ---

    fn evidence_entry(
        evidence_id: &str,
        kind: EvidenceArtifactKind,
        size_bytes: u64,
    ) -> EvidenceInventoryEntry {
        EvidenceInventoryEntry {
            evidence_id: evidence_id.to_string(),
            kind,
            size_bytes,
            redacted: false,
            minimized: false,
            fixture_candidate: false,
            hold_until_ms: None,
            expires_at_ms: None,
        }
    }

    trait EvidenceEntryTestExt {
        fn with_redacted(self, redacted: bool) -> Self;
        fn with_minimized(self, minimized: bool) -> Self;
        fn with_fixture_candidate(self, fixture_candidate: bool) -> Self;
        fn with_hold_until_ms(self, hold_until_ms: Option<u64>) -> Self;
        fn with_expires_at_ms(self, expires_at_ms: Option<u64>) -> Self;
    }

    impl EvidenceEntryTestExt for EvidenceInventoryEntry {
        fn with_redacted(mut self, redacted: bool) -> Self {
            self.redacted = redacted;
            self
        }

        fn with_minimized(mut self, minimized: bool) -> Self {
            self.minimized = minimized;
            self
        }

        fn with_fixture_candidate(mut self, fixture_candidate: bool) -> Self {
            self.fixture_candidate = fixture_candidate;
            self
        }

        fn with_hold_until_ms(mut self, hold_until_ms: Option<u64>) -> Self {
            self.hold_until_ms = hold_until_ms;
            self
        }

        fn with_expires_at_ms(mut self, expires_at_ms: Option<u64>) -> Self {
            self.expires_at_ms = expires_at_ms;
            self
        }
    }

    fn lifecycle_decision<'a>(
        receipt: &'a EvidenceLifecycleReceipt,
        evidence_id: &str,
    ) -> &'a EvidenceLifecycleDecision {
        receipt
            .decisions
            .iter()
            .find(|decision| decision.evidence_id == evidence_id)
            .unwrap()
    }

    fn sample_manifest() -> IncidentManifest {
        IncidentManifest {
            format_version: CURRENT_FORMAT_VERSION,
            wa_version: "0.1.0-test".to_string(),
            kind: IncidentKind::Crash,
            created_at: "2026-02-06T18:30:00Z".to_string(),
            files: vec![
                BundleFileEntry {
                    name: "incident_manifest.json".to_string(),
                    size_bytes: 512,
                    redacted: false,
                },
                BundleFileEntry {
                    name: "crash_report.json".to_string(),
                    size_bytes: 2048,
                    redacted: true,
                },
            ],
            privacy_budget: PrivacyBudgetSummary::from(&PrivacyBudget::default()),
            total_size_bytes: 2560,
            redaction_summary: Some(RedactionSummary {
                total_redactions: 3,
                files_with_redactions: 1,
            }),
        }
    }
}
