//! Versioned portable VT differential fixture schema (`ft.vt-differential-fixture.v1`)
//! and build-profile unsafe/native dependency audit manifest (`ft.vt-profile-audit.v1`).
//!
//! This schema is intentionally free of host windowing, native text shaping,
//! Lua, SSH, SQLite, image decoding, and terminal-emulator runtime crates so
//! portable mux or VT consumers can load, verify, and replay real terminal
//! traces without linking any host stack.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Schema identifier for versioned portable VT differential fixture bundles.
pub const VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION: &str = "ft.vt-differential-fixture.v1";

/// Schema identifier for dependency/unsafe profile audit manifests.
pub const VT_PROFILE_AUDIT_SCHEMA_VERSION: &str = "ft.vt-profile-audit.v1";

/// Initial or resized terminal grid dimensions and bounded scrollback cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtGeometry {
    pub rows: usize,
    pub cols: usize,
    pub scrollback_limit: usize,
}

/// Ordered event fed into a VT engine during replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VtInputEvent {
    /// Raw byte stream chunk encoded as lowercase hex (exact lossless bytes)
    /// alongside a lossy human-readable preview for audit readability.
    Bytes {
        hex: String,
        #[serde(default)]
        preview: String,
    },
    /// Synchronous terminal resize.
    Resize { rows: usize, cols: usize },
    /// Capture a resident selection anchor at `(visible_row, col)` to verify
    /// anchor survival across subsequent resize/scroll operations.
    CaptureSelectionAnchor {
        anchor_id: String,
        visible_row: usize,
        col: usize,
    },
    /// Mid-stream checkpoint serialization + inert restore + live reactivation
    /// boundary. Replay before and after this boundary must produce an
    /// identical final state to uninterrupted replay.
    CheckpointBoundary { label: String },
}

/// Deterministic chunk-splitting strategy for testing fragmented escapes and
/// multi-byte UTF-8 boundary invariance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ChunkPlanSpec {
    /// Deliver each `Bytes` event in a single feed call.
    Whole,
    /// Deliver every byte individually (1 byte per feed call).
    SingleByte,
    /// Deliver fixed-size chunks of `size` bytes (minimum 1).
    Fixed { size: usize },
    /// Split at the specified byte offsets within each `Bytes` event.
    SplitAtOffsets { offsets: Vec<usize> },
}

impl ChunkPlanSpec {
    /// Deterministically partition `bytes` into non-empty slices according to
    /// this chunk plan. Empty input returns an empty vector.
    #[must_use]
    pub fn split_bytes<'a>(&self, bytes: &'a [u8]) -> Vec<&'a [u8]> {
        if bytes.is_empty() {
            return Vec::new();
        }
        match self {
            Self::Whole => vec![bytes],
            Self::SingleByte => bytes.chunks(1).collect(),
            Self::Fixed { size } => bytes.chunks((*size).max(1)).collect(),
            Self::SplitAtOffsets { offsets } => {
                let mut cuts: Vec<usize> = offsets
                    .iter()
                    .copied()
                    .filter(|&off| off > 0 && off < bytes.len())
                    .collect();
                cuts.sort_unstable();
                cuts.dedup();
                let mut out = Vec::with_capacity(cuts.len() + 1);
                let mut start = 0;
                for cut in cuts {
                    out.push(&bytes[start..cut]);
                    start = cut;
                }
                if start < bytes.len() {
                    out.push(&bytes[start..]);
                }
                out
            }
        }
    }

    /// Stable human-readable label for reporting.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Whole => "whole".to_owned(),
            Self::SingleByte => "single_byte".to_owned(),
            Self::Fixed { size } => format!("fixed_{}", (*size).max(1)),
            Self::SplitAtOffsets { offsets } => format!("split_offsets_{}", offsets.len()),
        }
    }
}

/// Selection query evaluated against the final terminal screen/scrollback state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionQuery {
    /// Linear (stream-order) selection across visible rows `[start_row..=end_row]`,
    /// joining soft-wrapped lines without synthetic newlines and handling wide
    /// cell boundaries cleanly.
    VisibleLinear {
        query_id: String,
        start_row: usize,
        start_col: usize,
        end_row: usize,
        end_col: usize,
    },
    /// Rectangular (block) selection across visible rows `[start_row..=end_row]`
    /// and columns `[start_col..=end_col]`.
    VisibleRectangular {
        query_id: String,
        start_row: usize,
        start_col: usize,
        end_row: usize,
        end_col: usize,
    },
    /// Linear selection indexed from the top of the retained scrollback buffer
    /// (physical row `0` is oldest retained row).
    ScrollbackLinear {
        query_id: String,
        phys_start_row: usize,
        start_col: usize,
        phys_end_row: usize,
        end_col: usize,
    },
    /// Resolve a previously captured `CaptureSelectionAnchor` after resizes.
    ResolveAnchor { query_id: String, anchor_id: String },
}

/// Observed output of one selection query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionResult {
    pub query_id: String,
    pub extracted_text: Option<String>,
    pub resolved_stable_row: Option<isize>,
    pub resolved_col: Option<usize>,
}

/// Portable representation of cell text attributes in an attribute run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtCellAttrs {
    pub intensity: String,
    pub underline: String,
    pub italic: bool,
    pub reverse: bool,
    pub strikethrough: bool,
    pub invisible: bool,
    pub blink: String,
    pub fg: String,
    pub bg: String,
    pub hyperlink_uri: Option<String>,
}

/// Contiguous run of visible cells sharing identical attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtCellRun {
    pub start_col: usize,
    pub text: String,
    pub widths: Vec<u8>,
    pub attrs: VtCellAttrs,
}

/// Normalized snapshot of one terminal row (viewport or scrollback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtRowSnapshot {
    pub wrapped: bool,
    pub line_bits: String,
    pub text: String,
    pub runs: Vec<VtCellRun>,
}

/// Normalized cursor position and presentation state (seqno omitted for
/// chunk-boundary invariance).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtCursorSnapshot {
    pub x: usize,
    pub y: i64,
    pub shape: String,
    pub visibility: String,
}

/// Scrollback state snapshot (retained row count, bounded tail window, and
/// canonical SHA-256 digest of all retained scrollback rows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtScrollbackSnapshot {
    pub retained_total_rows: usize,
    pub scrollback_only_rows: usize,
    pub window_rows: Vec<VtRowSnapshot>,
    pub all_scrollback_digest_hex: String,
}

/// Captured terminal replies written to the PTY output/egress channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtResponseSnapshot {
    pub bytes_hex: String,
    pub utf8_lossy: String,
    pub byte_len: usize,
    pub sha256_hex: String,
}

impl VtResponseSnapshot {
    /// Build a response snapshot from exact captured reply bytes.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            bytes_hex: hex::encode(bytes),
            utf8_lossy: String::from_utf8_lossy(bytes).into_owned(),
            byte_len: bytes.len(),
            sha256_hex: sha256_hex(bytes),
        }
    }
}

/// Normalized terminal mode snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtModesSnapshot {
    pub alt_screen_active: bool,
    pub title: String,
    pub entries: Vec<(String, String)>,
}

/// Complete canonical terminal state emitted by the host oracle adapter and
/// consumed by portable differential verifiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtCanonicalState {
    pub geometry: VtGeometry,
    pub visible_rows: Vec<VtRowSnapshot>,
    pub cursor: VtCursorSnapshot,
    pub scrollback: VtScrollbackSnapshot,
    pub selections: Vec<SelectionResult>,
    pub responses: VtResponseSnapshot,
    pub modes: VtModesSnapshot,
    /// Canonical SHA-256 hex digest over all fields above (computed with this
    /// field set to an empty string).
    pub state_digest_hex: String,
}

impl VtCanonicalState {
    /// Compute the deterministic canonical SHA-256 digest of this state.
    pub fn compute_digest_hex(&self) -> Result<String, serde_json::Error> {
        let mut normalized = self.clone();
        normalized.state_digest_hex.clear();
        let bytes = serde_json::to_vec(&normalized)?;
        Ok(sha256_hex(&bytes))
    }

    /// Populate `state_digest_hex` in place and return the digest.
    pub fn seal_digest(&mut self) -> Result<String, serde_json::Error> {
        let digest = self.compute_digest_hex()?;
        self.state_digest_hex.clone_from(&digest);
        Ok(digest)
    }
}

/// Semantic expectation status of one differential case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseDisposition {
    /// Semantics are defined and legacy oracle + portable fixture agree.
    DefinedMatch,
    /// Known, documented legacy-engine divergence retained with minimized
    /// discrepancy (analogous to `xfail.txt`).
    DocumentedDivergence,
    /// Explicitly unsupported capability/feature recorded in the denominator.
    Unsupported,
}

/// High-level test category for denominator breakdowns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VtCaseCategory {
    VttestRecorded,
    EsctestDocumentedDivergence,
    FragmentedEscapes,
    WideAndCombining,
    ResizeReflow,
    AlternateScreen,
    SelectionExtraction,
    TerminalResponses,
    CheckpointRecovery,
}

/// `ddmin`-minimized discrepancy retained when a known divergence exists
/// between specification expectations and the legacy reference oracle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinimizedDiscrepancy {
    pub reference_case_id: String,
    pub original_input_bytes: usize,
    pub minimized_input_bytes: usize,
    pub minimized_input_hex: String,
    pub spec_expected: String,
    pub legacy_observed: String,
    pub reason: String,
}

/// One versioned VT differential fixture case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtDifferentialCase {
    pub case_id: String,
    pub category: VtCaseCategory,
    pub description: String,
    pub disposition: CaseDisposition,
    #[serde(default)]
    pub source_artifact: Option<String>,
    #[serde(default)]
    pub source_artifact_sha256_hex: Option<String>,
    pub initial_geometry: VtGeometry,
    pub events: Vec<VtInputEvent>,
    pub chunk_plans: Vec<ChunkPlanSpec>,
    pub selection_queries: Vec<SelectionQuery>,
    pub expected: VtCanonicalState,
    pub chunk_invariance_required: bool,
    pub checkpoint_recovery_required: bool,
    #[serde(default)]
    pub minimized_discrepancy: Option<MinimizedDiscrepancy>,
}

/// Documented unsupported capability or excluded public-suite item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedCorpusItem {
    pub item_id: String,
    pub suite: String,
    pub reason: String,
}

/// Documented known disagreement between the legacy engine and spec/xterm/DEC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownDisagreement {
    pub case_id: String,
    pub category: String,
    pub legacy_behavior: String,
    pub spec_behavior: String,
}

/// Full public-corpus + real-session denominator recorded inside the bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusDenominatorSummary {
    pub vttest_sessions: usize,
    pub vttest_total_screens: usize,
    pub vttest_pass: usize,
    pub vttest_xfail: usize,
    pub esctest_total_cases: usize,
    pub esctest_pass: usize,
    pub esctest_xfail: usize,
    pub pinned_public_total: usize,
    pub pinned_public_pass: usize,
    pub pinned_public_xfail: usize,
    pub real_session_cases: usize,
    pub unsupported_items: Vec<UnsupportedCorpusItem>,
    pub known_disagreements: Vec<KnownDisagreement>,
}

/// Measured unsafe-token and native/host dependency inventory for a build profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileDependencyAudit {
    pub schema_version: String,
    pub profile_name: String,
    pub root_package: String,
    pub forbids_unsafe_code: bool,
    pub workspace_unsafe_token_counts: Vec<(String, usize)>,
    pub forbidden_categories_absent: Vec<String>,
    pub native_or_host_dependency_paths: Vec<String>,
}

/// Top-level versioned portable VT differential fixture bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtFixtureBundle {
    pub schema_version: String,
    pub bundle_id: String,
    pub oracle_engine: String,
    pub oracle_version: String,
    pub description: String,
    pub denominator: CorpusDenominatorSummary,
    pub profile_audits: Vec<ProfileDependencyAudit>,
    pub cases: Vec<VtDifferentialCase>,
}

/// Compute lowercase hex SHA-256 digest of arbitrary bytes.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
