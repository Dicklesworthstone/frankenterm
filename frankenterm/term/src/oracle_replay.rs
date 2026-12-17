//! Host-only legacy terminal oracle replay adapter (`Dicklesworthstone/frankenterm#166`).
//!
//! Drives the real legacy [`Terminal`] implementation (keeping it explicitly
//! isolated on the host side while portable consumers depend solely on
//! `frankenterm-vt-fixtures`) to emit and verify versioned
//! `ft.vt-differential-fixture.v1` bundles containing:
//! - exact input byte streams, resizes, and checkpoint boundaries,
//! - canonical visible screen rows (text, cell widths, wrap & line bits, style runs),
//! - cursor position, shape, and visibility,
//! - bounded scrollback window plus full-scrollback SHA-256 digest,
//! - linear, rectangular, scrollback, and resize-surviving anchor selections,
//! - captured terminal replies (`DA1`, `DA2`, `DSR`, `CPR`, `DECRQM`, `DECRQSS`),
//! - chunk-boundary invariance across arbitrary byte splits,
//! - mid-stream `TerminalCheckpointV3` -> `InertTerminal` -> live recovery equivalence,
//! - `ddmin`-minimized discrepancies for documented legacy divergences.

use crate::color::ColorPalette;
use crate::config::GridEngine;
use crate::screen::{ScreenSelectionAnchor, SelectionAnchorCoordinate};
use crate::terminalstate::checkpoint::{TerminalCheckpointLimits, TerminalCheckpointV3};
use crate::{CellAttributes, Line, Terminal, TerminalConfiguration, TerminalSize};
use frankenterm_vt_fixtures::{
    diff_canonical_states, minimize_discrepancy_bytes, sha256_hex, CaseDisposition, ChunkPlanSpec,
    CorpusDenominatorSummary, KnownDisagreement, MinimizedDiscrepancy, ProfileDependencyAudit,
    SelectionQuery, SelectionResult, UnsupportedCorpusItem, VtCanonicalState, VtCaseCategory,
    VtCellAttrs, VtCellRun, VtCursorSnapshot, VtDifferentialCase, VtFixtureBundle, VtGeometry,
    VtInputEvent, VtModesSnapshot, VtResponseSnapshot, VtRowSnapshot, VtScrollbackSnapshot,
    VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION, VT_PROFILE_AUDIT_SCHEMA_VERSION,
};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum number of scrollback rows above the viewport serialized verbatim in
/// each fixture's `window_rows` (full scrollback is additionally pinned by
/// `all_scrollback_digest_hex`).
pub const ORACLE_SCROLLBACK_WINDOW: usize = 8;

/// Error returned by [`HostOracleReplayAdapter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OracleReplayError {
    InvalidHex { detail: String },
    Checkpoint { detail: String },
    WriterBarrierTimeout,
    ChunkInvarianceDivergence { chunk_plan: String, diff: String },
    CheckpointRecoveryDivergence { diff: String },
    Io { detail: String },
    VtrecParse { detail: String },
}

impl std::fmt::Display for OracleReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OracleReplayError::InvalidHex { detail } => {
                write!(f, "invalid hex payload: {}", detail)
            }
            OracleReplayError::Checkpoint { detail } => {
                write!(f, "checkpoint recovery failure: {}", detail)
            }
            OracleReplayError::WriterBarrierTimeout => {
                write!(
                    f,
                    "timed out waiting for legacy terminal reply writer barrier"
                )
            }
            OracleReplayError::ChunkInvarianceDivergence { chunk_plan, diff } => {
                write!(
                    f,
                    "chunk-boundary invariance diverged under '{}': {}",
                    chunk_plan, diff
                )
            }
            OracleReplayError::CheckpointRecoveryDivergence { diff } => {
                write!(
                    f,
                    "checkpoint recovery diverged from uninterrupted replay: {}",
                    diff
                )
            }
            OracleReplayError::Io { detail } => write!(f, "I/O error: {}", detail),
            OracleReplayError::VtrecParse { detail } => write!(f, "vtrec parse error: {}", detail),
        }
    }
}

impl std::error::Error for OracleReplayError {}

/// Result of auditing one [`VtDifferentialCase`] against the live legacy
/// terminal across every configured chunk plan and checkpoint recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleCaseAudit {
    pub case_id: String,
    pub chunk_plans_verified: Vec<String>,
    pub checkpoint_recovery_verified: bool,
    pub observed_state: VtCanonicalState,
    pub expected_match_diff: Option<String>,
}

#[derive(Debug)]
struct OracleTerminalConfig {
    scrollback: usize,
    grid_engine: GridEngine,
}

impl TerminalConfiguration for OracleTerminalConfig {
    fn scrollback_size(&self) -> usize {
        self.scrollback
    }

    fn grid_engine(&self) -> GridEngine {
        self.grid_engine
    }

    fn color_palette(&self) -> ColorPalette {
        ColorPalette::default()
    }
}

struct SharedReplyWriter {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl Write for SharedReplyWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Host-only adapter driving the real legacy `frankenterm-term` engine.
#[derive(Debug, Clone)]
pub struct HostOracleReplayAdapter {
    grid_engine: GridEngine,
    term_program: String,
    term_version: String,
}

impl Default for HostOracleReplayAdapter {
    fn default() -> Self {
        Self::new_legacy()
    }
}

impl HostOracleReplayAdapter {
    /// Construct an adapter pinned to the legacy `GridEngine::Legacy` reference.
    pub fn new_legacy() -> Self {
        Self {
            grid_engine: GridEngine::Legacy,
            term_program: "frankenterm-legacy-oracle".to_string(),
            term_version: "0.1.0".to_string(),
        }
    }

    /// Construct an adapter pinned to an explicit grid engine (e.g. `GridEngine::Page`
    /// for comparing against `GridEngine::Legacy`).
    pub fn with_grid_engine(grid_engine: GridEngine) -> Self {
        Self {
            grid_engine,
            term_program: "frankenterm-legacy-oracle".to_string(),
            term_version: "0.1.0".to_string(),
        }
    }

    /// Replay one sequence of [`VtInputEvent`]s through a fresh live [`Terminal`]
    /// using `chunk_plan` and optional real checkpoint capture/restore at every
    /// [`VtInputEvent::CheckpointBoundary`], then evaluate all `selection_queries`
    /// and return a sealed [`VtCanonicalState`].
    pub fn replay_events(
        &self,
        initial_geometry: VtGeometry,
        events: &[VtInputEvent],
        chunk_plan: &ChunkPlanSpec,
        selection_queries: &[SelectionQuery],
        execute_checkpoints: bool,
    ) -> Result<VtCanonicalState, OracleReplayError> {
        let config_concrete = Arc::new(OracleTerminalConfig {
            scrollback: initial_geometry.scrollback_limit,
            grid_engine: self.grid_engine,
        });
        let config: Arc<dyn TerminalConfiguration + Send + Sync> =
            Arc::clone(&config_concrete) as Arc<dyn TerminalConfiguration + Send + Sync>;
        let config_inert: Arc<dyn TerminalConfiguration> =
            Arc::clone(&config_concrete) as Arc<dyn TerminalConfiguration>;
        let reply_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let mut current_geom = initial_geometry;

        let mut terminal = Terminal::new(
            make_terminal_size(current_geom),
            Arc::clone(&config),
            &self.term_program,
            &self.term_version,
            Box::new(SharedReplyWriter {
                buf: Arc::clone(&reply_buf),
            }),
        );

        let mut anchors: BTreeMap<String, ScreenSelectionAnchor> = BTreeMap::new();

        for event in events {
            match event {
                VtInputEvent::Bytes { hex: hex_str, .. } => {
                    let raw =
                        hex::decode(hex_str).map_err(|err| OracleReplayError::InvalidHex {
                            detail: err.to_string(),
                        })?;
                    for chunk in chunk_plan.split_bytes(&raw) {
                        terminal.advance_bytes(chunk);
                    }
                }
                VtInputEvent::Resize { rows, cols } => {
                    current_geom.rows = *rows;
                    current_geom.cols = *cols;
                    terminal.resize(make_terminal_size(current_geom));
                }
                VtInputEvent::CaptureSelectionAnchor {
                    anchor_id,
                    visible_row,
                    col,
                } => {
                    let seqno = terminal.current_seqno();
                    let stable_row = {
                        let screen = terminal.screen();
                        let phys = screen.phys_row(*visible_row as i64);
                        screen.phys_to_stable_row_index(phys)
                    };
                    let coord = SelectionAnchorCoordinate {
                        row: stable_row,
                        column: Some(*col),
                    };
                    if let Some(token) = terminal
                        .screen_mut()
                        .capture_selection_anchor(seqno, [Some(coord), None, None])
                    {
                        anchors.insert(anchor_id.clone(), token);
                    }
                }
                VtInputEvent::CheckpointBoundary { label } => {
                    if execute_checkpoints {
                        drain_terminal_replies(&mut terminal)?;
                        let limits = TerminalCheckpointLimits::default();
                        let checkpoint = TerminalCheckpointV3::capture_with_limits(
                            &terminal, limits,
                        )
                        .map_err(|err| OracleReplayError::Checkpoint {
                            detail: format!("capture at '{}': {:?}", label, err),
                        })?;
                        let payload = checkpoint.to_canonical_json(limits).map_err(|err| {
                            OracleReplayError::Checkpoint {
                                detail: format!("encode at '{}': {:?}", label, err),
                            }
                        })?;
                        let decoded = TerminalCheckpointV3::decode_canonical_json(&payload, limits)
                            .map_err(|err| OracleReplayError::Checkpoint {
                                detail: format!("decode at '{}': {:?}", label, err),
                            })?;
                        let inert =
                            decoded
                                .restore_inert(Arc::clone(&config_inert))
                                .map_err(|err| OracleReplayError::Checkpoint {
                                    detail: format!("restore_inert at '{}': {:?}", label, err),
                                })?;
                        terminal = inert
                            .into_live(Box::new(SharedReplyWriter {
                                buf: Arc::clone(&reply_buf),
                            }))
                            .map_err(|failure| OracleReplayError::Checkpoint {
                                detail: format!("into_live at '{}': {:?}", label, failure.error()),
                            })?;
                        // Selection anchor tokens belong to the prior live screen instance.
                        anchors.clear();
                    }
                }
            }
        }

        drain_terminal_replies(&mut terminal)?;
        let replies = reply_buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        capture_canonical_state(
            &terminal,
            current_geom,
            &replies,
            selection_queries,
            &anchors,
        )
    }

    /// Audit a [`VtDifferentialCase`] across ALL declared chunk plans and (when
    /// configured) across checkpoint recovery, asserting identical final
    /// canonical states and comparing against `case.expected`.
    pub fn verify_case(
        &self,
        case: &VtDifferentialCase,
    ) -> Result<OracleCaseAudit, OracleReplayError> {
        let baseline = self.replay_events(
            case.initial_geometry,
            &case.events,
            &ChunkPlanSpec::Whole,
            &case.selection_queries,
            false,
        )?;

        let mut verified_plans = Vec::new();
        for plan in &case.chunk_plans {
            let observed = self.replay_events(
                case.initial_geometry,
                &case.events,
                plan,
                &case.selection_queries,
                false,
            )?;
            if case.chunk_invariance_required {
                if let Some(diff) = diff_canonical_states(&baseline, &observed) {
                    return Err(OracleReplayError::ChunkInvarianceDivergence {
                        chunk_plan: plan.label(),
                        diff,
                    });
                }
            }
            verified_plans.push(plan.label());
        }

        let has_checkpoint = case
            .events
            .iter()
            .any(|ev| matches!(ev, VtInputEvent::CheckpointBoundary { .. }));
        let mut checkpoint_verified = false;
        if case.checkpoint_recovery_required || has_checkpoint {
            let recovered = self.replay_events(
                case.initial_geometry,
                &case.events,
                &ChunkPlanSpec::Whole,
                &case.selection_queries,
                true,
            )?;
            if let Some(diff) = diff_canonical_states(&baseline, &recovered) {
                return Err(OracleReplayError::CheckpointRecoveryDivergence { diff });
            }
            // Also verify checkpoint recovery under SingleByte chunking so
            // fragmented escapes before AND after the checkpoint agree!
            let recovered_1b = self.replay_events(
                case.initial_geometry,
                &case.events,
                &ChunkPlanSpec::SingleByte,
                &case.selection_queries,
                true,
            )?;
            if let Some(diff) = diff_canonical_states(&baseline, &recovered_1b) {
                return Err(OracleReplayError::CheckpointRecoveryDivergence {
                    diff: format!("single_byte+checkpoint: {}", diff),
                });
            }
            checkpoint_verified = true;
        }

        let expected_match_diff = diff_canonical_states(&case.expected, &baseline);
        Ok(OracleCaseAudit {
            case_id: case.case_id.clone(),
            chunk_plans_verified: verified_plans,
            checkpoint_recovery_verified: checkpoint_verified,
            observed_state: baseline,
            expected_match_diff,
        })
    }

    /// Build the canonical real-session differential fixture bundle by executing
    /// every scenario through the live legacy `frankenterm-term` engine,
    /// proving chunk-boundary invariance and checkpoint-recovery equivalence,
    /// and running `ddmin` to retain minimized discrepancies for documented
    /// legacy divergences.
    pub fn build_real_sessions_bundle(&self) -> Result<VtFixtureBundle, OracleReplayError> {
        let mut cases = Vec::new();

        // 1. Fragmented escapes (CSI SGR, CUP, OSC 8 hyperlink, OSC 0 title, multi-byte UTF-8)
        //    split right inside escapes and codepoints + mid-stream checkpoint recovery.
        {
            let geom = VtGeometry {
                rows: 6,
                cols: 32,
                scrollback_limit: 16,
            };
            let part1 = concat!(
                "\x1b]0;OracleSession\x07",
                "\x1b[1;31mRedBold\x1b[0m ",
                "\x1b]8;;https://example.invalid/vt\x1b\\Link\x1b]8;;\x1b\\\r\n",
                "MidUTF8: \u{65e5}\u{672c}\u{8a9e}"
            )
            .as_bytes();
            let part2 = concat!(
                " \x1b[3;4mStyled\x1b[0m\r\n",
                "\x1b[5;3HPos(5,3)\x1b[7mInv\x1b[0m"
            )
            .as_bytes();
            let events = vec![
                VtInputEvent::Bytes {
                    hex: hex::encode(part1),
                    preview: "OSC0 title + SGR bold/red + OSC8 hyperlink + CJK".to_string(),
                },
                VtInputEvent::CheckpointBoundary {
                    label: "mid_fragmented_session".to_string(),
                },
                VtInputEvent::Bytes {
                    hex: hex::encode(part2),
                    preview: "italic/underline + CUP(5,3) + reverse video".to_string(),
                },
            ];
            let queries = vec![
                SelectionQuery::VisibleLinear {
                    query_id: "sel_hyperlink_line".to_string(),
                    start_row: 0,
                    start_col: 0,
                    end_row: 0,
                    end_col: 11,
                },
                SelectionQuery::VisibleLinear {
                    query_id: "sel_cjk_styled".to_string(),
                    start_row: 1,
                    start_col: 0,
                    end_row: 1,
                    end_col: 21,
                },
            ];
            let plans = vec![
                ChunkPlanSpec::Whole,
                ChunkPlanSpec::SingleByte,
                ChunkPlanSpec::Fixed { size: 2 },
                ChunkPlanSpec::SplitAtOffsets {
                    offsets: vec![1, 2, 5, 8, 19, 24, 33, 55, 62, 63, 66],
                },
            ];
            cases.push(self.emit_verified_case(
                "real-session/fragmented-escapes-csi-osc-utf8",
                VtCaseCategory::FragmentedEscapes,
                "Fragmented CSI/OSC0/OSC8/UTF-8 across arbitrary chunk cuts and mid-stream checkpoint recovery",
                CaseDisposition::DefinedMatch,
                None,
                None,
                geom,
                events,
                plans,
                queries,
                true,
                true,
                None,
            )?);
        }

        // 2. Wide CJK/emoji + combining marks + right-margin wide wrap + boundary selection.
        {
            let geom = VtGeometry {
                rows: 5,
                cols: 12,
                scrollback_limit: 16,
            };
            let part1 = "12345678901\u{6f22}e\u{0301}\r\n\u{1f480}skull a\u{0308}\r\n".as_bytes();
            let part2 = "end-\u{65e5}\u{672c}".as_bytes();
            let events = vec![
                VtInputEvent::Bytes {
                    hex: hex::encode(part1),
                    preview: "right-margin wide CJK wrap + combining acute + skull emoji + umlaut"
                        .to_string(),
                },
                VtInputEvent::CheckpointBoundary {
                    label: "after_wide_and_combining".to_string(),
                },
                VtInputEvent::Bytes {
                    hex: hex::encode(part2),
                    preview: "post-checkpoint wide CJK tail".to_string(),
                },
            ];
            let queries = vec![
                SelectionQuery::VisibleLinear {
                    query_id: "sel_wide_wrapped_join".to_string(),
                    start_row: 0,
                    start_col: 9,
                    end_row: 1,
                    end_col: 2,
                },
                SelectionQuery::VisibleLinear {
                    query_id: "sel_emoji_mid_cell_skip".to_string(),
                    start_row: 2,
                    start_col: 1,
                    end_row: 2,
                    end_col: 6,
                },
                SelectionQuery::VisibleLinear {
                    query_id: "sel_emoji_inclusive".to_string(),
                    start_row: 2,
                    start_col: 0,
                    end_row: 2,
                    end_col: 6,
                },
            ];
            let plans = vec![
                ChunkPlanSpec::Whole,
                ChunkPlanSpec::SingleByte,
                ChunkPlanSpec::Fixed { size: 3 },
                ChunkPlanSpec::SplitAtOffsets {
                    offsets: vec![11, 12, 13, 15, 16, 19, 20],
                },
            ];
            cases.push(self.emit_verified_case(
                "real-session/wide-combining-and-margin-wrap",
                VtCaseCategory::WideAndCombining,
                "Double-width CJK/emoji, combining clusters, right-margin wide wrap, wide-cell selection boundaries, and checkpoint recovery",
                CaseDisposition::DefinedMatch,
                None,
                None,
                geom,
                events,
                plans,
                queries,
                true,
                true,
                None,
            )?);
        }

        // 3. Resize reflow + scrollback preservation + linear/rectangular/scrollback selection + selection anchor survival.
        {
            let geom = VtGeometry {
                rows: 4,
                cols: 12,
                scrollback_limit: 32,
            };
            let part1 = concat!(
                "scroll-01\r\n",
                "scroll-02\r\n",
                "scroll-03\r\n",
                "wrap-alpha-beta-gamma\r\n",
                "tail-row"
            )
            .as_bytes();
            let part2 = "-ok".as_bytes();
            let events = vec![
                VtInputEvent::Bytes {
                    hex: hex::encode(part1),
                    preview: "3 scrollback rows + soft-wrapped line + tail".to_string(),
                },
                VtInputEvent::CheckpointBoundary {
                    label: "before_resize_reflow".to_string(),
                },
                VtInputEvent::CaptureSelectionAnchor {
                    anchor_id: "wrapped_word_anchor".to_string(),
                    visible_row: 1,
                    col: 5,
                },
                VtInputEvent::Resize { rows: 4, cols: 24 },
                VtInputEvent::Bytes {
                    hex: hex::encode(part2),
                    preview: "post-resize append".to_string(),
                },
                VtInputEvent::Resize { rows: 5, cols: 16 },
            ];
            let queries = vec![
                SelectionQuery::ScrollbackLinear {
                    query_id: "sel_scrollback_oldest".to_string(),
                    phys_start_row: 0,
                    start_col: 0,
                    phys_end_row: 1,
                    end_col: 8,
                },
                SelectionQuery::VisibleLinear {
                    query_id: "sel_reflowed_visible".to_string(),
                    start_row: 0,
                    start_col: 0,
                    end_row: 3,
                    end_col: 10,
                },
                SelectionQuery::VisibleRectangular {
                    query_id: "sel_rect_block".to_string(),
                    start_row: 0,
                    start_col: 0,
                    end_row: 2,
                    end_col: 4,
                },
                SelectionQuery::ResolveAnchor {
                    query_id: "anchor_after_resize".to_string(),
                    anchor_id: "wrapped_word_anchor".to_string(),
                },
            ];
            let plans = vec![
                ChunkPlanSpec::Whole,
                ChunkPlanSpec::SingleByte,
                ChunkPlanSpec::Fixed { size: 5 },
            ];
            cases.push(self.emit_verified_case(
                "real-session/resize-reflow-scrollback-and-selection",
                VtCaseCategory::ResizeReflow,
                "Scrollback retention, checkpoint recovery, selection-anchor capture/resolve across 12->24->16 resize reflow, and linear/rectangular/scrollback selections",
                CaseDisposition::DefinedMatch,
                None,
                None,
                geom,
                events,
                plans,
                queries,
                true,
                true,
                None,
            )?);
        }

        // 4. Alternate screen (1049h / 1049l) save/restore with primary scrollback preservation.
        {
            let geom = VtGeometry {
                rows: 5,
                cols: 24,
                scrollback_limit: 16,
            };
            let part1 = concat!(
                "primary-line-1\r\n",
                "primary-line-2\r\n",
                "primary-line-3\r\n",
                "primary-line-4\r\n",
                "primary-line-5\r\n",
                "\x1b[32mPRIMARY_KEEP\x1b[0m",
                "\x1b[?1049h",
                "\x1b[2;3HALT_TUI_BODY"
            )
            .as_bytes();
            let part2 = concat!("\x1b[4;1HALT_STATUS", "\x1b[?1049l", "_AFTER").as_bytes();
            let events = vec![
                VtInputEvent::Bytes {
                    hex: hex::encode(part1),
                    preview: "primary scrollback + green text + 1049h alt-screen draw".to_string(),
                },
                VtInputEvent::CheckpointBoundary {
                    label: "inside_alt_screen".to_string(),
                },
                VtInputEvent::Bytes {
                    hex: hex::encode(part2),
                    preview: "alt-screen status + 1049l restore + primary append".to_string(),
                },
            ];
            let queries = vec![
                SelectionQuery::VisibleLinear {
                    query_id: "sel_restored_primary".to_string(),
                    start_row: 4,
                    start_col: 0,
                    end_row: 4,
                    end_col: 17,
                },
                SelectionQuery::ScrollbackLinear {
                    query_id: "sel_preserved_scrollback".to_string(),
                    phys_start_row: 0,
                    start_col: 0,
                    phys_end_row: 0,
                    end_col: 13,
                },
            ];
            let plans = vec![
                ChunkPlanSpec::Whole,
                ChunkPlanSpec::SingleByte,
                ChunkPlanSpec::Fixed { size: 4 },
            ];
            cases.push(self.emit_verified_case(
                "real-session/alt-screen-1049-checkpoint-and-restore",
                VtCaseCategory::AlternateScreen,
                "Primary scrollback + ESC[?1049h alt screen + checkpoint inside alt screen + ESC[?1049l restore",
                CaseDisposition::DefinedMatch,
                None,
                None,
                geom,
                events,
                plans,
                queries,
                true,
                true,
                None,
            )?);
        }

        // 5. Terminal queries & deterministic replies (DA1, DA2, DSR, CPR, DECRQM, DECRQSS).
        {
            let geom = VtGeometry {
                rows: 6,
                cols: 40,
                scrollback_limit: 8,
            };
            let part1 =
                concat!("\x1b[?2004h", "\x1b[3;7H", "\x1b[c", "\x1b[>c", "\x1b[5n").as_bytes();
            let part2 = concat!("\x1b[6n", "\x1b[?2004$p", "\x1bP$q\"p\x1b\\").as_bytes();
            let events = vec![
                VtInputEvent::Bytes {
                    hex: hex::encode(part1),
                    preview: "bracketed paste + CUP(3,7) + DA1 + DA2 + DSR".to_string(),
                },
                VtInputEvent::CheckpointBoundary {
                    label: "between_terminal_queries".to_string(),
                },
                VtInputEvent::Bytes {
                    hex: hex::encode(part2),
                    preview: "CPR + DECRQM(?2004) + DECRQSS(DECSCL)".to_string(),
                },
            ];
            let plans = vec![
                ChunkPlanSpec::Whole,
                ChunkPlanSpec::SingleByte,
                ChunkPlanSpec::Fixed { size: 2 },
            ];
            cases.push(self.emit_verified_case(
                "real-session/terminal-queries-and-responses",
                VtCaseCategory::TerminalResponses,
                "DA1, DA2, DSR, CPR, DECRQM, and DECRQSS replies verified byte-for-byte across chunking and checkpoint recovery",
                CaseDisposition::DefinedMatch,
                None,
                None,
                geom,
                events,
                plans,
                Vec::new(),
                true,
                true,
                None,
            )?);
        }

        // 6. Documented legacy divergence #1: `esctest/altscreen/1049-switches-to-a-blank-screen`
        //    Minimized live with `ddmin` over bytes!
        {
            let geom = VtGeometry {
                rows: 5,
                cols: 20,
                scrollback_limit: 8,
            };
            let original = b"noise\x1b[3;6Hkeep\x1b[?1049h".to_vec();
            let minimized = minimize_discrepancy_bytes(&original, |candidate| {
                // Discrepancy reproduces when the stream contains a non-home cursor
                // followed by 1049h and the legacy engine homes the cursor to (0, 0).
                let pos = match candidate.windows(8).position(|w| w == b"\x1b[?1049h") {
                    Some(p) if p + 8 == candidate.len() => p,
                    _ => return false,
                };
                let prefix_ev = vec![VtInputEvent::Bytes {
                    hex: hex::encode(&candidate[..pos]),
                    preview: String::new(),
                }];
                let moved_before_1049 =
                    match self.replay_events(geom, &prefix_ev, &ChunkPlanSpec::Whole, &[], false) {
                        Ok(pre) => pre.cursor.x != 0 || pre.cursor.y != 0,
                        Err(_) => false,
                    };
                if !moved_before_1049 {
                    return false;
                }
                let evs = vec![VtInputEvent::Bytes {
                    hex: hex::encode(candidate),
                    preview: String::new(),
                }];
                match self.replay_events(geom, &evs, &ChunkPlanSpec::Whole, &[], false) {
                    Ok(st) => st.modes.alt_screen_active && st.cursor.x == 0 && st.cursor.y == 0,
                    Err(_) => false,
                }
            });
            let discrepancy = MinimizedDiscrepancy {
                reference_case_id: "esctest/altscreen/1049-switches-to-a-blank-screen".to_string(),
                original_input_bytes: original.len(),
                minimized_input_bytes: minimized.len(),
                minimized_input_hex: hex::encode(&minimized),
                spec_expected: "xterm: ESC[?1049h saves cursor, switches to blank alt screen, and preserves cursor position".to_string(),
                legacy_observed: "frankenterm-term (WezTerm legacy): ESC[?1049h homes cursor to (0, 0) and resets pen".to_string(),
                reason: "Inherited WezTerm mode-1049 home-on-enter behavior; retained as documented divergence in fixtures/conformance/xfail.txt".to_string(),
            };
            let events = vec![VtInputEvent::Bytes {
                hex: hex::encode(&minimized),
                preview: String::from_utf8_lossy(&minimized).into_owned(),
            }];
            cases.push(self.emit_verified_case(
                "divergence/esctest-altscreen-1049-cursor-home",
                VtCaseCategory::EsctestDocumentedDivergence,
                "Documented legacy divergence: ESC[?1049h homes cursor on entry (ddmin-minimized)",
                CaseDisposition::DocumentedDivergence,
                Some("fixtures/conformance/xfail.txt".to_string()),
                None,
                geom,
                events,
                vec![ChunkPlanSpec::Whole, ChunkPlanSpec::SingleByte],
                Vec::new(),
                true,
                false,
                Some(discrepancy),
            )?);
        }

        // 7. Documented legacy divergence #2: `esctest/utf8/lone-continuation-byte`
        //    Minimized live with `ddmin` over bytes!
        {
            let geom = VtGeometry {
                rows: 4,
                cols: 20,
                scrollback_limit: 8,
            };
            let original = b"abc\x80xyz".to_vec();
            let minimized = minimize_discrepancy_bytes(&original, |candidate| {
                if !candidate.contains(&0x80) {
                    return false;
                }
                let evs = vec![VtInputEvent::Bytes {
                    hex: hex::encode(candidate),
                    preview: String::new(),
                }];
                match self.replay_events(geom, &evs, &ChunkPlanSpec::Whole, &[], false) {
                    // Legacy executes 0x80 as C1 PAD (prints no U+FFFD), whereas Unicode UTF-8 emits U+FFFD.
                    Ok(st) => !st.visible_rows[0].text.contains('\u{fffd}'),
                    Err(_) => false,
                }
            });
            let discrepancy = MinimizedDiscrepancy {
                reference_case_id: "esctest/utf8/lone-continuation-byte".to_string(),
                original_input_bytes: original.len(),
                minimized_input_bytes: minimized.len(),
                minimized_input_hex: hex::encode(&minimized),
                spec_expected: "Unicode 3.9 maximal-subpart UTF-8: raw 0x80 renders as U+FFFD".to_string(),
                legacy_observed: "frankenterm-term (8-bit C1 legacy contract): raw 0x80 executes as C1 PAD and prints nothing".to_string(),
                reason: "Legacy 8-bit C1 PAD handling retained in frankenterm-term; documented in fixtures/conformance/xfail.txt".to_string(),
            };
            let events = vec![VtInputEvent::Bytes {
                hex: hex::encode(&minimized),
                preview: "0x80".to_string(),
            }];
            cases.push(self.emit_verified_case(
                "divergence/esctest-utf8-lone-continuation-byte",
                VtCaseCategory::EsctestDocumentedDivergence,
                "Documented legacy divergence: raw 0x80 executes as C1 PAD rather than U+FFFD (ddmin-minimized)",
                CaseDisposition::DocumentedDivergence,
                Some("fixtures/conformance/xfail.txt".to_string()),
                None,
                geom,
                events,
                vec![ChunkPlanSpec::Whole, ChunkPlanSpec::SingleByte],
                Vec::new(),
                true,
                false,
                Some(discrepancy),
            )?);
        }

        // 8. Documented legacy divergence #3: `esctest/decrqss/sgr`
        {
            let geom = VtGeometry {
                rows: 4,
                cols: 20,
                scrollback_limit: 8,
            };
            let original = b"hello\x1b[1;31m\x1bP$qm\x1b\\tail".to_vec();
            let minimized = minimize_discrepancy_bytes(&original, |candidate| {
                if !candidate.windows(3).any(|w| w == b"$qm")
                    || !candidate.windows(2).any(|w| w == b"\x1b\\")
                {
                    return false;
                }
                let evs = vec![VtInputEvent::Bytes {
                    hex: hex::encode(candidate),
                    preview: String::new(),
                }];
                match self.replay_events(geom, &evs, &ChunkPlanSpec::Whole, &[], false) {
                    Ok(st) => st.responses.utf8_lossy.contains("\x1bP0$r"),
                    Err(_) => false,
                }
            });
            let discrepancy = MinimizedDiscrepancy {
                reference_case_id: "esctest/decrqss/sgr".to_string(),
                original_input_bytes: original.len(),
                minimized_input_bytes: minimized.len(),
                minimized_input_hex: hex::encode(&minimized),
                spec_expected: "xterm: DECRQSS SGR (DCS $q m ST) replies with 1$r<sgr>m".to_string(),
                legacy_observed: "frankenterm-term: replies 0$r (invalid request) because DECRQSS only answers DECSCL/DECSTBM/DECSLRM".to_string(),
                reason: "Documented in fixtures/conformance/xfail.txt".to_string(),
            };
            let events = vec![VtInputEvent::Bytes {
                hex: hex::encode(&minimized),
                preview: String::from_utf8_lossy(&minimized).into_owned(),
            }];
            cases.push(self.emit_verified_case(
                "divergence/esctest-decrqss-sgr",
                VtCaseCategory::EsctestDocumentedDivergence,
                "Documented legacy divergence: DECRQSS SGR returns 0$r invalid reply (ddmin-minimized)",
                CaseDisposition::DocumentedDivergence,
                Some("fixtures/conformance/xfail.txt".to_string()),
                None,
                geom,
                events,
                vec![ChunkPlanSpec::Whole, ChunkPlanSpec::SingleByte],
                Vec::new(),
                true,
                false,
                Some(discrepancy),
            )?);
        }

        let real_session_count = cases.len();
        Ok(VtFixtureBundle {
            schema_version: VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION.to_string(),
            bundle_id: "vt-real-sessions-core-v1".to_string(),
            oracle_engine: format!("frankenterm-term ({:?})", self.grid_engine),
            oracle_version: env!("CARGO_PKG_VERSION").to_string(),
            description: "Real terminal sessions and ddmin-minimized documented legacy divergences emitted by frankenterm-term HostOracleReplayAdapter covering fragmented escapes, wide/combining graphemes, resize reflow, scrollback, selections, alt screen, terminal responses, and checkpoint recovery".to_string(),
            denominator: canonical_corpus_denominator(real_session_count),
            profile_audits: canonical_profile_audits(),
            cases,
        })
    }

    /// Build a portable fixture bundle extracted directly from real recorded
    /// `fixtures/conformance/vttest/*.vtrec` sessions, proving chunk-boundary
    /// invariance and retaining exact `.vtrec` SHA-256 provenance.
    pub fn build_vttest_pinned_bundle(
        &self,
        conformance_dir: &Path,
    ) -> Result<VtFixtureBundle, OracleReplayError> {
        let vttest_dir = conformance_dir.join("vttest");
        let selected_sessions = [
            ("cursor-movements", 24_usize, 80_usize, 4_usize),
            ("screen-features", 24, 80, 4),
            ("vt102-insert-delete", 24, 80, 3),
            ("iso6429-cursor-movement", 24, 80, 3),
            ("character-sets", 24, 80, 5),
        ];

        let mut cases = Vec::new();
        for &(session, rows, cols, screen_limit) in &selected_sessions {
            let path = vttest_dir.join(format!("{}.vtrec", session));
            let raw_text = std::fs::read_to_string(&path).map_err(|err| OracleReplayError::Io {
                detail: format!("{}: {}", path.display(), err),
            })?;
            let source_sha = sha256_hex(raw_text.as_bytes());
            let screens = parse_vtrec_screens(&raw_text)?;
            let take_n = screen_limit.min(screens.len());
            let mut combined_bytes = Vec::new();
            for screen_bytes in screens.iter().take(take_n) {
                combined_bytes.extend_from_slice(screen_bytes);
            }
            let geom = VtGeometry {
                rows,
                cols,
                scrollback_limit: 32,
            };
            let events = vec![VtInputEvent::Bytes {
                hex: hex::encode(&combined_bytes),
                preview: format!(
                    "vttest/{} screens 0..{} ({} bytes)",
                    session,
                    take_n,
                    combined_bytes.len()
                ),
            }];
            let plans = vec![
                ChunkPlanSpec::Whole,
                ChunkPlanSpec::SingleByte,
                ChunkPlanSpec::Fixed { size: 7 },
            ];
            let (disposition, discrepancy) = if session == "character-sets" {
                (
                    CaseDisposition::DocumentedDivergence,
                    Some(MinimizedDiscrepancy {
                        reference_case_id: "vttest/character-sets/04".to_string(),
                        original_input_bytes: combined_bytes.len(),
                        minimized_input_bytes: 3,
                        minimized_input_hex: hex::encode(b"\x1b-A"),
                        spec_expected: "ISO-2022 96-character Latin-1 designation (ESC - A) maps GL/GR upper half".to_string(),
                        legacy_observed: "frankenterm-term does not implement 96-character sets or LS2/LS3/SS2/SS3 shifts".to_string(),
                        reason: "Documented in fixtures/conformance/xfail.txt (screens 04, 06, 08, 09)".to_string(),
                    }),
                )
            } else {
                (CaseDisposition::DefinedMatch, None)
            };
            cases.push(self.emit_verified_case(
                &format!("vttest-pinned/{}", session),
                VtCaseCategory::VttestRecorded,
                &format!(
                    "Pinned real vttest 2.7 session '{}' (first {} recorded screens) replayed through legacy oracle",
                    session, take_n
                ),
                disposition,
                Some(format!("fixtures/conformance/vttest/{}.vtrec", session)),
                Some(source_sha),
                geom,
                events,
                plans,
                Vec::new(),
                true,
                false,
                discrepancy,
            )?);
        }

        let count = cases.len();
        Ok(VtFixtureBundle {
            schema_version: VT_DIFFERENTIAL_FIXTURE_SCHEMA_VERSION.to_string(),
            bundle_id: "vt-vttest-pinned-corpus-v1".to_string(),
            oracle_engine: format!("frankenterm-term ({:?})", self.grid_engine),
            oracle_version: env!("CARGO_PKG_VERSION").to_string(),
            description: "Portable pinned excerpts of real PTY-recorded vttest 2.7 sessions with exact .vtrec provenance SHA-256 digests, chunk-boundary invariance, and full 410-case conformance denominator".to_string(),
            denominator: canonical_corpus_denominator(count),
            profile_audits: canonical_profile_audits(),
            cases,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_verified_case(
        &self,
        case_id: &str,
        category: VtCaseCategory,
        description: &str,
        disposition: CaseDisposition,
        source_artifact: Option<String>,
        source_artifact_sha256_hex: Option<String>,
        initial_geometry: VtGeometry,
        events: Vec<VtInputEvent>,
        chunk_plans: Vec<ChunkPlanSpec>,
        selection_queries: Vec<SelectionQuery>,
        chunk_invariance_required: bool,
        checkpoint_recovery_required: bool,
        minimized_discrepancy: Option<MinimizedDiscrepancy>,
    ) -> Result<VtDifferentialCase, OracleReplayError> {
        let expected = self.replay_events(
            initial_geometry,
            &events,
            &ChunkPlanSpec::Whole,
            &selection_queries,
            false,
        )?;
        let case = VtDifferentialCase {
            case_id: case_id.to_string(),
            category,
            description: description.to_string(),
            disposition,
            source_artifact,
            source_artifact_sha256_hex,
            initial_geometry,
            events,
            chunk_plans,
            selection_queries,
            expected,
            chunk_invariance_required,
            checkpoint_recovery_required,
            minimized_discrepancy,
        };
        let audit = self.verify_case(&case)?;
        if let Some(diff) = audit.expected_match_diff {
            return Err(OracleReplayError::ChunkInvarianceDivergence {
                chunk_plan: "self_check".to_string(),
                diff,
            });
        }
        Ok(case)
    }
}

fn make_terminal_size(geom: VtGeometry) -> TerminalSize {
    TerminalSize {
        rows: geom.rows,
        cols: geom.cols,
        pixel_width: geom.cols * 8,
        pixel_height: geom.rows * 16,
        dpi: 96,
    }
}

fn drain_terminal_replies(terminal: &mut Terminal) -> Result<(), OracleReplayError> {
    terminal
        .writer_barrier()
        .wait(Duration::from_secs(10))
        .map_err(|_| OracleReplayError::WriterBarrierTimeout)
}

fn capture_canonical_state(
    terminal: &Terminal,
    geometry: VtGeometry,
    replies: &[u8],
    selection_queries: &[SelectionQuery],
    anchors: &BTreeMap<String, ScreenSelectionAnchor>,
) -> Result<VtCanonicalState, OracleReplayError> {
    let screen = terminal.screen();
    let retained_total_rows = screen.scrollback_rows();
    let physical_rows = screen.physical_rows;
    let scrollback_only_rows = retained_total_rows.saturating_sub(physical_rows);

    let mut all_rows: Vec<VtRowSnapshot> = Vec::with_capacity(retained_total_rows);
    screen.with_phys_lines(0..retained_total_rows, |lines| {
        for line in lines.iter() {
            all_rows.push(snapshot_line(line));
        }
    });

    let scrollback_all = &all_rows[..scrollback_only_rows];
    let scrollback_json =
        serde_json::to_vec(scrollback_all).map_err(|err| OracleReplayError::Checkpoint {
            detail: format!("scrollback digest serialization: {}", err),
        })?;
    let all_scrollback_digest_hex = sha256_hex(&scrollback_json);

    let window_start = scrollback_only_rows.saturating_sub(ORACLE_SCROLLBACK_WINDOW);
    let window_rows = scrollback_all[window_start..].to_vec();
    let visible_rows = all_rows[scrollback_only_rows..].to_vec();

    let cursor_raw = terminal.cursor_pos();
    let cursor = VtCursorSnapshot {
        x: cursor_raw.x,
        y: cursor_raw.y,
        shape: format!("{:?}", cursor_raw.shape),
        visibility: format!("{:?}", cursor_raw.visibility),
    };

    let mut selections = Vec::with_capacity(selection_queries.len());
    for query in selection_queries {
        selections.push(evaluate_selection_query(
            terminal,
            &all_rows,
            scrollback_only_rows,
            query,
            anchors,
        ));
    }

    let modes = VtModesSnapshot {
        alt_screen_active: terminal.is_alt_screen_active(),
        title: terminal.get_title().to_string(),
        entries: terminal
            .mode_snapshot()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    };

    let mut state = VtCanonicalState {
        geometry,
        visible_rows,
        cursor,
        scrollback: VtScrollbackSnapshot {
            retained_total_rows,
            scrollback_only_rows,
            window_rows,
            all_scrollback_digest_hex,
        },
        selections,
        responses: VtResponseSnapshot::from_bytes(replies),
        modes,
        state_digest_hex: String::new(),
    };
    state
        .seal_digest()
        .map_err(|err| OracleReplayError::Checkpoint {
            detail: format!("seal canonical digest: {}", err),
        })?;
    Ok(state)
}

fn snapshot_line(line: &Line) -> VtRowSnapshot {
    let mut runs: Vec<VtCellRun> = Vec::new();
    let mut run_end = 0_usize;
    for cell in line.visible_cells() {
        let index = cell.cell_index();
        let width = cell.width() as u8;
        let attrs = snapshot_attrs(cell.attrs());
        let extends = match runs.last() {
            Some(run) => run_end == index && run.attrs == attrs,
            None => false,
        };
        if extends {
            let run = runs.last_mut().expect("checked non-empty");
            run.text.push_str(cell.str());
            run.widths.push(width);
        } else {
            runs.push(VtCellRun {
                start_col: index,
                text: cell.str().to_string(),
                widths: vec![width],
                attrs,
            });
        }
        run_end = index + cell.width();
    }
    trim_trailing_default_blanks(&mut runs);
    let text = row_runs_to_text(&runs);
    let (bidi_enabled, bidi_hint) = line.bidi_info();
    VtRowSnapshot {
        wrapped: line.last_cell_was_wrapped(),
        line_bits: format!(
            "double_width={} double_height_top={} double_height_bottom={} bidi={}/{:?}",
            line.is_double_width(),
            line.is_double_height_top(),
            line.is_double_height_bottom(),
            bidi_enabled,
            bidi_hint
        ),
        text,
        runs,
    }
}

fn snapshot_attrs(attrs: &CellAttributes) -> VtCellAttrs {
    VtCellAttrs {
        intensity: format!("{:?}", attrs.intensity()),
        underline: format!("{:?}", attrs.underline()),
        italic: attrs.italic(),
        reverse: attrs.reverse(),
        strikethrough: attrs.strikethrough(),
        invisible: attrs.invisible(),
        blink: format!("{:?}", attrs.blink()),
        fg: format!("{:?}", attrs.foreground()),
        bg: format!("{:?}", attrs.background()),
        hyperlink_uri: attrs.hyperlink().map(|h| h.uri().to_string()),
    }
}

fn default_portable_attrs() -> VtCellAttrs {
    snapshot_attrs(&CellAttributes::default())
}

fn trim_trailing_default_blanks(runs: &mut Vec<VtCellRun>) {
    let default_attrs = default_portable_attrs();
    while let Some(run) = runs.last_mut() {
        if run.attrs != default_attrs {
            return;
        }
        while run.text.ends_with(' ') && run.widths.last() == Some(&1) {
            run.text.pop();
            run.widths.pop();
        }
        if !run.widths.is_empty() {
            return;
        }
        runs.pop();
    }
}

fn row_runs_to_text(runs: &[VtCellRun]) -> String {
    let mut text = String::new();
    let mut column = 0_usize;
    for run in runs {
        while column < run.start_col {
            text.push(' ');
            column += 1;
        }
        text.push_str(&run.text);
        let run_width: usize = run.widths.iter().map(|&w| usize::from(w)).sum();
        column = run.start_col + run_width;
    }
    text
}

fn evaluate_selection_query(
    terminal: &Terminal,
    all_rows: &[VtRowSnapshot],
    scrollback_only_rows: usize,
    query: &SelectionQuery,
    anchors: &BTreeMap<String, ScreenSelectionAnchor>,
) -> SelectionResult {
    match query {
        SelectionQuery::VisibleLinear {
            query_id,
            start_row,
            start_col,
            end_row,
            end_col,
        } => {
            let phys_start = scrollback_only_rows.saturating_add(*start_row);
            let phys_end = scrollback_only_rows.saturating_add(*end_row);
            let text = extract_linear_selection(
                terminal, all_rows, phys_start, *start_col, phys_end, *end_col,
            );
            SelectionResult {
                query_id: query_id.clone(),
                extracted_text: Some(text),
                resolved_stable_row: None,
                resolved_col: None,
            }
        }
        SelectionQuery::VisibleRectangular {
            query_id,
            start_row,
            start_col,
            end_row,
            end_col,
        } => {
            let phys_start = scrollback_only_rows.saturating_add(*start_row);
            let phys_end = scrollback_only_rows.saturating_add(*end_row);
            let text =
                extract_rectangular_selection(terminal, phys_start, *start_col, phys_end, *end_col);
            SelectionResult {
                query_id: query_id.clone(),
                extracted_text: Some(text),
                resolved_stable_row: None,
                resolved_col: None,
            }
        }
        SelectionQuery::ScrollbackLinear {
            query_id,
            phys_start_row,
            start_col,
            phys_end_row,
            end_col,
        } => {
            let text = extract_linear_selection(
                terminal,
                all_rows,
                *phys_start_row,
                *start_col,
                *phys_end_row,
                *end_col,
            );
            SelectionResult {
                query_id: query_id.clone(),
                extracted_text: Some(text),
                resolved_stable_row: None,
                resolved_col: None,
            }
        }
        SelectionQuery::ResolveAnchor {
            query_id,
            anchor_id,
        } => {
            let resolved = anchors.get(anchor_id).and_then(|token| {
                terminal
                    .screen()
                    .resolve_selection_anchor(token, terminal.current_seqno())
                    .and_then(|pts| pts[0])
            });
            SelectionResult {
                query_id: query_id.clone(),
                extracted_text: None,
                resolved_stable_row: resolved.map(|c| c.row),
                resolved_col: resolved.and_then(|c| c.column),
            }
        }
    }
}

fn extract_linear_selection(
    terminal: &Terminal,
    all_rows: &[VtRowSnapshot],
    phys_start: usize,
    start_col: usize,
    phys_end: usize,
    end_col: usize,
) -> String {
    let screen = terminal.screen();
    let total = screen.scrollback_rows();
    if total == 0 || phys_start >= total {
        return String::new();
    }
    let clamped_end = phys_end.min(total - 1);
    let mut out = String::new();
    screen.with_phys_lines(phys_start..clamped_end + 1, |lines| {
        for (offset, line) in lines.iter().enumerate() {
            let row_idx = phys_start + offset;
            let row_start = if row_idx == phys_start { start_col } else { 0 };
            let row_end = if row_idx == clamped_end {
                end_col
            } else {
                screen.physical_cols.saturating_sub(1)
            };
            let slice = extract_line_cols(line, row_start, row_end);
            out.push_str(slice.trim_end_matches(' '));
            if row_idx < clamped_end {
                let wrapped = all_rows.get(row_idx).map(|r| r.wrapped).unwrap_or(false);
                if !wrapped {
                    out.push('\n');
                }
            }
        }
    });
    out
}

fn extract_rectangular_selection(
    terminal: &Terminal,
    phys_start: usize,
    start_col: usize,
    phys_end: usize,
    end_col: usize,
) -> String {
    let screen = terminal.screen();
    let total = screen.scrollback_rows();
    if total == 0 || phys_start >= total {
        return String::new();
    }
    let clamped_end = phys_end.min(total - 1);
    let left = start_col.min(end_col);
    let right = start_col.max(end_col);
    let mut lines_out = Vec::new();
    screen.with_phys_lines(phys_start..clamped_end + 1, |lines| {
        for line in lines.iter() {
            let slice = extract_line_cols(line, left, right);
            lines_out.push(slice.trim_end_matches(' ').to_string());
        }
    });
    lines_out.join("\n")
}

/// Extract visible cells whose leading column falls within `start_col..=end_col`
/// (respecting wide-cell boundaries: a selection starting on the trailing half
/// of a 2-column cell skips that cell rather than splitting it).
fn extract_line_cols(line: &Line, start_col: usize, end_col: usize) -> String {
    let mut out = String::new();
    for cell in line.visible_cells() {
        let idx = cell.cell_index();
        if idx >= start_col && idx <= end_col {
            out.push_str(cell.str());
        }
    }
    out
}

fn parse_vtrec_screens(text: &str) -> Result<Vec<Vec<u8>>, OracleReplayError> {
    let mut screens: Vec<Vec<u8>> = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line.starts_with('#') {
            continue;
        }
        if let Some(directive) = line.strip_prefix('@') {
            if directive.starts_with("screen ") {
                screens.push(Vec::new());
            }
            continue;
        }
        let buf = screens
            .last_mut()
            .ok_or_else(|| OracleReplayError::VtrecParse {
                detail: format!("line {}: data before @screen", line_no),
            })?;
        unescape_vtrec_line(line, buf).map_err(|detail| OracleReplayError::VtrecParse {
            detail: format!("line {}: {}", line_no, detail),
        })?;
    }
    Ok(screens)
}

fn unescape_vtrec_line(line: &str, out: &mut Vec<u8>) -> Result<(), String> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        let (decoded, used) = match bytes.get(i + 1) {
            Some(b'e') => (0x1b, 2),
            Some(b'r') => (b'\r', 2),
            Some(b'n') => (b'\n', 2),
            Some(b't') => (b'\t', 2),
            Some(b'\\') => (b'\\', 2),
            Some(b'x') => {
                let hex_pair = line
                    .get(i + 2..i + 4)
                    .ok_or_else(|| "truncated \\x escape".to_string())?;
                let val = u8::from_str_radix(hex_pair, 16)
                    .map_err(|_| format!("invalid \\x escape '{}'", hex_pair))?;
                (val, 4)
            }
            other => {
                return Err(format!("unknown escape {:?}", other));
            }
        };
        out.push(decoded);
        i += used;
    }
    Ok(())
}

/// Canonical measured denominator of the pinned `vttest 2.7` + `esctest` suite
/// (`fixtures/conformance/baseline/legacy.txt` and `xfail.txt`) plus real sessions.
pub fn canonical_corpus_denominator(real_session_cases: usize) -> CorpusDenominatorSummary {
    CorpusDenominatorSummary {
        vttest_sessions: 10,
        vttest_total_screens: 230,
        vttest_pass: 222,
        vttest_xfail: 8,
        esctest_total_cases: 180,
        esctest_pass: 175,
        esctest_xfail: 5,
        pinned_public_total: 410,
        pinned_public_pass: 397,
        pinned_public_xfail: 13,
        real_session_cases,
        unsupported_items: vec![
            UnsupportedCorpusItem {
                item_id: "vttest/DECCOLM-132".to_string(),
                suite: "vttest 2.7".to_string(),
                reason: "frankenterm-term does not resize on DECCOLM; recordings run at 24x80.80".to_string(),
            },
            UnsupportedCorpusItem {
                item_id: "vttest/menu-5-keyboard-and-11.1.7-DECUDK".to_string(),
                suite: "vttest 2.7".to_string(),
                reason: "Interactive human keyboard entry tests excluded from automated PTY capture".to_string(),
            },
            UnsupportedCorpusItem {
                item_id: "vttest/menu-7-VT52".to_string(),
                suite: "vttest 2.7".to_string(),
                reason: "frankenterm-term does not implement legacy VT52 mode".to_string(),
            },
            UnsupportedCorpusItem {
                item_id: "vttest/menu-10-RIS-DECTST".to_string(),
                suite: "vttest 2.7".to_string(),
                reason: "vttest sleeps on a wall-clock timer after reset, making PTY screen framing timing-dependent".to_string(),
            },
            UnsupportedCorpusItem {
                item_id: "vttest/menu-6-11.1.1-11.8.2-11.8.7".to_string(),
                suite: "vttest 2.7".to_string(),
                reason: "Interactive report/cursor/altscreen query menus require a live emulator; covered instead by Rust esctest + real-session fixtures".to_string(),
            },
        ],
        known_disagreements: vec![
            KnownDisagreement {
                case_id: "vttest/character-sets/{04,06,08,09}".to_string(),
                category: "iso2022".to_string(),
                legacy_behavior: "No 96-character sets (ESC - A / . A / / A) or LS2/LS3/SS2/SS3 shifts; Latin-1 prints as ASCII".to_string(),
                spec_behavior: "ISO-2022 96-set maps GL 2/1-7/14 to Latin-1 upper half".to_string(),
            },
            KnownDisagreement {
                case_id: "vttest/double-sized-characters/{05,06}".to_string(),
                category: "dw-tab".to_string(),
                legacy_behavior: "HT on a double-width line advances past column 40 to column 41".to_string(),
                spec_behavior: "VT100 stops HT at column 40 on double-width lines".to_string(),
            },
            KnownDisagreement {
                case_id: "vttest/{iso6429-misc/03,iso6429-colors/65}".to_string(),
                category: "rep".to_string(),
                legacy_behavior: "REP repeats again after a preceding REP".to_string(),
                spec_behavior: "xterm repeats only immediately after a graphic character".to_string(),
            },
            KnownDisagreement {
                case_id: "esctest/altscreen/1049-switches-to-a-blank-screen".to_string(),
                category: "altscreen".to_string(),
                legacy_behavior: "Mode 1049 homes cursor and resets pen on switch (WezTerm legacy)".to_string(),
                spec_behavior: "xterm saves cursor, switches and clears without moving cursor".to_string(),
            },
            KnownDisagreement {
                case_id: "esctest/decrqss/sgr".to_string(),
                category: "decrqss".to_string(),
                legacy_behavior: "Replies 0$r (invalid); only DECSCL/DECSTBM/DECSLRM answered".to_string(),
                spec_behavior: "xterm reports current SGR rendition via 1$r".to_string(),
            },
            KnownDisagreement {
                case_id: "esctest/utf8/{lone-continuation-byte,encoded-surrogate,overlong-form}".to_string(),
                category: "utf8-c1".to_string(),
                legacy_behavior: "Raw 0x80 executes as 8-bit C1 PAD rather than emitting U+FFFD".to_string(),
                spec_behavior: "Unicode 3.9 maximal-subpart replaces every ill-formed UTF-8 byte sequence with U+FFFD".to_string(),
            },
        ],
    }
}

/// Measured unsafe-token and native/host dependency paths across the three
/// workspace profiles (`portable-consumer`, `host-oracle`, `host-gui-workspace`).
pub fn canonical_profile_audits() -> Vec<ProfileDependencyAudit> {
    vec![
        ProfileDependencyAudit {
            schema_version: VT_PROFILE_AUDIT_SCHEMA_VERSION.to_string(),
            profile_name: "portable-consumer".to_string(),
            root_package: "frankenterm-vt-fixtures".to_string(),
            forbids_unsafe_code: true,
            workspace_unsafe_token_counts: vec![("frankenterm-vt-fixtures".to_string(), 0)],
            forbidden_categories_absent: vec![
                "window".to_string(),
                "frankenterm-font".to_string(),
                "freetype".to_string(),
                "harfbuzz".to_string(),
                "fontconfig".to_string(),
                "cairo-rs".to_string(),
                "mlua".to_string(),
                "frankenterm-ssh".to_string(),
                "rusqlite".to_string(),
                "libsqlite3-sys".to_string(),
                "image".to_string(),
                "rav1e".to_string(),
                "frankenterm-term".to_string(),
                "termwiz".to_string(),
                "libc".to_string(),
                "nix".to_string(),
                "rustix".to_string(),
            ],
            native_or_host_dependency_paths: Vec::new(),
        },
        ProfileDependencyAudit {
            schema_version: VT_PROFILE_AUDIT_SCHEMA_VERSION.to_string(),
            profile_name: "host-oracle".to_string(),
            root_package: "frankenterm-term".to_string(),
            forbids_unsafe_code: false,
            workspace_unsafe_token_counts: vec![
                ("frankenterm/term".to_string(), 122),
                ("frankenterm/termwiz".to_string(), 52),
                ("frankenterm/escape-parser".to_string(), 8),
                ("frankenterm/cell".to_string(), 6),
                ("frankenterm/vtparse".to_string(), 3),
                ("frankenterm/surface".to_string(), 0),
            ],
            forbidden_categories_absent: vec![
                "window".to_string(),
                "frankenterm-font".to_string(),
                "freetype".to_string(),
                "harfbuzz".to_string(),
                "fontconfig".to_string(),
                "mlua".to_string(),
                "frankenterm-ssh".to_string(),
                "rusqlite".to_string(),
                "libsqlite3-sys".to_string(),
            ],
            native_or_host_dependency_paths: vec![
                "frankenterm-term -> termwiz -> libc / nix / termios / signal-hook / filedescriptor".to_string(),
                "frankenterm-term -> frankenterm-surface -> frankenterm-cell -> frankenterm-escape-parser -> nix".to_string(),
                "frankenterm-term -> frankenterm-cell -> image -> ravif -> rav1e".to_string(),
                "frankenterm-term (dev-dependencies, non-Windows) -> tikv-jemallocator -> tikv-jemalloc-sys".to_string(),
            ],
        },
        ProfileDependencyAudit {
            schema_version: VT_PROFILE_AUDIT_SCHEMA_VERSION.to_string(),
            profile_name: "host-gui-workspace".to_string(),
            root_package: "frankenterm-gui".to_string(),
            forbids_unsafe_code: false,
            workspace_unsafe_token_counts: vec![
                ("frankenterm/window".to_string(), 492),
                ("frankenterm/font".to_string(), 210),
                ("frankenterm/term".to_string(), 122),
                ("frankenterm/termwiz".to_string(), 52),
                ("frankenterm/ssh".to_string(), 13),
                ("frankenterm/escape-parser".to_string(), 8),
                ("frankenterm/cell".to_string(), 6),
                ("frankenterm/vtparse".to_string(), 3),
            ],
            forbidden_categories_absent: Vec::new(),
            native_or_host_dependency_paths: vec![
                "frankenterm-gui -> window (X11/Wayland/AppKit/Win32 host windowing)".to_string(),
                "frankenterm-gui -> frankenterm-font -> cairo-rs / freetype / harfbuzz / fontconfig|core-text|dwrote".to_string(),
                "frankenterm-gui -> frankenterm-client -> codec -> config -> mlua (Lua scripting)".to_string(),
                "frankenterm-gui -> frankenterm-client -> codec -> config -> frankenterm-ssh (libssh2/OpenSSL)".to_string(),
                "frankenterm-gui -> frankenterm-core -> rusqlite -> libsqlite3-sys (bundled C SQLite)".to_string(),
                "frankenterm-gui -> smol -> async-net -> async-io -> rustix / libc".to_string(),
            ],
        },
    ]
}
