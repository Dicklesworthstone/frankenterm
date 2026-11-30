use crate::pagegrid::RunGrapheme;
use crate::terminal::{Alert, Progress};
use crate::terminalstate::print_segments::{PrintCharTable, PrintSegments};
use crate::terminalstate::{
    default_color_map, CharSet, MouseEncoding, ProtectedMode, TabStop, UnicodeVersionStackEntry,
};
use crate::{
    CellAttributes, ClipboardSelection, LineSize, Position, TerminalState, VisibleRowIndex, DCS, ST,
};
use finl_unicode::grapheme_clusters::Graphemes;
use frankenterm_bidi::ParagraphDirectionHint;
use frankenterm_cell::{
    grapheme_column_width, is_white_space_grapheme, SemanticType, UnicodeVersion,
};
use frankenterm_escape_parser::csi::{
    CharacterPath, Cursor, DecPrivateMode, DecPrivateModeCode, Device, Edit, EraseInDisplay,
    Keyboard, KittyKeyboardFlags, KittyKeyboardMode, Mode, Sgr, Window,
};
use frankenterm_escape_parser::osc::{
    ChangeColorPair, ColorOrQuery, FinalTermSemanticPrompt, ITermProprietary,
    ITermUnicodeVersionOp, Selection,
};
use frankenterm_escape_parser::parser::Handler;
use frankenterm_escape_parser::{
    Action, ControlCode, DeviceControlMode, Esc, EscCode, OperatingSystemCommand, CSI,
};
use log::{debug, error};
use num_traits::FromPrimitive;
use ordered_float::NotNan;
use std::fmt::Write;
use std::io::Write as _;
use std::ops::{Deref, DerefMut};
use termwiz::input::KeyboardEncoding;
use unicode_normalization::{is_nfc_quick, IsNormalized, UnicodeNormalization};
use url::Url;

const MOONSHOT_RECOMMENDED_ENV: &str = "FT_MOONSHOT_RECOMMENDED";
const BULK_ASCII_ROW_WRITE_ENV: &str = "FT_MOONSHOT_TERM_BULK_ASCII_ROW_WRITE";
const LINE_FEED_FLOOD_ENV: &str = "FT_LINE_FEED_FLOOD";

/// Conservative expanded cell/step work, separate from the bounded number of
/// input bytes. One compact CSI may otherwise request u32::MAX operations.
/// Reset for each performer (one native feed), never for each CSI command.
/// A feed on a large grid gets more; see [`NATIVE_FULL_SCREEN_EDITS_PER_FEED`].
pub(crate) const NATIVE_EXPANDED_WORK_BUDGET: usize = 65_536;

/// Full-screen edits (ED, IL, DL, DECALN and the like, each charged
/// rows * cols) that one native feed may always perform, whatever the grid
/// size. With the fixed budget alone, a shell prompt redraw (two ED and a few
/// EL) poisoned an 85x385 session: 2 * 32,725 + 3 * 385 = 66,605.
pub(crate) const NATIVE_FULL_SCREEN_EDITS_PER_FEED: usize = 32;

/// One native feed's expanded-work budget for the grid it starts on.
pub(crate) fn native_expanded_work_budget(rows: usize, cols: usize) -> usize {
    let screen = rows.max(1).saturating_mul(cols.max(1));
    NATIVE_EXPANDED_WORK_BUDGET.max(NATIVE_FULL_SCREEN_EDITS_PER_FEED.saturating_mul(screen))
}

impl TerminalState {
    /// Bytes retained by an unfinished legacy tmux title sequence.
    ///
    /// Embedders admitting an external action batch must include this state:
    /// a later StringTerminator can publish the title without carrying any
    /// text in that action. The caller must keep terminal mutation serialized
    /// from this observation through application of the admitted batch.
    pub fn pending_tmux_title_bytes(&self) -> usize {
        self.accumulating_title.as_ref().map_or(0, String::len)
    }

    /// Every mode and register that shapes how later output is applied, as
    /// `(name, value)` pairs in a fixed order. Most of them are otherwise
    /// private, including the pending-wrap flag. The differential engine
    /// harness (ft-yccm0.1.8) compares this between engines after every
    /// chunk; seqnos and internal fast-path flags are deliberately left out.
    pub fn mode_snapshot(&self) -> Vec<(&'static str, String)> {
        fn sorted<K: Ord + std::fmt::Debug, V: std::fmt::Debug>(
            entries: impl Iterator<Item = (K, V)>,
        ) -> String {
            let mut entries: Vec<(K, V)> = entries.collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            format!("{:?}", entries)
        }

        // A saved cursor records the seqno of the batch that saved it, and
        // engines count batches differently (`advance_bytes` bumps the seqno
        // for every call, `perform_actions` skips empty batches). Zero it as
        // the live cursor's is; position, wrap state, pen, origin mode and
        // charsets are still compared.
        fn saved_cursor(saved: &Option<super::SavedCursor>) -> String {
            let normalized = saved.as_ref().map(|saved| {
                let mut saved = saved.clone();
                saved.position.seqno = 0;
                saved
            });
            format!("{:?}", normalized)
        }

        vec![
            ("wrap_next", format!("{:?}", self.wrap_next)),
            ("insert", format!("{:?}", self.insert)),
            ("dec_auto_wrap", format!("{:?}", self.dec_auto_wrap)),
            ("dec_origin_mode", format!("{:?}", self.dec_origin_mode)),
            (
                "reverse_wraparound_mode",
                format!("{:?}", self.reverse_wraparound_mode),
            ),
            (
                "reverse_video_mode",
                format!("{:?}", self.reverse_video_mode),
            ),
            (
                "top_and_bottom_margins",
                format!("{:?}", self.top_and_bottom_margins),
            ),
            (
                "left_and_right_margins",
                format!("{:?}", self.left_and_right_margins),
            ),
            (
                "left_and_right_margin_mode",
                format!("{:?}", self.left_and_right_margin_mode),
            ),
            ("newline_mode", format!("{:?}", self.newline_mode)),
            (
                "saved_dec_private_modes",
                sorted(self.saved_dec_private_modes.iter()),
            ),
            (
                "application_cursor_keys",
                format!("{:?}", self.application_cursor_keys),
            ),
            (
                "application_keypad",
                format!("{:?}", self.application_keypad),
            ),
            ("modify_other_keys", format!("{:?}", self.modify_other_keys)),
            ("dec_ansi_mode", format!("{:?}", self.dec_ansi_mode)),
            ("bracketed_paste", format!("{:?}", self.bracketed_paste)),
            ("focus_tracking", format!("{:?}", self.focus_tracking)),
            ("mouse_tracking", format!("{:?}", self.mouse_tracking)),
            (
                "button_event_mouse",
                format!("{:?}", self.button_event_mouse),
            ),
            ("any_event_mouse", format!("{:?}", self.any_event_mouse)),
            ("mouse_encoding", format!("{:?}", self.mouse_encoding)),
            ("cursor_visible", format!("{:?}", self.cursor_visible)),
            ("keyboard_encoding", format!("{:?}", self.keyboard_encoding)),
            (
                "synchronized_output",
                format!("{:?}", self.synchronized_output),
            ),
            (
                "sixel_display_mode",
                format!("{:?}", self.sixel_display_mode),
            ),
            (
                "sixel_scrolls_right",
                format!("{:?}", self.sixel_scrolls_right),
            ),
            (
                "use_private_color_registers_for_each_graphic",
                format!("{:?}", self.use_private_color_registers_for_each_graphic),
            ),
            ("color_map", sorted(self.color_map.iter())),
            ("g0_charset", format!("{:?}", self.g0_charset)),
            ("g1_charset", format!("{:?}", self.g1_charset)),
            ("shift_out", format!("{:?}", self.shift_out)),
            (
                "tab_stops",
                format!("{:?} width {}", self.tabs.tabs, self.tabs.tab_width),
            ),
            ("pen", format!("{:?}", self.pen)),
            (
                "alt_screen_active",
                format!("{:?}", self.screen.alt_screen_is_active),
            ),
            (
                "saved_cursor_primary",
                saved_cursor(&self.screen.screen.saved_cursor),
            ),
            (
                "saved_cursor_alt",
                saved_cursor(&self.screen.alt_screen.saved_cursor),
            ),
            (
                "keyboard_stack_primary",
                format!("{:?}", self.screen.screen.keyboard_stack),
            ),
            (
                "keyboard_stack_alt",
                format!("{:?}", self.screen.alt_screen.keyboard_stack),
            ),
            ("title", format!("{:?}", self.title)),
            ("icon_title", format!("{:?}", self.icon_title)),
            (
                "accumulating_title",
                format!("{:?}", self.accumulating_title),
            ),
            (
                "suppress_initial_title_change",
                format!("{:?}", self.suppress_initial_title_change),
            ),
            ("progress", format!("{:?}", self.progress)),
            ("current_dir", format!("{:?}", self.current_dir)),
            ("user_vars", sorted(self.user_vars.iter())),
            ("palette_override", format!("{:?}", self.palette)),
            ("unicode_version", format!("{:?}", self.unicode_version)),
            (
                "unicode_version_stack",
                format!("{:?}", self.unicode_version_stack),
            ),
            (
                "clear_semantic_attribute_on_newline",
                format!("{:?}", self.clear_semantic_attribute_on_newline),
            ),
            (
                "last_semantic_command_status",
                format!("{:?}", self.last_semantic_command_status),
            ),
            ("bidi_enabled", format!("{:?}", self.bidi_enabled)),
            ("bidi_hint", format!("{:?}", self.bidi_hint)),
        ]
    }
}

/// A helper struct for implementing `vtparse::VTActor` while compartmentalizing
/// the terminal state and the embedding/host terminal interface
pub(crate) struct Performer<'a> {
    pub state: &'a mut TerminalState,
    print: String,
    /// The cell the print path wrote last. While set, only printing and SGR
    /// have run since, so the cursor still sits just past that cell (on it
    /// when a wrap is pending) and the cell is the one `recluster_at_cursor`
    /// would find left of the cursor.
    last_printed: Option<PrintedCell>,
    /// The last cell of the ASCII run `write_ascii_run` wrote straight into
    /// the rows, until the next `flush_print`. The run would otherwise still
    /// sit in `print`, where the next printed text would be segmented
    /// together with it (see `merge_into_junction`).
    ascii_junction: Option<PrintedCell>,
    /// The buffer of [`PendingCells`], kept empty between `flush_print`s.
    pending_cells: Vec<RunGrapheme<'static>>,
    native_work_remaining: Option<usize>,
}

/// Cells `flush_print` has placed but not yet written: graphemes side by
/// side on one row, all printed with the pen, which
/// `Screen::set_cell_grapheme_run` writes in one call (ft-yccm0.3.2.6).
/// Anything in the print loop that reads or changes the screen otherwise
/// writes them first, so the screen it sees is the one cell-by-cell
/// printing would have left.
struct PendingCells<'t> {
    y: VisibleRowIndex,
    x: usize,
    /// One past the last pending cell's columns.
    end: usize,
    cells: Vec<RunGrapheme<'t>>,
}

impl<'t> PendingCells<'t> {
    fn new(cells: Vec<RunGrapheme<'t>>) -> Self {
        debug_assert!(cells.is_empty());
        Self {
            y: 0,
            x: 0,
            end: 0,
            cells,
        }
    }

    /// Whether a cell at (`x`, `y`) continues the pending ones.
    fn continued_by(&self, x: usize, y: VisibleRowIndex) -> bool {
        !self.cells.is_empty() && self.y == y && self.end == x
    }

    /// The emptied buffer, for the next `flush_print`. Collecting an
    /// emptied `vec::IntoIter` into a `Vec` of the same layout reuses its
    /// allocation, which frees the buffer from the text it borrowed.
    fn into_buffer(mut self) -> Vec<RunGrapheme<'static>> {
        self.cells.clear();
        self.cells
            .into_iter()
            .map(|_| -> RunGrapheme<'static> { unreachable!("the buffer is empty") })
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    /// Writes each printed cell on its own, the oracle the batched writes of
    /// [`PendingCells`] are checked against.
    static FORCE_CELL_BY_CELL_PRINT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Kill switch for batching printed cells (ft-yccm0.3.2.6): falsey writes
/// each cell on its own.
const PRINT_CELL_RUNS_ENV: &str = "FT_PRINT_CELL_RUNS";

fn print_cell_runs_enabled() -> bool {
    #[cfg(test)]
    if FORCE_CELL_BY_CELL_PRINT.with(std::cell::Cell::get) {
        return false;
    }
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| !moonshot_env_falsey(PRINT_CELL_RUNS_ENV));
    *ENABLED
}

#[derive(Clone, Copy, Debug)]
struct PrintedCell {
    y: VisibleRowIndex,
    idx: usize,
    width: usize,
    ends_in_zwj: bool,
}

#[cfg(test)]
thread_local! {
    /// Disables the `last_printed` shortcut so `recluster_at_cursor` always
    /// walks the row: the oracle the shortcut is checked against.
    static FORCE_RECLUSTER_ROW_WALK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Row walks `recluster_at_cursor` started on this thread.
    static RECLUSTER_ROW_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Runs every print buffer through the grapheme segmenter, the oracle
    /// the one-char shortcut is checked against.
    static FORCE_GRAPHEME_SEGMENTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Kill switch for the one-char print shortcut (ft-yccm0.3.2.6): falsey
/// sends every print buffer through the grapheme segmenter.
const SINGLE_CHAR_PRINT_ENV: &str = "FT_SINGLE_CHAR_PRINT_FAST_PATH";

/// The graphemes of a print buffer: those `Graphemes` yields, except that a
/// buffer of exactly one char is that one grapheme without running the
/// segmenter (ft-yccm0.3.2.6), since one scalar value is always one
/// extended grapheme cluster. T0 flushes such a buffer for every cell: two
/// SGRs, then one character.
enum PrintGraphemes<'a> {
    One(Option<&'a str>),
    Segmented(Graphemes<'a>),
}

impl<'a> PrintGraphemes<'a> {
    fn new(text: &'a str) -> Self {
        let mut chars = text.chars();
        if chars.next().is_some() && chars.next().is_none() && Self::shortcut_enabled() {
            Self::One(Some(text))
        } else {
            Self::Segmented(Graphemes::new(text))
        }
    }

    fn shortcut_enabled() -> bool {
        #[cfg(test)]
        if FORCE_GRAPHEME_SEGMENTER.with(|force| force.get()) {
            return false;
        }
        static ENABLED: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| !moonshot_env_falsey(SINGLE_CHAR_PRINT_ENV));
        *ENABLED
    }
}

impl<'a> Iterator for PrintGraphemes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        match self {
            Self::One(text) => text.take(),
            Self::Segmented(graphemes) => graphemes.next(),
        }
    }
}

/// Kill switch for the print path's per-character segmentation fast path
/// (ft-yccm0.3.2.6): falsey segments with `PrintGraphemes` and computes
/// every width.
const PRINT_SEGMENT_FAST_PATH_ENV: &str = "FT_PRINT_SEGMENT_FAST_PATH";

/// The graphemes of a print buffer, each with its column width when the
/// segmentation already knows it: [`PrintSegments`], or with its fast path
/// off (the kill switch, or the segmenter oracle in tests) `PrintGraphemes`,
/// which knows no widths.
enum PrintGraphemeWidths<'a, 't> {
    Fast(PrintSegments<'a, 't>),
    Plain(PrintGraphemes<'a>),
}

impl<'a, 't> PrintGraphemeWidths<'a, 't> {
    fn new(text: &'a str, table: &'t mut PrintCharTable, version: &UnicodeVersion) -> Self {
        #[cfg(test)]
        if FORCE_GRAPHEME_SEGMENTER.with(|force| force.get()) {
            return Self::Plain(PrintGraphemes::new(text));
        }
        static ENABLED: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| !moonshot_env_falsey(PRINT_SEGMENT_FAST_PATH_ENV));
        if *ENABLED {
            Self::Fast(table.segments(text, version))
        } else {
            Self::Plain(PrintGraphemes::new(text))
        }
    }
}

impl<'a> PrintGraphemeWidths<'a, '_> {
    /// [`PrintSegments::plain_run`]; without the fast segmentation, none.
    fn plain_run(
        &mut self,
        room: usize,
        multibyte: bool,
        cells: &mut Vec<RunGrapheme<'a>>,
    ) -> usize {
        match self {
            Self::Fast(segments) => segments.plain_run(room, multibyte, cells),
            Self::Plain(_) => 0,
        }
    }
}

impl<'a> Iterator for PrintGraphemeWidths<'a, '_> {
    type Item = (&'a str, Option<usize>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Fast(segments) => segments.next(),
            Self::Plain(graphemes) => graphemes.next().map(|g| (g, None)),
        }
    }
}

/// Whether grapheme `g` may continue the cell before it with no ZWJ between
/// them (ft-cklgg): as a regional indicator, a wide Extend such as an emoji
/// modifier, a spacing mark, Hangul jamo or a syllable, a conjunct's
/// consonant, or after a Prepend. Only blocks that hold none of those heads
/// are ruled out, so that emoji, CJK, box-drawing and icon floods skip the
/// check; segmenting with the cell before it decides the rest. After a
/// Prepend anything continues, so a ruled-out head split from one still
/// prints apart.
fn may_continue_without_zwj(g: &str) -> bool {
    g.chars().next().is_some_and(|head| {
        !matches!(
            u32::from(head),
            // ASCII, which continues only a Prepend.
            0x00..=0x7F
                // Symbols, arrows, box drawing, shapes and dingbats.
                | 0x2100..=0x2BFF
                // Kana letters (the voiced sound marks are U+3099-U+309A).
                | 0x3041..=0x3096
                | 0x30A0..=0x30FF
                // CJK ideographs.
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0x20000..=0x3FFFF
                // Private use: Nerd Font and Powerline glyphs.
                | 0xE000..=0xF8FF
                | 0xF0000..=0x10FFFF
                // Emoji, except the regional indicators U+1F1E6-U+1F1FF
                // and the modifiers U+1F3FB-U+1F3FF.
                | 0x1F000..=0x1F1E5
                | 0x1F200..=0x1F3FA
                | 0x1F400..=0x1FAFF
        )
    })
}

#[cfg(test)]
static FORCE_SCALAR_PRINTABLE_ASCII_SCAN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
static BULK_ASCII_ROW_WRITE_TEST_OVERRIDE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
static BULK_ASCII_ROW_WRITE_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn moonshot_env_falsey(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            let value = value.trim();
            value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no")
        })
        .unwrap_or(false)
}

fn moonshot_recommended_enabled() -> bool {
    !moonshot_env_falsey(MOONSHOT_RECOMMENDED_ENV)
}

/// Whether a new terminal takes line-feed floods on the batched path
/// (ft-wd6cy) unless `FT_LINE_FEED_FLOOD` turns it off.
pub(super) fn line_flood_default() -> bool {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| !moonshot_env_falsey(LINE_FEED_FLOOD_ENV));
    *ENABLED
}

impl<'a> Deref for Performer<'a> {
    type Target = TerminalState;

    fn deref(&self) -> &TerminalState {
        self.state
    }
}

impl<'a> DerefMut for Performer<'a> {
    fn deref_mut(&mut self) -> &mut TerminalState {
        &mut self.state
    }
}

impl<'a> Drop for Performer<'a> {
    fn drop(&mut self) {
        self.flush_print();
    }
}

/// The fused path (ft-yccm0.3.2.1): the parser calls the performer directly,
/// with no `Action` collected in between. A printable run arrives borrowed
/// and goes straight into the print buffer, with no `String` per run. Every
/// other action goes through [`Performer::perform`], exactly as the `Action`
/// path applies it.
impl<'a> Handler for Performer<'a> {
    #[inline]
    fn action(&mut self, action: Action) {
        self.perform(action);
    }

    /// What `perform` does for `Action::Print`. A printable ASCII character
    /// is a run of one, which [`Handler::print_ascii_run`] writes straight
    /// into the rows when nothing is pending, as it writes a longer run: the
    /// parser hands over the character between two SGR sequences this way,
    /// and buffering it only to flush it at the next SGR went through the
    /// whole print loop for one cell. Anything else is only buffered, so
    /// the `last_printed` shortcut stays valid.
    #[inline]
    fn print(&mut self, c: char) {
        if self.native_execution_limit_exceeded {
            return;
        }
        if matches!(c, ' '..='~') {
            let mut utf8 = [0; 1];
            Handler::print_ascii_run(self, c.encode_utf8(&mut utf8));
        } else {
            Performer::print(self, c);
        }
    }

    /// What `perform` does for `Action::PrintString`.
    #[inline]
    fn print_str(&mut self, text: &str) {
        if self.native_execution_limit_exceeded {
            return;
        }
        self.print_string(text);
    }

    /// What `perform` does for `Action::PrintString` of a printable-ASCII
    /// run (ft-yccm0.3.2.2), written straight into the rows when no text is
    /// pending. Pending text could combine with the run, so the run then
    /// joins it as before. Writing now rather than at the next flush is
    /// the same, since every action that changes how text prints (controls,
    /// escapes, CSI, OSC, images) flushes pending print first.
    #[inline]
    fn print_ascii_run(&mut self, run: &str) {
        if self.native_execution_limit_exceeded {
            return;
        }
        if !self.print.is_empty() || self.accumulating_title.is_some() || !self.write_ascii_run(run)
        {
            self.print_string(run);
        }
    }

    /// What `control` and `print_ascii_run` do for a line-feed flood
    /// (ft-wd6cy): see [`Performer::line_flood`].
    #[inline]
    fn line_feed_flood(
        &mut self,
        bytes: &[u8],
        scan: frankenterm_escape_parser::parser::AsciiScan,
    ) -> usize {
        if self.native_execution_limit_exceeded {
            // The parser consumes the remaining bounded input using its
            // ordinary handlers, all of which become inert after refusal.
            return 0;
        }
        self.line_flood(bytes, scan)
    }

    /// What `perform` does for `Action::Control`, with no `Action` built
    /// (ft-yccm0.3.2.6): the control runs, and since it may move the cursor
    /// or scroll, `last_printed` is forgotten. `perform`'s other check only
    /// concerns OSC. A `cat` flood hands over one LF per line.
    #[inline]
    fn control(&mut self, code: ControlCode) {
        if self.native_execution_limit_exceeded {
            return;
        }
        Performer::control(self, code);
        self.last_printed = None;
    }

    /// What `perform` does for each `Action::CSI(CSI::Sgr(_))`, with no
    /// `Action` built (ft-yccm0.3.2.4). Pending print is committed with the
    /// old pen, then every setting updates the pen. Flushing once covers the
    /// whole run, since nothing prints between the settings. SGR keeps
    /// `last_printed`.
    #[inline]
    fn sgr(&mut self, sgrs: &[Sgr]) {
        if self.native_execution_limit_exceeded {
            return;
        }
        self.pop_tmux_title_state();
        self.flush_print();
        for sgr in sgrs {
            self.state.perform_csi_sgr(sgr.clone());
        }
    }
}

impl<'a> Performer<'a> {
    pub fn new(state: &'a mut TerminalState) -> Self {
        let native_work_remaining = (state.config.feature_profile()
            == crate::config::TerminalFeatureProfile::NativeText)
            .then(|| {
                let screen = state.screen();
                native_expanded_work_budget(screen.physical_rows, screen.physical_cols)
            });
        Self {
            state,
            print: String::new(),
            last_printed: None,
            ascii_junction: None,
            pending_cells: Vec::new(),
            native_work_remaining,
        }
    }

    /// Refuse before a counted operation runs. Counts that saturate geometry
    /// are charged at their exact clamp; REP and reverse wrapping remain
    /// genuinely expansive and must never be silently truncated. Charging
    /// shifted row widths also bounds repeated quadratic ICH/DCH/SL/SR work.
    fn admit_native_csi_work(&mut self, csi: &CSI) -> bool {
        if self.native_work_remaining.is_none() {
            return true;
        }
        let cols = self.screen().physical_cols.max(1);
        let rows = self.screen().physical_rows.max(1);
        let cost = match csi {
            CSI::Edit(Edit::Repeat(n)) => (*n as usize).saturating_mul(cols),
            CSI::Edit(
                Edit::InsertCharacter(n) | Edit::DeleteCharacter(n) | Edit::EraseCharacter(n),
            ) => (*n as usize).min(cols).saturating_mul(cols),
            CSI::Edit(Edit::ScrollLeft(n) | Edit::ScrollRight(n)) => (*n as usize)
                .min(cols)
                .saturating_mul(cols)
                .saturating_mul(rows),
            CSI::Edit(Edit::EraseInLine(_) | Edit::SelectiveEraseInLine(_)) => cols,
            CSI::Edit(
                Edit::EraseInDisplay(EraseInDisplay::EraseScrollback)
                | Edit::SelectiveEraseInDisplay(EraseInDisplay::EraseScrollback),
            ) => cols.saturating_mul(self.screen().scrollback_rows()),
            CSI::Edit(Edit::SelectCharacterProtection(_)) => 0,
            CSI::Edit(_) => cols.saturating_mul(rows),
            CSI::Cursor(Cursor::ForwardTabulation(n) | Cursor::BackwardTabulation(n)) => (*n
                as usize)
                .min(cols.saturating_add(1))
                .saturating_mul(cols),
            CSI::Cursor(Cursor::Left(n)) if self.reverse_wraparound_mode && self.dec_auto_wrap => {
                *n as usize
            }
            CSI::Cursor(Cursor::Left(_)) if self.cursor.x < self.left_and_right_margins.start => {
                cols
            }
            CSI::Mode(
                Mode::SetDecPrivateMode(DecPrivateMode::Code(code))
                | Mode::ResetDecPrivateMode(DecPrivateMode::Code(code))
                | Mode::RestoreDecPrivateMode(DecPrivateMode::Code(code)),
            ) if matches!(
                code,
                DecPrivateModeCode::Select132Columns
                    | DecPrivateModeCode::OptEnableAlternateScreen
                    | DecPrivateModeCode::EnableAlternateScreen
                    | DecPrivateModeCode::ClearAndEnableAlternateScreen
            ) =>
            {
                cols.saturating_mul(rows)
            }
            CSI::Device(device) if matches!(device.as_ref(), Device::SoftReset) => {
                rows.saturating_mul(2)
            }
            CSI::Window(window)
                if matches!(window.as_ref(), Window::ChecksumRectangularArea { .. }) =>
            {
                cols.saturating_mul(rows)
            }
            _ => 0,
        };
        self.admit_native_work(cost)
    }

    fn admit_native_work(&mut self, cost: usize) -> bool {
        let Some(remaining) = self.native_work_remaining else {
            return true;
        };
        if cost > remaining {
            self.native_execution_limit_exceeded = true;
            self.print.clear();
            self.last_printed = None;
            self.ascii_junction = None;
            return false;
        }
        self.native_work_remaining = Some(remaining - cost);
        true
    }

    /// Writes the cells `flush_print` left pending; see [`PendingCells`].
    #[inline]
    fn write_pending_cells(&mut self, pending: &mut PendingCells<'_>, seqno: usize) {
        if !pending.cells.is_empty() {
            self.write_pending_cell_run(pending, seqno);
        }
    }

    /// Kept out of `flush_print`, which checks for pending cells at every
    /// step, so that the print loop stays small.
    #[inline(never)]
    fn write_pending_cell_run(&mut self, pending: &mut PendingCells<'_>, seqno: usize) {
        let (x, y) = (pending.x, pending.y);
        match pending.cells[..] {
            [] => return,
            // A lone cell (T0 prints one per SGR pair) takes the cell write.
            [RunGrapheme { text, width, .. }] => {
                let pen = self.pen.clone();
                self.screen_mut()
                    .set_cell_grapheme(x, y, text, usize::from(width), pen, seqno);
            }
            _ => {
                let pen = self.pen.clone();
                self.screen_mut()
                    .set_cell_grapheme_run(x, y, &pending.cells, &pen, seqno);
            }
        }
        pending.cells.clear();
    }

    /// Records the cell the print path just wrote; see `last_printed`.
    fn note_printed(&mut self, y: VisibleRowIndex, idx: usize, width: usize, ends_in_zwj: bool) {
        // `Line` drops a write that would end past column u16::MAX. Such a
        // cell was never stored, so it must not be remembered either.
        self.last_printed =
            (idx.saturating_add(width) <= usize::from(u16::MAX)).then_some(PrintedCell {
                y,
                idx,
                width,
                ends_in_zwj,
            });
    }

    /// Whether `last_printed` is the cell left of the cursor and does not end
    /// in ZWJ, in which case no multi-byte grapheme can continue it. Widths
    /// never exceed two, so writing a cell invalidates any wide cell it
    /// overlapped; the remembered cell is therefore visible, and with the
    /// cursor just past it (or on it, when a continuation joins the cursor's
    /// cell) it is exactly the candidate the row walk would pick.
    fn last_printed_rules_out_zwj_tail(
        &self,
        cursor_x: usize,
        cursor_y: VisibleRowIndex,
        on_cursor_cell: bool,
    ) -> bool {
        #[cfg(test)]
        if FORCE_RECLUSTER_ROW_WALK.with(std::cell::Cell::get) {
            return false;
        }
        self.last_printed.is_some_and(|cell| {
            let beside_cursor = if on_cursor_cell {
                cell.idx == cursor_x
            } else {
                cell.idx.saturating_add(cell.width) == cursor_x
            };
            cell.y == cursor_y && beside_cursor && !cell.ends_in_zwj
        })
    }

    /// Whether, with autowrap off, the cursor sits on a grapheme that ends at
    /// the right limit (ft-0b8ux): the one printed on the last column, which a
    /// continuation arriving later (a combining mark or VS16 in the next read)
    /// belongs to although no wrap is pending. Ghostty decides it so
    /// (Terminal.zig `print`, the grapheme's previous cell, "If we do not have
    /// wraparound"): on the last column, the cursor's own cell when it holds
    /// text, else the cell left of it. FrankenTerm leaves the cursor on a wide
    /// grapheme's first column where Ghostty moves it to the spacer tail, so a
    /// wide grapheme ending at the limit counts too. A row keeps no trailing
    /// default blanks, so a cell there holds text (or a colored blank).
    fn cursor_cell_ends_at_the_limit(
        &mut self,
        cursor_x: usize,
        cursor_y: VisibleRowIndex,
    ) -> bool {
        if self.dec_auto_wrap {
            return false;
        }
        // Ghostty's right limit: the right margin, or the screen's edge for a
        // cursor right of the margin.
        let margin = self.left_and_right_margins.end;
        let limit = if cursor_x >= margin {
            self.screen().physical_cols
        } else {
            margin
        };
        if cursor_x.saturating_add(2) < limit {
            return false;
        }
        let screen = self.screen_mut();
        let phys = screen.phys_row(cursor_y);
        screen.with_merge_candidate(phys, cursor_x, true, |candidate| {
            candidate.is_some_and(|cell| {
                cell.idx == cursor_x && cell.idx.saturating_add(cell.width) == limit
            })
        })
    }

    fn recluster_at_cursor(&mut self, suffix: &str, require_prior_trailing_zwj: bool) -> bool {
        self.continue_grapheme_at_cursor(suffix, require_prior_trailing_zwj, false)
            .is_some()
    }

    /// ft-cklgg: merges the prefix of `text` that continues the cell an
    /// earlier flush wrote before the cursor, as one flush of both would
    /// have segmented them, and returns its length. A lone regional
    /// indicator, for one, takes only the first indicator of a run, and the
    /// rest pairs up after it.
    fn continue_cell_before_cursor(&mut self, text: &str) -> Option<usize> {
        if !may_continue_without_zwj(text) {
            return None;
        }
        self.continue_grapheme_at_cursor(text, false, true)
    }

    /// Joins `text` (all of it, or with `prefix_only` the part that
    /// segments together with it) to the cell a continuation at the cursor
    /// belongs to, and returns the length joined.
    fn continue_grapheme_at_cursor(
        &mut self,
        text: &str,
        require_prior_trailing_zwj: bool,
        prefix_only: bool,
    ) -> Option<usize> {
        let cursor_x = self.cursor.x;
        let cursor_y = self.cursor.y;
        let seqno = self.seqno;
        let dec_auto_wrap = self.dec_auto_wrap;
        let right_margin = self.left_and_right_margins.end;
        // A continuation joins the cursor's own cell when a wrap is pending,
        // or without autowrap when that cell is the grapheme printed on the
        // last column (ft-0b8ux); otherwise the cell left of the cursor.
        let on_cursor_cell =
            self.wrap_next || self.cursor_cell_ends_at_the_limit(cursor_x, cursor_y);

        // ft-yccm0.2.14: once a ZWJ-tail cell has existed, `print` asks about
        // every multi-byte grapheme. Answer from the cell just printed instead
        // of walking the row from column 0 whenever that settles it.
        if require_prior_trailing_zwj
            && self.last_printed_rules_out_zwj_tail(cursor_x, cursor_y, on_cursor_cell)
        {
            return None;
        }
        #[cfg(test)]
        RECLUSTER_ROW_WALKS.with(|walks| walks.set(walks.get() + 1));

        // `print` calls this for every multi-byte grapheme, so the common
        // outcome (a standalone emoji or CJK character that cannot continue
        // its neighbour) must stay cheap. Only a borrowed view of the
        // candidate cell is kept while scanning, and every rejection runs
        // against that borrow; text and attributes are copied only once a
        // merge is still possible.
        // On page-engine rows the candidate is read from the page, with no
        // Line view (ft-yccm0.3.3.4).
        let merge = {
            let screen = self.screen_mut();
            let phys = screen.phys_row(cursor_y);
            screen.with_merge_candidate(phys, cursor_x, on_cursor_cell, |candidate| {
                let cell = candidate?;
                let old_end = cell.idx.saturating_add(cell.width);
                let joins_at_cursor =
                    old_end == cursor_x || (on_cursor_cell && cell.idx == cursor_x);
                if !joins_at_cursor {
                    return None;
                }
                if require_prior_trailing_zwj && !cell.text.ends_with('\u{200d}') {
                    return None;
                }
                Some((cell.idx, cell.text.to_string(), cell.width, cell.attrs()))
            })
        };
        let (idx, cell_text, width, attrs) = merge?;

        let mut combined = format!("{cell_text}{text}");
        let joined = if prefix_only {
            let first = Graphemes::new(combined.as_str()).next()?.len();
            let joined = first.checked_sub(cell_text.len()).filter(|&n| n > 0)?;
            combined.truncate(first);
            joined
        } else {
            if Graphemes::new(combined.as_str()).count() != 1 {
                return None;
            }
            text.len()
        };

        if combined.len() > self.batch_config.maximum_cell_grapheme_bytes {
            self.cell_grapheme_limit_exceeded = true;
            // Consume the refused continuation so it cannot become an
            // unrelated replacement cell. The bounded embedding closes after
            // this feed; no retained cell grows beyond its configured bound.
            return Some(joined);
        }

        let combined_width = grapheme_column_width(&combined, Some(&self.unicode_version));
        if !(width..=2).contains(&combined_width) {
            return None;
        }

        let ends_in_zwj = combined.ends_with('\u{200d}');
        if ends_in_zwj {
            self.zwj_tail_cell_possible = true;
        }
        // ft-b35o7: widened on the right margin's column, it no longer fits.
        if self.widened_grapheme_overflows(idx, width, combined_width) {
            return self
                .wrap_widened_grapheme(&combined, combined_width, attrs, seqno)
                .then_some(joined);
        }
        let (cursor_x, wrap_next) = {
            let screen = self.screen_mut();
            let phys = screen.phys_row(cursor_y);
            screen.merge_grapheme(phys, idx, &combined, combined_width, attrs, seqno);

            let next_x = idx.saturating_add(combined_width);
            if next_x >= right_margin {
                (idx, dec_auto_wrap)
            } else {
                (next_x, false)
            }
        };

        self.cursor.x = cursor_x;
        self.wrap_next = wrap_next;
        self.note_printed(cursor_y, idx, combined_width, ends_in_zwj);
        Some(joined)
    }

    fn active_charset(&self) -> CharSet {
        if self.shift_out {
            self.g1_charset
        } else {
            self.g0_charset
        }
    }

    #[inline]
    fn printable_ascii_prefix_len(bytes: &[u8]) -> usize {
        #[cfg(test)]
        if FORCE_SCALAR_PRINTABLE_ASCII_SCAN.load(std::sync::atomic::Ordering::Relaxed) {
            return Self::printable_ascii_prefix_len_scalar(bytes);
        }

        #[cfg(feature = "bench-scalar-vte-scan")]
        {
            Self::printable_ascii_prefix_len_scalar(bytes)
        }

        #[cfg(all(not(feature = "bench-scalar-vte-scan"), target_pointer_width = "64"))]
        {
            Self::printable_ascii_prefix_len_swar(bytes)
        }

        #[cfg(all(
            not(feature = "bench-scalar-vte-scan"),
            not(target_pointer_width = "64")
        ))]
        {
            Self::printable_ascii_prefix_len_scalar(bytes)
        }
    }

    #[inline]
    fn bulk_ascii_row_write_enabled() -> bool {
        #[cfg(test)]
        match BULK_ASCII_ROW_WRITE_TEST_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
            1 => return false,
            2 => return true,
            _ => {}
        }

        static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
            // Round-7 promotion: EV1 is part of the recommended dense-ASCII
            // term-render stack and remains independently escapable.
            moonshot_recommended_enabled() && !moonshot_env_falsey(BULK_ASCII_ROW_WRITE_ENV)
        });
        *ENABLED
    }

    #[cfg(any(
        test,
        all(target_pointer_width = "64", not(feature = "bench-scalar-vte-scan"))
    ))]
    #[inline]
    fn printable_ascii_prefix_len_swar(bytes: &[u8]) -> usize {
        let mut offset = 0;
        while offset + 8 <= bytes.len() {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&bytes[offset..offset + 8]);
            let word = u64::from_ne_bytes(chunk);
            if Self::swar_non_printable_ascii_mask(word) != 0 {
                return offset
                    + Self::printable_ascii_prefix_len_scalar(&bytes[offset..offset + 8]);
            }
            offset += 8;
        }

        offset + Self::printable_ascii_prefix_len_scalar(&bytes[offset..])
    }

    #[cfg(any(
        test,
        all(target_pointer_width = "64", not(feature = "bench-scalar-vte-scan"))
    ))]
    #[inline]
    fn swar_non_printable_ascii_mask(word: u64) -> u64 {
        const ONES: u64 = 0x0101_0101_0101_0101;
        const HIGHS: u64 = 0x8080_8080_8080_8080;
        let below_space = word.wrapping_sub(ONES * 0x20) & !word & HIGHS;
        let above_tilde = (word.wrapping_add(ONES) | word) & HIGHS;
        below_space | above_tilde
    }

    #[inline]
    fn printable_ascii_prefix_len_scalar(bytes: &[u8]) -> usize {
        bytes
            .iter()
            .position(|byte| !matches!(*byte, 0x20..=0x7e))
            .unwrap_or(bytes.len())
    }

    fn flush_ascii_print(&mut self, text: &str, seqno: usize) -> bool {
        if self.insert
            || self.wrap_next
            || self.active_charset() != CharSet::Ascii
            || Self::printable_ascii_prefix_len(text.as_bytes()) != text.len()
        {
            return false;
        }

        let right_margin = self.left_and_right_margins.end;
        let start_x = self.cursor.x;
        let Some(available_cols) = right_margin.checked_sub(start_x) else {
            return false;
        };
        if text.is_empty() || text.len() > available_cols {
            return false;
        }

        let y = self.cursor.y;
        if Self::bulk_ascii_row_write_enabled() {
            #[cfg(test)]
            BULK_ASCII_ROW_WRITE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let state = &mut *self.state;
            state
                .screen
                .set_ascii_cell_run(start_x, y, text, &state.pen, seqno);
        } else {
            let pen = self.pen.clone();
            let screen = self.screen_mut();
            for (offset, _) in text.bytes().enumerate() {
                let x = start_x + offset;
                let grapheme = &text[offset..offset + 1];
                screen.set_cell_grapheme(x, y, grapheme, 1, pen.clone(), seqno);
            }
        }

        let next_x = start_x + text.len();
        if next_x >= right_margin {
            self.cursor.x = right_margin.saturating_sub(1);
            self.wrap_next = self.dec_auto_wrap;
        } else {
            self.cursor.x = next_x;
            self.wrap_next = false;
        }
        self.note_printed(y, next_x - 1, 1, false);
        true
    }

    /// Apply character set related remapping to the input glyph if required
    fn remap_grapheme<'b>(&self, g: &'b str) -> &'b str {
        if (self.shift_out && self.g1_charset == CharSet::DecLineDrawing)
            || (!self.shift_out && self.g0_charset == CharSet::DecLineDrawing)
        {
            match g {
                // 0x5F is a blank in the VT100 table (User Guide table 3-9);
                // xterm's xtermCharSetIn (charsets.c) stores it as cell 0,
                // the blank, ahead of dec2ucs's 0x60-0x7E (fontutils.c).
                "_" => " ",
                "`" => "◆",
                "a" => "▒",
                "b" => "␉",
                "c" => "␌",
                "d" => "␍",
                "e" => "␊",
                "f" => "°",
                "g" => "±",
                "h" => "␤",
                "i" => "␋",
                "j" => "┘",
                "k" => "┐",
                "l" => "┌",
                "m" => "└",
                "n" => "┼",
                "o" => "⎺",
                "p" => "⎻",
                "q" => "─",
                "r" => "⎼",
                "s" => "⎽",
                "t" => "├",
                "u" => "┤",
                "v" => "┴",
                "w" => "┬",
                "x" => "│",
                "y" => "≤",
                "z" => "≥",
                "{" => "π",
                "|" => "≠",
                "}" => "£",
                "~" => "·",
                _ => g,
            }
        } else if (self.shift_out && self.g1_charset == CharSet::Uk)
            || (!self.shift_out && self.g0_charset == CharSet::Uk)
        {
            match g {
                "#" => "£",
                _ => g,
            }
        } else {
            g
        }
    }

    /// Every control and SGR flushes, mostly with nothing pending (a line
    /// feed after a direct ASCII run): that check stays inline, out of the
    /// flush's large frame.
    #[inline]
    fn flush_print(&mut self) {
        if self.native_execution_limit_exceeded {
            self.print.clear();
            self.ascii_junction = None;
            return;
        }
        if self.print.is_empty() {
            // Whatever flushes also ends a direct ASCII run's junction.
            self.ascii_junction = None;
            return;
        }
        self.flush_pending_print();
    }

    #[inline(never)]
    fn flush_pending_print(&mut self) {
        // Whatever flushes also ends a direct ASCII run's junction.
        let mut junction = self.ascii_junction.take();

        let seqno = self.seqno;
        let mut p = std::mem::take(&mut self.print);
        let normalized: String;
        let text = if p.is_ascii() {
            p.as_str()
        } else if self.batch_config.normalize_output_to_unicode_nfc
            && is_nfc_quick(p.chars()) != IsNormalized::Yes
        {
            normalized = p.as_str().nfc().collect();
            normalized.as_str()
        } else {
            p.as_str()
        };

        if self.flush_ascii_print(text, seqno) {
            std::mem::swap(&mut self.print, &mut p);
            self.print.clear();
            return;
        }

        // ft-cklgg: `text` may continue the cell an earlier flush wrote (a
        // PTY read may have split them), with no ZWJ between the two
        // although both have width: a regional-indicator pair, an emoji
        // modifier, Hangul jamo, a spacing mark, a conjunct. The junction
        // check below settles that for a direct ASCII run's last cell.
        let text = match junction {
            None => self
                .continue_cell_before_cursor(text)
                .map_or(text, |joined| &text[joined..]),
            Some(_) => text,
        };
        // Whether whatever came before `g` is settled: a cell printed from
        // `text` (`Graphemes` broke between the two), or the check above.
        // After a grapheme that printed nothing, `g` may yet continue the
        // cell before it.
        let mut printed_cell = true;
        let mut table = std::mem::take(&mut self.print_char_table);
        let mut graphemes = PrintGraphemeWidths::new(text, &mut table, &self.unicode_version);
        // Cells are written in runs (`PendingCells`), except in insert mode,
        // where each one first shifts the row, and for a lone character (T0
        // flushes one per SGR pair), which a run would only slow down.
        let lone = {
            let mut chars = text.chars();
            chars.next().is_some() && chars.next().is_none()
        };
        let batch = !self.insert && !lone && print_cell_runs_enabled();
        let mut pending = PendingCells::new(if batch {
            std::mem::take(&mut self.pending_cells)
        } else {
            Vec::new()
        });
        // No DEC or UK charset remaps a grapheme (nor insert mode, which
        // turns batching off): the fast path below may run.
        let plain_print = batch && self.active_charset() == CharSet::Ascii;
        while let Some((g, known_width)) = graphemes.next() {
            if g.len() > self.batch_config.maximum_cell_grapheme_bytes {
                self.cell_grapheme_limit_exceeded = true;
                continue;
            }
            let follows_segmented_cell = std::mem::replace(&mut printed_cell, false);
            // The common case, decided in a few compares: a lone character
            // (or a letter and its combining marks) whose width the
            // segmentation knows, after a printed cell, with
            // no junction to merge, no ZWJ tail it could continue, no
            // pending wrap and room before the margin. It is printed exactly
            // as the general path below prints it (a cell joining the
            // pending run, `last_printed`, the cursor), without the checks
            // that cannot apply to it. Per-grapheme checks were the largest
            // part of a mixed-script flush (ft-yccm0.3.2.6).
            //
            // A ZWJ tail is ruled out as the general path rules it out: by
            // the cell just printed, when it does not end in ZWJ. The
            // terminal-wide flag alone, once a single cell anywhere ended in
            // ZWJ, sent every later multi-byte character down the general
            // path for the rest of the terminal's life.
            if plain_print
                && follows_segmented_cell
                && junction.is_none()
                && !self.wrap_next
                && (g.len() == 1
                    || !self.zwj_tail_cell_possible
                    || self.zwj_continuation_ruled_out())
            {
                if let Some(width @ (1 | 2)) = known_width {
                    let x = self.cursor.x;
                    if !self.wide_grapheme_overflows(x, width) {
                        let y = self.cursor.y;
                        let next_x = x.saturating_add(width);
                        if !pending.continued_by(x, y) {
                            self.write_pending_cells(&mut pending, seqno);
                            pending.y = y;
                            pending.x = x;
                        }
                        pending.cells.push(RunGrapheme::new(g, width as u8));
                        pending.end = next_x;
                        self.note_printed(y, x, width, false);
                        printed_cell = true;
                        let margin = self.left_and_right_margins.end;
                        if next_x >= margin {
                            self.wrap_next = self.dec_auto_wrap;
                        } else {
                            self.cursor.x = next_x;
                            self.wrap_next = false;
                            // Each grapheme that follows here as the one
                            // just printed did, ending before the margin, is
                            // printed as this one was, with this cell's
                            // checks settled for all of them: take the run.
                            let multibyte =
                                !self.zwj_tail_cell_possible || self.zwj_continuation_ruled_out();
                            let run_from = pending.cells.len();
                            let taken =
                                graphemes.plain_run(margin - next_x, multibyte, &mut pending.cells);
                            if taken > 0 {
                                let last =
                                    usize::from(pending.cells[pending.cells.len() - 1].width);
                                debug_assert!(pending.cells.len() > run_from);
                                let end = next_x + taken;
                                pending.end = end;
                                self.note_printed(y, end - last, last, false);
                                self.cursor.x = end;
                            }
                        }
                        continue;
                    }
                }
            }
            if let Some(cell) = junction.take() {
                // Only the first grapheme meets the junction: nothing pends.
                debug_assert!(pending.cells.is_empty());
                if self.merge_into_junction(cell, g, seqno) {
                    continue;
                }
            }
            let segmented = g;
            let g = self.remap_grapheme(g);

            let mut print_width = match known_width {
                // A DEC or UK charset remaps some ASCII, whose width is then
                // the replacement's.
                Some(width) if std::ptr::eq(g, segmented) => width,
                _ => grapheme_column_width(g, Some(&self.unicode_version)),
            };
            if print_width == 0 {
                // We got a zero-width grapheme.

                // Relevant reading:
                // <https://github.com/wezterm/wezterm/issues/1422>
                // <https://github.com/wezterm/wezterm/issues/6637>
                // <https://github.com/harfbuzz/harfbuzz/issues/4279>
                // <https://www.unicode.org/faq/unsup_char.html#2>
                //
                // For White_Space we want to ensure that we display as a space.
                // Other non-printing, zero-width characters can be elided
                // to avoid presentation problems, but may introduce potential
                // weirdness elsewhere. For example, U+2068 is a BIDI control
                // character and will be elided by this logic. A consequence
                // of that is that when the user copies the surrounding text
                // from the terminal, that BIDI control will not be present.
                // We do not currently have a solution for that.
                if is_white_space_grapheme(g) {
                    // Ensure that White_Space shows as a space
                    print_width = 1;
                } else {
                    // FND-009 / INV-TERM-2: a zero-width grapheme (combining mark,
                    // diacritic) may continue the cluster of the cell to our left.
                    // When the whole byte stream arrives in one `advance_bytes`
                    // call, `Graphemes` batches base+mark into a single grapheme and
                    // the mark renders. When the mark arrives in a SEPARATE call
                    // (its base already committed — e.g. a PTY read split a cluster),
                    // it reaches us standalone and was being dropped, so the same
                    // bytes rendered differently depending on chunk boundaries
                    // (`a` then `U+0301` -> `a` instead of `á`). Attach it to the
                    // previous cell IFF it genuinely clusters with that cell's
                    // grapheme and the resulting cluster width is representable
                    // by a terminal cell: re-running `Graphemes` matches
                    // whole-buffer semantics exactly. Non-clustering zero-width
                    // controls (for example BIDI format chars) are still elided
                    // as before, while width-changing continuations such as VS16
                    // can now expand the prior cell through the same line setter
                    // used by normal double-width graphemes.
                    self.write_pending_cells(&mut pending, seqno);
                    let attached = self.recluster_at_cursor(g, false);
                    if !attached {
                        log::trace!("Eliding zero-width grapheme {:?}", g);
                    }
                    continue;
                }
            }

            // A multi-byte grapheme only continues its left neighbour when that
            // cell ends in ZWJ, which cannot exist until one has been written.
            if g.len() > 1 && self.zwj_tail_cell_possible && !self.zwj_continuation_ruled_out() {
                self.write_pending_cells(&mut pending, seqno);
                if self.recluster_at_cursor(g, true) {
                    continue;
                }
            }
            // ft-cklgg: as above, after a grapheme that printed nothing.
            if !follows_segmented_cell && g.len() > 1 && may_continue_without_zwj(g) {
                self.write_pending_cells(&mut pending, seqno);
                if self.recluster_at_cursor(g, false) {
                    continue;
                }
            }

            if self.wrap_next {
                self.write_pending_cells(&mut pending, seqno);
                self.wrap_before_print(seqno);
            }

            // ft-b35o7: a wide grapheme on the right margin's column is never
            // clipped there. With autowrap it wraps whole to the next row; as
            // Ghostty (Terminal.zig print, "If we don't have wraparound enabled
            // then we don't print this character at all and don't move the
            // cursor. This is how xterm behaves.") and xterm (charproc.c
            // dotext, which writes nothing unless WRAPAROUND forces a wrap)
            // do, without it nothing is printed and the cursor stays. Except
            // that a grapheme wide only by its emoji variation selector prints
            // narrow without it: Ghostty prints its base, then drops the
            // selector that cannot widen it, as `recluster_at_cursor` does
            // when the selector arrives in a later read.
            // `narrowed` replaces `g` as the cell's text, which then cannot
            // pend: it lives only as long as this iteration.
            let mut narrowed = String::new();
            let mut narrow = false;
            let print_width = if self.wide_grapheme_overflows(self.cursor.x, print_width) {
                self.write_pending_cells(&mut pending, seqno);
                if self.dec_auto_wrap {
                    self.wrap_for_wide_grapheme(seqno);
                    print_width
                } else {
                    narrowed = g.replace('\u{fe0f}', "");
                    if narrowed.len() < g.len()
                        && grapheme_column_width(&narrowed, Some(&self.unicode_version)) == 1
                    {
                        narrow = true;
                        1
                    } else {
                        continue;
                    }
                }
            } else {
                print_width
            };
            let cell_text = if narrow { narrowed.as_str() } else { g };

            let x = self.cursor.x;
            let y = self.cursor.y;
            let width = self.left_and_right_margins.end;

            let next_x = x.saturating_add(print_width);
            let wrappable = next_x >= width;

            if self.insert {
                let margin = self.left_and_right_margins.end;
                let screen = self.screen_mut();
                for _ in x..next_x {
                    screen.insert_cell(x, y, margin, seqno);
                }
            }

            // Assign the cell
            log::trace!(
                "print x={} y={} print_width={} width={} cell={} {:?}",
                x,
                y,
                print_width,
                width,
                cell_text,
                self.pen
            );
            let ends_in_zwj = cell_text.ends_with('\u{200d}');
            if ends_in_zwj {
                self.zwj_tail_cell_possible = true;
            }
            if batch && !narrow && matches!(print_width, 1 | 2) {
                if !pending.continued_by(x, y) {
                    self.write_pending_cells(&mut pending, seqno);
                    pending.y = y;
                    pending.x = x;
                }
                pending.cells.push(RunGrapheme::new(g, print_width as u8));
                pending.end = next_x;
            } else {
                self.write_pending_cells(&mut pending, seqno);
                let pen = self.pen.clone();
                self.screen_mut()
                    .set_cell_grapheme(x, y, cell_text, print_width, pen, seqno);
            }
            self.note_printed(y, x, print_width, ends_in_zwj);
            printed_cell = true;

            if !wrappable {
                self.cursor.x = next_x;
                self.wrap_next = false;
            } else {
                self.wrap_next = self.dec_auto_wrap;
            }
        }
        self.write_pending_cells(&mut pending, seqno);
        if batch {
            self.pending_cells = pending.into_buffer();
        }
        self.print_char_table = table;

        std::mem::swap(&mut self.print, &mut p);
        self.print.clear();
    }

    /// Whether `recluster_at_cursor(_, true)` returns false without reading
    /// the screen: with autowrap on and no wrap pending, the continuation
    /// would join the cell left of the cursor, and `last_printed` rules out
    /// a ZWJ tail there. Cells pending in `flush_print` then need not be
    /// written first.
    fn zwj_continuation_ruled_out(&self) -> bool {
        self.dec_auto_wrap
            && !self.wrap_next
            && self.last_printed_rules_out_zwj_tail(self.cursor.x, self.cursor.y, false)
    }

    /// Whether a grapheme `width` cells wide does not fit at column `x`
    /// (ft-b35o7): a wide grapheme on the right margin's column, in a region
    /// wider than one column. A wider region always fits it at its left
    /// margin.
    fn wide_grapheme_overflows(&self, x: usize, width: usize) -> bool {
        let margins = &self.left_and_right_margins;
        width > 1
            && x < margins.end
            && x.saturating_add(width) > margins.end
            && margins.end.saturating_sub(margins.start) > 1
    }

    /// Wraps for a wide grapheme that does not fit at the cursor, on the
    /// right margin's column (ft-b35o7), as Ghostty and xterm do with
    /// autowrap on, rather than clipping it there. The cells from the cursor
    /// to the margin are cleared to default blanks, which a row does not
    /// keep at its end. That is Ghostty's spacer head: blank, and not text,
    /// so copying the wrapped row joins the next row's text without a space,
    /// and reflow joins and rewraps it exactly as the underfull rows reflow
    /// itself leaves before a wide grapheme. Then the wrap is taken as a
    /// pending one is: the row is marked wrapped and the cursor moves to the
    /// left margin of the next row, scrolling at the bottom margin.
    fn wrap_for_wide_grapheme(&mut self, seqno: usize) {
        let (x, y) = (self.cursor.x, self.cursor.y);
        let end = self.left_and_right_margins.end;
        let bidi_mode = self.get_bidi_mode();
        self.screen_mut()
            .clear_line(y, x..end, &CellAttributes::blank(), seqno, bidi_mode);
        self.wrap_before_print(seqno);
    }

    /// Whether the grapheme at column `idx`, `width` cells wide, no longer
    /// fits once it becomes `combined_width` wide (ft-b35o7): it widens on
    /// the right margin's column, with the cursor on it.
    fn widened_grapheme_overflows(&self, idx: usize, width: usize, combined_width: usize) -> bool {
        combined_width > width
            && self.cursor.x == idx
            && self.wide_grapheme_overflows(idx, combined_width)
    }

    /// The grapheme at the cursor, on the right margin's column, became
    /// `combined` (a variation selector made it `width` cells wide), which
    /// does not fit there ([`Self::widened_grapheme_overflows`], ft-b35o7).
    /// As Ghostty does: with autowrap on it wraps whole to the next row, as a
    /// wide grapheme printed there does, keeping its attributes; with
    /// autowrap off nothing changes and the caller drops what would have
    /// widened it. Returns whether it wrapped.
    fn wrap_widened_grapheme(
        &mut self,
        combined: &str,
        width: usize,
        attrs: CellAttributes,
        seqno: usize,
    ) -> bool {
        if !self.dec_auto_wrap {
            return false;
        }
        self.wrap_for_wide_grapheme(seqno);
        let (x, y) = (self.cursor.x, self.cursor.y);
        self.screen_mut()
            .set_cell_grapheme(x, y, combined, width, attrs, seqno);
        let next_x = x.saturating_add(width);
        if next_x >= self.left_and_right_margins.end {
            self.wrap_next = self.dec_auto_wrap;
        } else {
            self.cursor.x = next_x;
            self.wrap_next = false;
        }
        self.note_printed(y, x, width, combined.ends_with('\u{200d}'));
        true
    }

    /// Takes a pending wrap before the next character prints: the row is
    /// marked as wrapped and the cursor moves to the start of the next line,
    /// scrolling at the bottom margin.
    fn wrap_before_print(&mut self, seqno: usize) {
        // Since we're implicitly moving the cursor to the next
        // line, we need to tag the current position as wrapped
        // so that we can correctly reflow it if the window is
        // resized.
        {
            let y = self.cursor.y;
            let is_conpty = self.state.enable_conpty_quirks;
            let screen = self.screen_mut();
            let y = screen.phys_row(y);

            fn makes_sense_to_wrap(s: &str) -> bool {
                let len = s.len();
                match (len, s.chars().next()) {
                    (1, Some(c)) => c.is_alphanumeric() || c.is_ascii_punctuation(),
                    _ => true,
                }
            }

            let should_mark_wrapped = !is_conpty
                || screen
                    .phys_line(y)
                    .visible_cells()
                    .last()
                    .map(|cell| makes_sense_to_wrap(cell.str()))
                    .unwrap_or(false);
            if should_mark_wrapped {
                // Natively on page-engine rows (ft-yccm0.3.3.4).
                screen.set_last_cell_was_wrapped(y, true, seqno);
            }
        }
        self.new_line(true);
    }

    /// Writes a printable-ASCII run straight into the rows, one row segment
    /// per `set_ascii_cell_run` (ft-yccm0.3.2.2). It reproduces what
    /// `flush_print` does one character at a time. Each character is one
    /// narrow cell. A pending wrap is taken before the next character. The
    /// character that lands on the right margin's column (or the first one,
    /// when the cursor is already past it) ends the row: it leaves a wrap
    /// pending, or without autowrap every later character overwrites that
    /// column.
    ///
    /// Returns false, having written nothing, wherever a character could
    /// print differently: in insert mode, with a character set that remaps
    /// ASCII, or with bulk row writes switched off.
    fn write_ascii_run(&mut self, run: &str) -> bool {
        debug_assert!(run.bytes().all(|byte| matches!(byte, 0x20..=0x7e)));
        if self.insert
            || self.active_charset() != CharSet::Ascii
            || !Self::bulk_ascii_row_write_enabled()
        {
            return false;
        }
        let seqno = self.seqno;
        let right_margin = self.left_and_right_margins.end;
        let mut rest = run;
        while !rest.is_empty() {
            if self.wrap_next {
                self.wrap_before_print(seqno);
            }
            let x = self.cursor.x;
            let y = self.cursor.y;
            let room = right_margin.saturating_sub(x).max(1);
            let (row, tail) = rest.split_at(room.min(rest.len()));
            let last_x = x + row.len() - 1;
            let state = &mut *self.state;
            state
                .screen
                .set_ascii_cell_run(x, y, row, &state.pen, seqno);
            self.note_printed(y, last_x, 1, false);
            rest = tail;
            if row.len() < room {
                self.cursor.x = x + row.len();
                self.wrap_next = false;
            } else if self.dec_auto_wrap {
                self.cursor.x = last_x;
                self.wrap_next = true;
            } else {
                // Without autowrap every later character overwrites that
                // column, so the run's last character is the one that stays.
                self.cursor.x = last_x;
                self.wrap_next = false;
                if !rest.is_empty() {
                    let last = &rest[rest.len() - 1..];
                    let state = &mut *self.state;
                    state
                        .screen
                        .set_ascii_cell_run(last_x, y, last, &state.pen, seqno);
                    self.note_printed(y, last_x, 1, false);
                }
                rest = "";
            }
        }
        self.ascii_junction = self.last_printed;
        true
    }

    /// [`Handler::line_feed_flood`] (ft-wd6cy): the line feed at `bytes[0]`
    /// and the complete printable-ASCII lines after it, applied as `control`
    /// and `write_ascii_run` apply them one at a time, without the per-line
    /// dispatch. What those re-check for every line holds for the whole
    /// flood once checked here: nothing in it changes a mode, the margins,
    /// the charset or the pen. Returns the bytes taken, or 0 to decline,
    /// having done no more than the flush `control` starts with.
    #[inline(never)]
    fn line_flood(
        &mut self,
        bytes: &[u8],
        scan: frankenterm_escape_parser::parser::AsciiScan,
    ) -> usize {
        let rows = self.screen().physical_rows;
        let cols = self.screen().physical_cols;
        let bottom: VisibleRowIndex = super::usize_to_i64_saturating(rows) - 1;
        if !self.line_flood
            || rows == 0
            || self.insert
            || self.newline_mode
            || self.dec_origin_mode
            || self.state.enable_conpty_quirks
            // A carriage return would reset the pen's semantic type.
            || self.clear_semantic_attribute_on_newline
            || self.accumulating_title.is_some()
            || self.active_charset() != CharSet::Ascii
            || !Self::bulk_ascii_row_write_enabled()
            || self.left_and_right_margins != (0..cols)
            || self.top_and_bottom_margins != (0..bottom + 1)
            || !self.pen.sgr_only_is_blank()
        {
            return 0;
        }
        debug_assert_eq!(bytes.first(), Some(&b'\n'));
        // What `control` does first.
        self.flush_print();
        if self.cursor.y != bottom {
            return 0;
        }
        let bidi_mode = self.get_bidi_mode();
        let plan = {
            let state = &*self.state;
            state
                .screen
                .flood_scroll_plan(&state.top_and_bottom_margins, &state.left_and_right_margins)
        };
        // Nothing in a flood changes the pen: classify it once, when the
        // first line that fits its row needs it, not per line.
        let mut flood_pen = None;
        // `bytes[at]` is the next line feed.
        let mut at = 0;
        loop {
            // The line is plain if its first byte that is neither printable
            // ASCII nor a tab or carriage return (a PTY ends every line in
            // CR LF) is a line feed. A line that is not, or that `bytes` does
            // not finish, is left whole for the parser: a line is only
            // written once its end is known. (Validating the whole flood as
            // UTF-8 once instead cost a second scan: 1% fewer instructions
            // on `seq`, 1% more on long lines.)
            let next = at + 1;
            let end = next + scan.printable_len(&bytes[next..]);
            // The line feed that ends a whole plain line, bare or after the
            // carriage return a PTY puts before it.
            let line_feed = match bytes.get(end) {
                Some(b'\n') => Some(end),
                Some(b'\r') if bytes.get(end + 1) == Some(&b'\n') => Some(end + 1),
                _ => None,
            };
            let written = match line_feed {
                Some(_) => self.flood_line_feed_with_run(
                    &bytes[next..end],
                    &mut flood_pen,
                    plan.as_ref(),
                    &bidi_mode,
                ),
                None => {
                    self.flood_line_feed(&bidi_mode, plan.as_ref());
                    false
                }
            };
            at = next;
            if let Some(line_feed) = line_feed.filter(|_| written) {
                if line_feed != end {
                    // What `flood_line_with_controls` does for the carriage
                    // return after the line's text.
                    Performer::control(self, ControlCode::CarriageReturn);
                    self.last_printed = None;
                }
                at = line_feed;
                continue;
            }
            match bytes.get(end) {
                Some(b'\n') => {
                    self.flood_text(
                        &bytes[at..end],
                        &mut flood_pen,
                        bottom,
                        plan.as_ref(),
                        &bidi_mode,
                    );
                    at = end;
                }
                Some(b'\t' | b'\r') => {
                    match self.flood_line_with_controls(
                        bytes,
                        at,
                        end,
                        scan,
                        &mut flood_pen,
                        bottom,
                        plan.as_ref(),
                        &bidi_mode,
                    ) {
                        Some(line_feed) => at = line_feed,
                        None => return at,
                    }
                }
                _ => return at,
            }
        }
    }

    /// The rest of [`Self::line_flood`] for a line starting at `at` whose
    /// first tab or carriage return is at `first_stop`: the line feed that
    /// ends it, once it is written, or `None` when the line is not plain
    /// or `bytes` does not finish it. A tab or carriage return is the
    /// control it is; like the line feed after the line, it ends whatever
    /// the text before it printed. (Neither changes the pen: the flood
    /// declines when a carriage return would reset its semantic type.)
    /// Text before a control, or after the last, may be empty: writing it
    /// is nothing. Where the first stops are is remembered, so a line is
    /// scanned once: scanning it again control by control was a tenth of a
    /// `long_lines` flood. Kept out of line, it leaves the loop over plain
    /// lines its registers (inlined, `seq` ran 0.3-0.7% more instructions).
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn flood_line_with_controls(
        &mut self,
        bytes: &[u8],
        at: usize,
        first_stop: usize,
        scan: frankenterm_escape_parser::parser::AsciiScan,
        pen: &mut Option<Option<crate::pagegrid::native::FloodPen>>,
        bottom: VisibleRowIndex,
        plan: Option<&crate::screen::FloodScroll>,
        bidi_mode: &crate::config::BidiMode,
    ) -> Option<usize> {
        let mut stops = [0_usize; 8];
        let mut stop_count = 0;
        let mut end = first_stop;
        loop {
            match bytes.get(end) {
                Some(b'\t' | b'\r') => {
                    if let Some(stop) = stops.get_mut(stop_count) {
                        *stop = end;
                    }
                    stop_count += 1;
                    end += 1;
                }
                Some(b'\n') => break,
                _ => return None,
            }
            end += scan.printable_len(&bytes[end..]);
        }
        let mut start = at;
        for index in 0..stop_count {
            // Stops past those remembered are found again.
            let stop = match stops.get(index) {
                Some(&stop) => stop,
                None => start + scan.printable_len(&bytes[start..end]),
            };
            self.flood_text(&bytes[start..stop], pen, bottom, plan, bidi_mode);
            let code = if bytes[stop] == b'\t' {
                ControlCode::HorizontalTab
            } else {
                ControlCode::CarriageReturn
            };
            Performer::control(self, code);
            self.last_printed = None;
            start = stop + 1;
        }
        self.flood_text(&bytes[start..end], pen, bottom, plan, bidi_mode);
        Some(end)
    }

    /// One plain run of a flood line, which a tab or the line feed follows
    /// within the flood: [`Self::flood_write`] a row at a time, wrapping as
    /// `write_ascii_run` wraps ([`Self::flood_wrap`]), else what
    /// `print_ascii_run` (or `print`) does with what is left.
    #[inline]
    fn flood_text(
        &mut self,
        mut text: &[u8],
        pen: &mut Option<Option<crate::pagegrid::native::FloodPen>>,
        bottom: VisibleRowIndex,
        plan: Option<&crate::screen::FloodScroll>,
        bidi_mode: &crate::config::BidiMode,
    ) {
        while !text.is_empty() {
            if self.wrap_next {
                self.flood_wrap(plan, bidi_mode);
            }
            let room = self
                .left_and_right_margins
                .end
                .saturating_sub(self.cursor.x);
            let take = room.min(text.len());
            if take == 0 || !self.flood_write(&text[..take], pen, bottom) {
                break;
            }
            text = &text[take..];
        }
        if text.is_empty() {
            return;
        }
        // Only the general path needs the line as `str` (checking it for
        // every line was 7% of a `seq` flood). Printable ASCII always is.
        let owned;
        let text = match std::str::from_utf8(text) {
            Ok(text) => text,
            Err(_) => {
                owned = text
                    .iter()
                    .map(|&byte| char::from(byte))
                    .collect::<String>();
                owned.as_str()
            }
        };
        if !self.write_ascii_run(text) {
            // Unreachable under the flood's checks; the tab or line feed
            // after it flushes it as it would have.
            self.print_string(text);
        }
    }

    /// `wrap_before_print` within a flood, on the bottom row of a full
    /// screen and without conpty quirks: the row is marked as wrapped, and
    /// `new_line(true)` scrolls and returns the cursor to the left margin.
    fn flood_wrap(
        &mut self,
        plan: Option<&crate::screen::FloodScroll>,
        bidi_mode: &crate::config::BidiMode,
    ) {
        let seqno = self.seqno;
        {
            let y = self.cursor.y;
            let screen = self.screen_mut();
            let phys = screen.phys_row(y);
            screen.set_last_cell_was_wrapped(phys, true, seqno);
        }
        let scrolled =
            plan.is_some_and(|plan| self.state.screen.flood_scroll_line(plan, seqno, bidi_mode));
        if !scrolled {
            self.scroll_up(1);
        }
        self.cursor.x = self.left_and_right_margins.start;
        self.cursor.seqno = seqno;
        self.wrap_next = false;
    }

    /// `write_ascii_run` for a flood line that fits the rest of the bottom
    /// row (ft-wd6cy): the run appended under the flood's pen, with the
    /// cursor and pending wrap `write_ascii_run` leaves. What that also
    /// records (the printed cell, the junction) the line feed after every
    /// flood line clears. Returns false, having written nothing, otherwise.
    /// `pen` is the flood's, classified at its first use (`None` until
    /// then, `Some(None)` for a pen that must take the per-run path).
    #[inline]
    fn flood_write(
        &mut self,
        text: &[u8],
        pen: &mut Option<Option<crate::pagegrid::native::FloodPen>>,
        bottom: VisibleRowIndex,
    ) -> bool {
        let x = self.cursor.x;
        let right_margin = self.left_and_right_margins.end;
        if self.wrap_next || text.len() > right_margin.saturating_sub(x) {
            return false;
        }
        let Some(pen) =
            pen.get_or_insert_with(|| crate::pagegrid::native::FloodPen::new(&self.pen))
        else {
            return false;
        };
        let seqno = self.seqno;
        if !self
            .state
            .screen
            .flood_ascii_cell_run(x, bottom, text, pen, seqno)
        {
            return false;
        }
        self.advance_past_flood_run(x + text.len());
        true
    }

    /// The cursor after [`Self::flood_write`] wrote a run ending before
    /// `next_x`.
    #[inline]
    fn advance_past_flood_run(&mut self, next_x: usize) {
        if next_x < self.left_and_right_margins.end {
            self.cursor.x = next_x;
            self.wrap_next = false;
        } else {
            // It ends on the right margin: a wrap pends, or without autowrap
            // the cursor stays on that column.
            self.cursor.x = next_x - 1;
            self.wrap_next = self.dec_auto_wrap;
        }
    }

    /// [`Self::flood_line_feed`] and then [`Self::flood_text`] of `text`, a
    /// whole flood line, in one step where the line fits the rest of the
    /// new bottom row: the scroll's new row takes the run directly
    /// ([`crate::screen::Screen::flood_scroll_line_with_run`]). Always
    /// performs the line feed; returns whether it wrote `text` too.
    #[inline]
    fn flood_line_feed_with_run(
        &mut self,
        text: &[u8],
        pen: &mut Option<Option<crate::pagegrid::native::FloodPen>>,
        plan: Option<&crate::screen::FloodScroll>,
        bidi_mode: &crate::config::BidiMode,
    ) -> bool {
        // Where the cursor is after the line feed, which clears any
        // pending wrap, and where `flood_write` would write the run.
        let x = self
            .cursor
            .x
            .min(self.screen().physical_cols.saturating_sub(1));
        let applies = !text.is_empty()
            && text.len() <= self.left_and_right_margins.end.saturating_sub(x)
            && self.print.is_empty()
            && self.left_and_right_margins.contains(&self.cursor.x);
        let Some(plan) = plan.filter(|_| applies) else {
            self.flood_line_feed_declined(bidi_mode, plan);
            return false;
        };
        let Some(flood_pen) =
            pen.get_or_insert_with(|| crate::pagegrid::native::FloodPen::new(&self.pen))
        else {
            self.flood_line_feed_declined(bidi_mode, Some(plan));
            return false;
        };
        let seqno = self.seqno;
        let Some(written) = self
            .state
            .screen
            .flood_scroll_line_with_run(plan, seqno, bidi_mode, x, text, flood_pen)
        else {
            // Nothing changed: the general line feed scrolls.
            self.flood_line_feed_declined(bidi_mode, None);
            return false;
        };
        // What `flood_line_feed` leaves, with an empty print buffer.
        self.ascii_junction = None;
        self.cursor.x = x;
        self.cursor.seqno = seqno;
        self.wrap_next = false;
        self.last_printed = None;
        if written {
            self.advance_past_flood_run(x + text.len());
        }
        written
    }

    /// [`Self::flood_line_feed`] where [`Self::flood_line_feed_with_run`]
    /// declines, out of line: inline, its three copies made the frame of
    /// every line that takes the fused step.
    #[cold]
    #[inline(never)]
    fn flood_line_feed_declined(
        &mut self,
        bidi_mode: &crate::config::BidiMode,
        plan: Option<&crate::screen::FloodScroll>,
    ) {
        self.flood_line_feed(bidi_mode, plan);
    }

    /// `control(LineFeed)` within a line-feed flood: on the bottom row of a
    /// full-screen region, without newline or origin mode, the line feed
    /// scrolls and the cursor keeps its row and column.
    #[inline]
    fn flood_line_feed(
        &mut self,
        bidi_mode: &crate::config::BidiMode,
        plan: Option<&crate::screen::FloodScroll>,
    ) {
        self.flush_print();
        if !self.left_and_right_margins.contains(&self.cursor.x) {
            Performer::control(self, ControlCode::LineFeed);
            self.last_printed = None;
            return;
        }
        let seqno = self.seqno;
        // `scroll_up`'s page-engine path, its checks made once for the flood.
        let scrolled =
            plan.is_some_and(|plan| self.state.screen.flood_scroll_line(plan, seqno, bidi_mode));
        if !scrolled {
            self.scroll_up(1);
        }
        // `new_line`'s cursor move, within the bottom row.
        let cols = self.screen().physical_cols;
        self.cursor.x = self.cursor.x.min(cols.saturating_sub(1));
        self.cursor.seqno = seqno;
        self.wrap_next = false;
        self.last_printed = None;
    }

    /// The first grapheme flushed after `write_ascii_run` wrote a run
    /// straight into the rows, with no flush in between: an escape sequence
    /// the parser ignored dispatches nothing, so nothing flushed. Had the run
    /// stayed in `print`, `Graphemes` would have segmented it together with
    /// `g`, so `g` joins the run's last cell when the two form one grapheme,
    /// exactly as that segmentation prints it, NFC normalization included,
    /// which `recluster_at_cursor` does not apply. (It also picked the cell
    /// before the run's last one when autowrap was off and the cursor stayed
    /// on the last column: ft-yccm0.3.2.2, found by the M.7 campaign, seed
    /// 20349669; ft-0b8ux has since fixed that.) Returns false, changing
    /// nothing, when they do not form one grapheme.
    fn merge_into_junction(&mut self, cell: PrintedCell, g: &str, seqno: usize) -> bool {
        let right_margin = self.left_and_right_margins.end;
        let dec_auto_wrap = self.dec_auto_wrap;
        let junction = {
            let screen = self.screen_mut();
            let phys = screen.phys_row(cell.y);
            // The visible cell left of `idx + 1` is the junction cell itself.
            screen.with_merge_candidate(phys, cell.idx.saturating_add(1), false, |candidate| {
                let candidate = candidate?;
                (candidate.idx == cell.idx).then(|| {
                    (
                        candidate.text.to_string(),
                        candidate.width,
                        candidate.attrs(),
                    )
                })
            })
        };
        let Some((text, width, attrs)) = junction else {
            return false;
        };
        let mut combined = format!("{text}{g}");
        // Normalizing the whole buffer would have composed across the
        // junction too; the run's other characters are starters, so this
        // combining sequence normalizes on its own.
        if self.batch_config.normalize_output_to_unicode_nfc
            && is_nfc_quick(combined.chars()) != IsNormalized::Yes
        {
            combined = combined.nfc().collect();
        }
        if Graphemes::new(combined.as_str()).count() != 1 {
            return false;
        }
        if combined.len() > self.batch_config.maximum_cell_grapheme_bytes {
            self.cell_grapheme_limit_exceeded = true;
            return true;
        }
        let combined_width = grapheme_column_width(&combined, Some(&self.unicode_version));
        if !(width..=2).contains(&combined_width) {
            return false;
        }
        let ends_in_zwj = combined.ends_with('\u{200d}');
        if ends_in_zwj {
            self.zwj_tail_cell_possible = true;
        }
        // ft-b35o7: widened on the right margin's column, it no longer fits.
        // Without autowrap `g` then goes on alone, and is dropped as a
        // zero-width grapheme that widens nothing.
        if self.widened_grapheme_overflows(cell.idx, width, combined_width) {
            return self.wrap_widened_grapheme(&combined, combined_width, attrs, seqno);
        }
        let (cursor_x, wrap_next) = {
            let screen = self.screen_mut();
            let phys = screen.phys_row(cell.y);
            screen.merge_grapheme(phys, cell.idx, &combined, combined_width, attrs, seqno);
            // The cursor as printing `combined` at `idx` leaves it.
            let next_x = cell.idx.saturating_add(combined_width);
            if next_x >= right_margin {
                (cell.idx, dec_auto_wrap)
            } else {
                (next_x, false)
            }
        };
        self.cursor.x = cursor_x;
        self.wrap_next = wrap_next;
        self.note_printed(cell.y, cell.idx, combined_width, ends_in_zwj);
        true
    }

    /// ConPTY, at the time of writing, does something horrible to rewrite
    /// `ESC k TITLE ST` into something completely different and out-of-order,
    /// and critically, removes the ST.
    /// The result is that our hack to accumulate the tmux title gets stuck
    /// in a mode where all printable output is accumulated for the title.
    /// To combat this, we pop_tmux_title_state when we're obviously moving
    /// to different escape sequence parsing states.
    /// <https://github.com/wezterm/wezterm/issues/2442>
    #[inline]
    fn pop_tmux_title_state(&mut self) {
        // Every control and SGR lands here; the slot is almost always empty.
        if self.accumulating_title.is_none() {
            return;
        }
        if let Some(title) = self.accumulating_title.take() {
            log::debug!("ST never received for pending tmux title escape sequence: {title:?}");
        }
    }

    pub fn perform(&mut self, action: Action) {
        if self.native_execution_limit_exceeded {
            return;
        }
        debug!("perform {:?}", action);
        if self.suppress_initial_title_change {
            match &action {
                Action::OperatingSystemCommand(osc) => match **osc {
                    OperatingSystemCommand::SetIconNameAndWindowTitle(_) => {
                        debug!("suppressed {:?}", osc);
                        self.suppress_initial_title_change = false;
                        return;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        // Printing only buffers text, and SGR only changes the pen. Every other
        // action may move the cursor, scroll, or rewrite the cell
        // `last_printed` names, so it is forgotten once that action has run
        // (actions flush pending print first, which records a new cell).
        let keeps_last_printed = matches!(
            action,
            Action::Print(_) | Action::PrintString(_) | Action::CSI(CSI::Sgr(_))
        );
        self.perform_action(action);
        if !keeps_last_printed {
            self.last_printed = None;
        }
    }

    fn perform_action(&mut self, action: Action) {
        match action {
            Action::Print(c) => self.print(c),
            Action::PrintString(s) => self.print_string(&s),
            Action::Control(code) => self.control(code),
            Action::DeviceControl(ctrl) => self.device_control(ctrl),
            Action::OperatingSystemCommand(osc) => self.osc_dispatch(*osc),
            Action::Esc(esc) => self.esc_dispatch(esc),
            Action::CSI(csi) => self.csi_dispatch(csi),
            Action::Sixel(sixel) => {
                if self.config.feature_profile()
                    == crate::config::TerminalFeatureProfile::NativeText
                {
                    return;
                }
                // FND-017: a sixel renders an image at the current cursor, so any
                // buffered text must be committed (and the cursor advanced) first
                // — exactly as the KittyImage arm below already does. Without this
                // flush, a preceding `Print` still sitting in `self.print` leaves
                // the cursor un-advanced, the sixel lands on the wrong column, and
                // the same bytes render differently depending on how they were
                // chunked across `advance_bytes` calls (the print buffer is flushed
                // at each call boundary by the Performer's Drop). Flushing here
                // makes sixel placement chunk-boundary-invariant.
                self.flush_print();
                self.sixel(sixel)
            }
            Action::XtGetTcap(names) => self.xt_get_tcap(names),
            Action::KittyImage(img) => {
                if self.config.feature_profile()
                    == crate::config::TerminalFeatureProfile::NativeText
                {
                    return;
                }
                self.flush_print();
                if let Err(err) = self.kitty_img(*img) {
                    log::error!("kitty_img: {:#}", err);
                }
            }
        }
    }

    fn device_control(&mut self, ctrl: DeviceControlMode) {
        self.pop_tmux_title_state();
        match &ctrl {
            DeviceControlMode::ShortDeviceControl(s) => {
                match (s.byte, s.intermediates.as_slice()) {
                    (b'q', &[b'$']) => {
                        // DECRQSS - Request Status String
                        // https://vt100.net/docs/vt510-rm/DECRQSS.html
                        // The response is described here:
                        // https://vt100.net/docs/vt510-rm/DECRPSS.html
                        // but note that *that* text has the validity value
                        // inverted; there's a note about this in the xterm
                        // ctlseqs docs.
                        match s.data.as_slice() {
                            &[b'"', b'p'] => {
                                // DECSCL - select conformance level
                                write!(self.writer, "{}1$r65;1\"p{}", DCS, ST).ok();
                                self.writer.flush().ok();
                            }
                            &[b'r'] => {
                                // DECSTBM - top and bottom margins
                                let margins = self.top_and_bottom_margins.clone();
                                write!(
                                    self.writer,
                                    "{}1$r{};{}r{}",
                                    DCS,
                                    margins.start + 1,
                                    margins.end,
                                    ST
                                )
                                .ok();
                                self.writer.flush().ok();
                            }
                            &[b's'] => {
                                // DECSLRM - left and right margins
                                let margins = self.left_and_right_margins.clone();
                                write!(
                                    self.writer,
                                    "{}1$r{};{}s{}",
                                    DCS,
                                    margins.start + 1,
                                    margins.end,
                                    ST
                                )
                                .ok();
                                self.writer.flush().ok();
                            }
                            _ => {
                                if self.config.log_unknown_escape_sequences() {
                                    log::warn!("unhandled DECRQSS {:?}", s);
                                }
                                // Reply that the request is invalid
                                write!(self.writer, "{}0$r{}", DCS, ST).ok();
                                self.writer.flush().ok();
                            }
                        }
                    }
                    _ => {
                        if self.config.log_unknown_escape_sequences() {
                            log::warn!("unhandled {:?}", s);
                        }
                    }
                }
            }
            _ => match self.device_control_handler.as_mut() {
                Some(handler) => handler.handle_device_control(ctrl),
                None => {
                    if self.config.log_unknown_escape_sequences() {
                        log::warn!("unhandled {:?}", ctrl);
                    }
                }
            },
        }
    }

    /// Draw a character to the screen
    fn print(&mut self, c: char) {
        // We buffer up the chars to increase the chances of correctly grouping graphemes into cells
        // Read once per batch, not per character (ft-yccm0.2.4).
        let max_title_len = self.batch_config.max_accumulating_title_len;
        if let Some(title) = self.accumulating_title.as_mut() {
            if title
                .len()
                .checked_add(c.len_utf8())
                .is_some_and(|next_len| next_len <= max_title_len)
            {
                title.push(c);
            } else {
                // Title exceeded cap — discard accumulation to prevent unbounded growth
                // from malicious or malformed escape sequences.
                log::warn!(
                    "accumulating_title exceeded {} byte cap, discarding",
                    max_title_len
                );
                self.accumulating_title.take();
            }
        } else {
            self.print.push(c);
        }
    }

    fn print_string(&mut self, s: &str) {
        if self.accumulating_title.is_some() {
            for c in s.chars() {
                self.print(c);
            }
        } else {
            self.print.push_str(s);
        }
    }

    fn control(&mut self, control: ControlCode) {
        let seqno = self.seqno;
        self.pop_tmux_title_state();
        self.flush_print();
        match control {
            ControlCode::LineFeed | ControlCode::VerticalTab | ControlCode::FormFeed => {
                if self.left_and_right_margins.contains(&self.cursor.x) {
                    self.new_line(false);
                } else {
                    // Do move down, but don't trigger a scroll when we're
                    // outside of the left/right margins
                    let old_y = self.cursor.y;
                    let y = if old_y == self.top_and_bottom_margins.end - 1 {
                        old_y
                    } else {
                        (old_y + 1).min(self.screen().physical_rows as i64 - 1)
                    };
                    self.screen_mut().dirty_line(old_y, seqno);
                    self.screen_mut().dirty_line(y, seqno);
                    self.cursor.y = y;
                    self.wrap_next = false;
                }
                if self.newline_mode {
                    self.cursor.x = 0;
                    self.clear_semantic_attribute_due_to_movement();
                }
            }
            ControlCode::CarriageReturn => {
                if self.cursor.x >= self.left_and_right_margins.start {
                    self.cursor.x = self.left_and_right_margins.start;
                } else {
                    self.cursor.x = 0;
                }
                let y = self.cursor.y;
                self.wrap_next = false;
                self.clear_semantic_attribute_due_to_movement();
                self.screen_mut().dirty_line(y, seqno);
            }

            ControlCode::Backspace => {
                if self.reverse_wraparound_mode
                    && self.dec_auto_wrap
                    && self.cursor.x == self.left_and_right_margins.start
                    && self.cursor.y == self.top_and_bottom_margins.start
                {
                    // Backspace off the top-left wraps around to the bottom right
                    let x_pos = Position::Absolute(self.left_and_right_margins.end as i64 - 1);
                    let y_pos = Position::Absolute(self.top_and_bottom_margins.end - 1);
                    self.set_cursor_pos(&x_pos, &y_pos);
                } else if self.reverse_wraparound_mode
                    && self.dec_auto_wrap
                    && self.cursor.x <= self.left_and_right_margins.start
                {
                    // Backspace off the left wraps around to the prior line on the right
                    let x_pos = Position::Absolute(self.left_and_right_margins.end as i64 - 1);
                    let y_pos = Position::Relative(-1);
                    self.set_cursor_pos(&x_pos, &y_pos);
                } else if self.reverse_wraparound_mode
                    && self.dec_auto_wrap
                    && self.cursor.x == self.left_and_right_margins.end - 1
                    && self.wrap_next
                {
                    // If the cursor is in the last column and a character was
                    // just output and reverse-wraparound is on then backspace
                    // by 1 cancels the pending wrap.
                    self.wrap_next = false;
                } else if self.cursor.x == self.left_and_right_margins.start {
                    // Respect the left margin and don't BS outside it
                } else {
                    self.set_cursor_pos(&Position::Relative(-1), &Position::Relative(0));
                }
            }
            ControlCode::HorizontalTab => self.c0_horizontal_tab(),
            ControlCode::HTS => self.c1_hts(),
            ControlCode::IND => self.c1_index(),
            ControlCode::NEL => self.c1_nel(),
            ControlCode::Bell => {
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::Bell);
                } else {
                    log::info!("Ding! (this is the bell)");
                }
            }
            ControlCode::RI => self.c1_reverse_index(),

            // wezterm only supports UTF-8, so does not support the
            // DEC National Replacement Character Sets.  However, it does
            // support the DEC Special Graphics character set used by
            // numerous ncurses applications.  DEC Special Graphics can be
            // selected by ASCII Shift Out (0x0E, ^N) or by setting G0
            // via ESC ( 0 .
            ControlCode::ShiftIn => {
                self.shift_out = false;
            }
            ControlCode::ShiftOut => {
                self.shift_out = true;
            }

            ControlCode::Enquiry => {
                let response = self.config.enq_answerback();
                if response.len() > 0 {
                    write!(self.writer, "{}", response).ok();
                    self.writer.flush().ok();
                }
            }

            ControlCode::Null => {}

            _ => {
                if self.config.log_unknown_escape_sequences() {
                    log::warn!("unhandled ControlCode {:?}", control);
                }
            }
        }
    }

    fn cursor_left(&mut self, n: u32) {
        if n == 0 {
            return;
        }

        if self.reverse_wraparound_mode && self.dec_auto_wrap {
            for _ in 0..n {
                self.control(ControlCode::Backspace);
            }
            return;
        }

        if self.cursor.x < self.left_and_right_margins.start {
            for _ in 0..n {
                let prior = (self.cursor.x, self.cursor.y, self.wrap_next);
                self.control(ControlCode::Backspace);
                if prior == (self.cursor.x, self.cursor.y, self.wrap_next) {
                    break;
                }
            }
            return;
        }

        let min_x = self.left_and_right_margins.start;
        let new_x = self.cursor.x.saturating_sub(n as usize).max(min_x);
        if new_x != self.cursor.x {
            self.cursor.x = new_x;
            self.cursor.seqno = self.seqno;
            self.wrap_next = false;
        }
    }

    fn csi_dispatch(&mut self, csi: CSI) {
        self.pop_tmux_title_state();
        self.flush_print();
        if !self.admit_native_csi_work(&csi) {
            return;
        }
        match csi {
            CSI::Sgr(sgr) => self.state.perform_csi_sgr(sgr),
            CSI::Cursor(frankenterm_escape_parser::csi::Cursor::Left(n)) => {
                // We treat CUB (Cursor::Left) the same as Backspace as
                // that is what xterm does.
                // <https://github.com/wezterm/wezterm/issues/1273>
                self.cursor_left(n);
            }
            CSI::Cursor(cursor) => self.state.perform_csi_cursor(cursor),
            CSI::Edit(edit) => self.state.perform_csi_edit(edit),
            CSI::Mode(mode) => self.state.perform_csi_mode(mode),
            CSI::Device(dev) => self.state.perform_device(*dev),
            CSI::Mouse(mouse) => error!("mouse report sent by app? {:?}", mouse),
            CSI::Window(window) => self.state.perform_csi_window(*window),
            CSI::SelectCharacterPath(CharacterPath::ImplementationDefault, _) => {
                self.state.bidi_hint.take();
            }
            CSI::SelectCharacterPath(CharacterPath::LeftToRightOrTopToBottom, _) => {
                self.state
                    .bidi_hint
                    .replace(ParagraphDirectionHint::LeftToRight);
            }
            CSI::SelectCharacterPath(CharacterPath::RightToLeftOrBottomToTop, _) => {
                self.state
                    .bidi_hint
                    .replace(ParagraphDirectionHint::RightToLeft);
            }
            CSI::Keyboard(Keyboard::SetKittyState { flags, mode }) => {
                if self.config.enable_kitty_keyboard() {
                    let current_flags = match self.screen().keyboard_stack.last() {
                        Some(KeyboardEncoding::Kitty(flags)) => *flags,
                        _ => KittyKeyboardFlags::NONE,
                    };
                    let flags = match mode {
                        KittyKeyboardMode::AssignAll => flags,
                        KittyKeyboardMode::SetSpecified => current_flags | flags,
                        KittyKeyboardMode::ClearSpecified => current_flags - flags,
                    };
                    self.screen_mut().keyboard_stack.pop();
                    self.screen_mut()
                        .keyboard_stack
                        .push(KeyboardEncoding::Kitty(flags));
                }
            }
            CSI::Keyboard(Keyboard::PushKittyState { flags, mode }) => {
                if self.config.enable_kitty_keyboard() {
                    let current_flags = match self.screen().keyboard_stack.last() {
                        Some(KeyboardEncoding::Kitty(flags)) => *flags,
                        _ => KittyKeyboardFlags::NONE,
                    };
                    let flags = match mode {
                        KittyKeyboardMode::AssignAll => flags,
                        KittyKeyboardMode::SetSpecified => current_flags | flags,
                        KittyKeyboardMode::ClearSpecified => current_flags - flags,
                    };
                    let screen = self.screen_mut();
                    screen.keyboard_stack.push(KeyboardEncoding::Kitty(flags));
                    if screen.keyboard_stack.len() > 128 {
                        screen.keyboard_stack.remove(0);
                    }
                }
            }
            CSI::Keyboard(Keyboard::PopKittyState(n)) => {
                // Popping an already empty stack is inert, including when
                // Kitty support is disabled. Truncation preserves all effects
                // without looping over an untrusted u32 count.
                let stack = &mut self.screen_mut().keyboard_stack;
                stack.truncate(stack.len().saturating_sub(n as usize));
            }
            CSI::Keyboard(Keyboard::QueryKittySupport) => {
                if self.config.enable_kitty_keyboard() {
                    let flags = match self.screen().keyboard_stack.last() {
                        Some(KeyboardEncoding::Kitty(flags)) => *flags,
                        _ => KittyKeyboardFlags::NONE,
                    };
                    write!(self.writer, "\x1b[?{}u", flags.bits()).ok();
                    self.writer.flush().ok();
                }
            }
            CSI::Keyboard(Keyboard::ReportKittyState(_)) => {
                // This is a response to QueryKittySupport and it is invalid for us
                // to receive it. Just ignore it.
            }
            CSI::Unspecified(unspec) => {
                if self.config.log_unknown_escape_sequences() {
                    log::warn!("unknown unspecified CSI: {:?}", format!("{}", unspec));
                }
            }
        };
    }

    fn esc_dispatch(&mut self, esc: Esc) {
        let seqno = self.seqno;
        self.flush_print();
        if self.native_work_remaining.is_some() {
            let cols = self.screen().physical_cols;
            let rows = self.screen().physical_rows;
            let cost = match esc {
                Esc::Code(EscCode::DecScreenAlignmentDisplay) => cols.saturating_mul(rows),
                Esc::Code(EscCode::FullReset) => rows
                    .saturating_mul(2)
                    .saturating_add(self.config.scrollback_size())
                    .saturating_mul(cols),
                _ => 0,
            };
            if !self.admit_native_work(cost) {
                return;
            }
        }
        if esc != Esc::Code(EscCode::StringTerminator) {
            self.pop_tmux_title_state();
        }
        match esc {
            Esc::Code(EscCode::StringTerminator) => {
                // String Terminator (ST); for the most part has nothing to do here, as its purpose is
                // handled implicitly through a state transition in the vtparse state tables.
                if let Some(title) = self.accumulating_title.take() {
                    self.osc_dispatch(OperatingSystemCommand::SetIconNameAndWindowTitle(title));
                }
            }
            Esc::Code(EscCode::TmuxTitle) => {
                self.accumulating_title.replace(String::new());
            }
            Esc::Code(EscCode::DecApplicationKeyPad) => {
                debug!("DECKPAM on");
                self.application_keypad = true;
            }
            Esc::Code(EscCode::DecNormalKeyPad) => {
                debug!("DECKPAM off");
                self.application_keypad = false;
            }
            Esc::Code(EscCode::ReverseIndex) => self.c1_reverse_index(),
            Esc::Code(EscCode::Index) => self.c1_index(),
            Esc::Code(EscCode::NextLine) => self.c1_nel(),
            Esc::Code(EscCode::HorizontalTabSet) => self.c1_hts(),
            Esc::Code(EscCode::DecLineDrawingG0) => {
                self.g0_charset = CharSet::DecLineDrawing;
            }
            Esc::Code(EscCode::AsciiCharacterSetG0) => {
                self.g0_charset = CharSet::Ascii;
            }
            Esc::Code(EscCode::UkCharacterSetG0) => {
                self.g0_charset = CharSet::Uk;
            }
            Esc::Code(EscCode::DecLineDrawingG1) => {
                self.g1_charset = CharSet::DecLineDrawing;
            }
            Esc::Code(EscCode::AsciiCharacterSetG1) => {
                self.g1_charset = CharSet::Ascii;
            }
            Esc::Code(EscCode::UkCharacterSetG1) => {
                self.g1_charset = CharSet::Uk;
            }
            Esc::Code(EscCode::DecSaveCursorPosition) => self.dec_save_cursor(),
            Esc::Code(EscCode::DecRestoreCursorPosition) => self.dec_restore_cursor(),

            // SPA and EPA (ECMA-48 8.3.142, 8.3.49), as xterm's CASE_SPA and
            // CASE_EPA (charproc.c) take them: the cells printed in between
            // are protected, and SPA's mode makes ED, EL and ECH keep them
            // until DECSCA, a reset or an erase of the whole screen that
            // finds none changes the mode.
            Esc::Code(EscCode::StartOfGuardedArea) => {
                self.protected_mode = ProtectedMode::Iso;
                self.pen.set_protected(true);
            }
            Esc::Code(EscCode::EndOfGuardedArea) => {
                self.pen.set_protected(false);
            }

            Esc::Code(EscCode::DecDoubleHeightTopHalfLine) => {
                let idx = self.screen.phys_row(self.cursor.y);
                self.screen
                    .set_line_size(idx, LineSize::DoubleHeightTop, seqno);
            }
            Esc::Code(EscCode::DecDoubleHeightBottomHalfLine) => {
                let idx = self.screen.phys_row(self.cursor.y);
                self.screen
                    .set_line_size(idx, LineSize::DoubleHeightBottom, seqno);
            }
            Esc::Code(EscCode::DecDoubleWidthLine) => {
                let idx = self.screen.phys_row(self.cursor.y);
                self.screen.set_line_size(idx, LineSize::DoubleWidth, seqno);
            }
            Esc::Code(EscCode::DecSingleWidthLine) => {
                let idx = self.screen.phys_row(self.cursor.y);
                self.screen.set_line_size(idx, LineSize::Single, seqno);
            }

            Esc::Code(EscCode::DecScreenAlignmentDisplay) => {
                // This one is just to make vttest happy;
                // its original purpose was for aligning the CRT.
                // https://vt100.net/docs/vt510-rm/DECALN.html

                let screen = self.screen_mut();
                for y in 0..screen.physical_rows as VisibleRowIndex {
                    let line_idx = screen.phys_row(y);
                    // Natively on page-engine rows (ft-yccm0.3.3.4).
                    screen.fill_alignment_row(line_idx, seqno);
                }

                self.top_and_bottom_margins = 0..self.screen().physical_rows as VisibleRowIndex;
                self.left_and_right_margins = 0..self.screen().physical_cols;
                self.cursor = Default::default();
            }

            // RIS resets a device to its initial state, i.e. the state it has after it is switched
            // on. This may imply, if applicable: remove tabulation stops, remove qualified areas,
            // reset graphic rendition, erase all positions, move active position to first
            // character position of first line.
            Esc::Code(EscCode::FullReset) => {
                let seqno = self.seqno;
                self.pen = Default::default();
                self.protected_mode = ProtectedMode::Off;
                self.cursor = Default::default();
                self.wrap_next = false;
                self.clear_semantic_attribute_on_newline = false;
                self.last_semantic_command_status = None;
                self.insert = false;
                self.dec_auto_wrap = true;
                self.saved_dec_private_modes.clear();
                self.reverse_wraparound_mode = false;
                self.reverse_video_mode = false;
                self.dec_origin_mode = false;
                self.use_private_color_registers_for_each_graphic = false;
                self.color_map = default_color_map();
                self.application_cursor_keys = false;
                self.sixel_display_mode = false;
                self.dec_ansi_mode = false;
                self.application_keypad = false;
                self.bracketed_paste = false;
                self.focus_tracking = false;
                self.mouse_tracking = false;
                self.mouse_encoding = MouseEncoding::X10;
                self.keyboard_encoding = KeyboardEncoding::Xterm;
                // A program that enabled modifyOtherKeys and exited uncleanly
                // leaves ctrl keys emitting sequences the shell cannot read;
                // RIS is the recovery, so it must clear this (upstream
                // WezTerm fe3006aef).
                self.modify_other_keys = None;
                self.sixel_scrolls_right = false;
                self.any_event_mouse = false;
                self.button_event_mouse = false;
                self.current_mouse_buttons.clear();
                self.cursor_visible = true;
                self.g0_charset = CharSet::Ascii;
                self.g1_charset = CharSet::Ascii;
                self.shift_out = false;
                self.newline_mode = false;
                self.tabs = TabStop::new(self.screen().physical_cols, 8);
                self.palette.take();
                self.top_and_bottom_margins = 0..self.screen().physical_rows as VisibleRowIndex;
                self.left_and_right_margins = 0..self.screen().physical_cols;
                self.left_and_right_margin_mode = false;
                self.bidi_enabled.take();
                self.bidi_hint.take();
                self.unicode_version = self.config.unicode_version();
                self.unicode_version_stack.clear();
                self.suppress_initial_title_change = false;
                self.accumulating_title.take();
                self.progress = Progress::default();

                self.screen.full_reset();
                self.screen.activate_alt_screen(seqno);
                self.erase_in_display(EraseInDisplay::EraseDisplay);
                self.screen.activate_primary_screen(seqno);
                self.erase_in_display(EraseInDisplay::EraseScrollback);
                self.erase_in_display(EraseInDisplay::EraseDisplay);
                self.palette_did_change();
            }

            _ => {
                if self.config.log_unknown_escape_sequences() {
                    log::warn!("ESC: unhandled {:?}", esc);
                }
            }
        }
    }

    fn osc52_write_selection(&self, selection: Selection, selection_data: Option<String>) {
        // A newer terminal request supersedes consent for the prior bytes.
        self.osc52_prompt.replace(None);
        // Clearing a selection is also a clipboard write. Route both forms
        // through the same policy gate, treating a clear as a zero-byte payload
        // while preserving None versus Some("") for the clipboard handler.
        let policy = self.config.osc52_write_policy();
        let max_bytes = self.config.osc52_write_max_bytes();
        let outcome = crate::config::route_osc52_write(
            selection_data.as_deref().unwrap_or_default().as_bytes(),
            policy,
            max_bytes,
        );
        match outcome {
            crate::config::Osc52WriteOutcome::Allow { .. } => {
                let selection = selection_to_selection(selection);
                if self
                    .set_clipboard_contents(selection, selection_data)
                    .is_err()
                {
                    // Callback errors may embed clipboard data. Only the
                    // finite selection target belongs in this diagnostic.
                    error!("OSC 52 clipboard callback failed (selection={selection:?})");
                }
            }
            crate::config::Osc52WriteOutcome::Prompt { .. } => {
                let admitted = (|| -> anyhow::Result<()> {
                    let clipboard = self
                        .clipboard
                        .as_ref()
                        .ok_or(crate::Osc52PromptError::Unavailable)?;
                    let request = crate::Osc52ClipboardRequest::new(
                        self.config.clone(),
                        selection_to_selection(selection),
                        selection_data,
                    )?;
                    self.osc52_prompt.replace(Some(request.clone()));
                    if clipboard.request_contents(request.clone()).is_err() {
                        request.cancel();
                        return Err(crate::Osc52PromptError::Unavailable.into());
                    }
                    log::info!(
                        "OSC 52 consent queued request={} bytes={}",
                        request.id(),
                        request.decoded_bytes()
                    );
                    Ok(())
                })();
                if admitted.is_err() {
                    self.osc52_prompt.replace(None);
                    error!("OSC 52 consent unavailable or refused; no clipboard effect");
                }
            }
            crate::config::Osc52WriteOutcome::DenyByPolicy => {
                log::debug!(
                    "OSC 52 write denied by operator policy (selection={:?})",
                    selection
                );
            }
            crate::config::Osc52WriteOutcome::DenyOversized {
                decoded_len,
                max_bytes,
            } => {
                log::warn!(
                    "OSC 52 write rejected: payload {decoded_len} bytes \
                     exceeds osc52_write_max_bytes={max_bytes}"
                );
            }
        }
    }

    fn osc_dispatch(&mut self, osc: OperatingSystemCommand) {
        self.pop_tmux_title_state();
        self.flush_print();
        match osc {
            OperatingSystemCommand::SetIconNameSun(title)
            | OperatingSystemCommand::SetIconName(title) => {
                if title.is_empty() {
                    self.icon_title = None;
                } else {
                    self.icon_title = Some(title);
                }
                let title = self.icon_title.clone();
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::IconTitleChanged(title));
                }
            }
            OperatingSystemCommand::SetIconNameAndWindowTitle(title) => {
                self.icon_title.take();
                self.title = title.clone();
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::WindowTitleChanged(title.clone()));
                    handler.alert(Alert::IconTitleChanged(Some(title)));
                }
            }

            OperatingSystemCommand::SetWindowTitleSun(title)
            | OperatingSystemCommand::SetWindowTitle(title) => {
                self.title = title.clone();
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::WindowTitleChanged(title));
                }
            }
            OperatingSystemCommand::SetHyperlink(link) => {
                self.set_hyperlink(link);
            }
            OperatingSystemCommand::Unspecified(unspec) => {
                if self.config.log_unknown_escape_sequences() {
                    let mut output = String::new();
                    write!(&mut output, "Unhandled OSC ").ok();

                    for item in unspec {
                        write!(&mut output, " {}", String::from_utf8_lossy(&item)).ok();
                    }
                    log::warn!("{}", output);
                }
            }

            OperatingSystemCommand::ClearSelection(selection) => {
                self.osc52_write_selection(selection, None);
            }
            OperatingSystemCommand::QuerySelection(selection) => {
                // Privacy default for OSC 52 reads: this layer has no read
                // approval UI or clipboard-read API, so respond with the same
                // empty payload shape as a genuine empty clipboard.
                write!(self.writer, "\x1b]52;{selection};\x1b\\").ok();
                self.writer.flush().ok();
            }
            OperatingSystemCommand::SetSelection(selection, selection_data) => {
                self.osc52_write_selection(selection, Some(selection_data));
            }
            OperatingSystemCommand::ITermProprietary(iterm) => match iterm {
                ITermProprietary::RequestCellSize => {
                    let screen = self.screen();
                    let height = screen.physical_rows;
                    let width = screen.physical_cols;

                    let scale = if screen.dpi == 0 {
                        1.0
                    } else {
                        // Since iTerm2 is a macOS specific piece
                        // of software, it uses the macOS default dpi
                        // if 72 for the basis of its scale, regardless
                        // of the host base dpi.
                        screen.dpi as f32 / 72.
                    };
                    let width_f = (self.pixel_width as f32 / width.max(1) as f32) / scale;
                    let height_f = (self.pixel_height as f32 / height.max(1) as f32) / scale;

                    let response = OperatingSystemCommand::ITermProprietary(
                        ITermProprietary::ReportCellSize {
                            width_pixels: NotNan::new(width_f).unwrap_or_default(),
                            height_pixels: NotNan::new(height_f).unwrap_or_default(),
                            scale: if screen.dpi == 0 {
                                None
                            } else {
                                NotNan::new(scale).ok()
                            },
                        },
                    );
                    write!(self.writer, "{}", response).ok();
                    self.writer.flush().ok();
                }
                ITermProprietary::File(image) => {
                    if self.config.feature_profile()
                        != crate::config::TerminalFeatureProfile::NativeText
                    {
                        self.set_image(*image);
                    }
                }
                ITermProprietary::SetUserVar { name, value } => {
                    let maximum = self.config.max_user_vars();
                    if maximum != 0 {
                        // HashMap iteration is randomized, so choose the
                        // lexicographically smallest key when deterministic
                        // eviction is required. This keeps guardian replay
                        // byte-for-byte equivalent to the live model.
                        if !self.user_vars.contains_key(&*name) {
                            while self.user_vars.len() >= maximum {
                                let Some(evicted) = self.user_vars.keys().min().cloned() else {
                                    break;
                                };
                                self.user_vars.remove(&evicted);
                            }
                        }
                        self.user_vars.insert(name.clone(), value.clone());
                        if let Some(handler) = self.alert_handler.as_mut() {
                            handler.alert(Alert::SetUserVar { name, value });
                        }
                    }
                }
                ITermProprietary::UnicodeVersion(ITermUnicodeVersionOp::Set(n)) => {
                    self.unicode_version.version = n;
                }
                ITermProprietary::UnicodeVersion(ITermUnicodeVersionOp::Push(label)) => {
                    // Cap stack depth to prevent unbounded growth from
                    // unbalanced Push operations in long-running sessions.
                    let maximum = self.config.max_unicode_version_stack_depth();
                    if maximum == 0 {
                        log::warn!(
                            "unicode version stack depth limit ({}) reached, \
                             rejecting push",
                            maximum
                        );
                    } else {
                        let remove_count = self
                            .unicode_version_stack
                            .len()
                            .saturating_add(1)
                            .saturating_sub(maximum);
                        if remove_count != 0 {
                            log::warn!(
                                "unicode version stack depth limit ({}) reached, \
                                 dropping {} oldest entries",
                                maximum,
                                remove_count
                            );
                            drop(self.unicode_version_stack.drain(..remove_count));
                        }
                        let vers = self.unicode_version.clone();
                        self.unicode_version_stack
                            .push(UnicodeVersionStackEntry { vers, label });
                    }
                }
                ITermProprietary::UnicodeVersion(ITermUnicodeVersionOp::Pop(None)) => {
                    if let Some(entry) = self.unicode_version_stack.pop() {
                        self.unicode_version = entry.vers;
                    }
                }
                ITermProprietary::UnicodeVersion(ITermUnicodeVersionOp::Pop(Some(label))) => {
                    while let Some(entry) = self.unicode_version_stack.pop() {
                        self.unicode_version = entry.vers;
                        if entry.label.as_deref() == Some(&label) {
                            break;
                        }
                    }
                }
                ITermProprietary::SetProfile(name) => {
                    // Security gate (ft-fy4ty): never apply the
                    // profile switch silently. Surface the request
                    // to the embedder via Alert::SetProfileRequested
                    // so the GUI layer can show a confirmation
                    // prompt. Without an alert handler, the request
                    // is dropped — that's the safer default than
                    // legacy iTerm2's silent-switch behavior.
                    if let Some(handler) = self.alert_handler.as_mut() {
                        handler.alert(Alert::SetProfileRequested { name });
                    } else if self.config.log_unknown_escape_sequences() {
                        log::warn!(
                            "OSC 1337 SetProfile request dropped (no alert \
                             handler installed); name={:?}",
                            name,
                        );
                    }
                }
                _ => {
                    if self.config.log_unknown_escape_sequences() {
                        log::warn!("unhandled iterm2: {:?}", iterm);
                    }
                }
            },

            OperatingSystemCommand::FinalTermSemanticPrompt(FinalTermSemanticPrompt::FreshLine) => {
                self.fresh_line();
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::FreshLineAndStartPrompt { .. },
            ) => {
                self.fresh_line();
                self.pen.set_semantic_type(SemanticType::Prompt);
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::StartPrompt(_),
            ) => {
                self.pen.set_semantic_type(SemanticType::Prompt);
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::MarkEndOfCommandWithFreshLine { .. },
            ) => {
                self.fresh_line();
                self.pen.set_semantic_type(SemanticType::Prompt);
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::MarkEndOfPromptAndStartOfInputUntilNextMarker { .. },
            ) => {
                self.pen.set_semantic_type(SemanticType::Input);
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::MarkEndOfPromptAndStartOfInputUntilEndOfLine { .. },
            ) => {
                self.pen.set_semantic_type(SemanticType::Input);
                self.clear_semantic_attribute_on_newline = true;
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::MarkEndOfInputAndStartOfOutput { .. },
            ) => {
                self.pen.set_semantic_type(SemanticType::Output);
            }

            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::CommandFinishedWithoutStatus { .. },
            ) => {
                self.last_semantic_command_status = None;
            }
            OperatingSystemCommand::FinalTermSemanticPrompt(
                FinalTermSemanticPrompt::CommandStatus { status, .. },
            ) => {
                self.last_semantic_command_status = Some(status);
            }

            OperatingSystemCommand::SystemNotification(message) => {
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::ToastNotification {
                        title: None,
                        body: message,
                        focus: true,
                    });
                } else {
                    log::info!("Application sends SystemNotification: {}", message);
                }
            }
            OperatingSystemCommand::RxvtExtension(params) => {
                if let Some("notify") = params.get(0).map(String::as_str) {
                    let title = params.get(1);
                    let body = params.get(2);
                    let (title, body) = match (title.cloned(), body.cloned()) {
                        (Some(title), None) => (None, title),
                        (Some(title), Some(body)) => (Some(title), body),
                        _ => {
                            log::warn!("malformed rxvt notify escape: {:?}", params);
                            return;
                        }
                    };
                    if let Some(handler) = self.alert_handler.as_mut() {
                        handler.alert(Alert::ToastNotification {
                            title,
                            body,
                            focus: true,
                        });
                    }
                }
            }
            OperatingSystemCommand::CurrentWorkingDirectory(url) => {
                self.current_dir = Url::parse(&url).ok();
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::CurrentWorkingDirectoryChanged);
                }
            }
            OperatingSystemCommand::ChangeColorNumber(specs) => {
                log::trace!("ChangeColorNumber: {:?}", specs);
                for pair in specs {
                    match pair.color {
                        ColorOrQuery::Query => {
                            let response =
                                OperatingSystemCommand::ChangeColorNumber(vec![ChangeColorPair {
                                    palette_index: pair.palette_index,
                                    color: ColorOrQuery::Color(
                                        self.palette().colors.0[pair.palette_index as usize],
                                    ),
                                }]);
                            write!(self.writer, "{}", response).ok();
                            self.writer.flush().ok();
                        }
                        ColorOrQuery::Color(c) => {
                            self.palette_mut().colors.0[pair.palette_index as usize] = c;
                        }
                    }
                }
                self.implicit_palette_reset_if_same_as_configured();
                self.palette_did_change();
            }

            OperatingSystemCommand::ResetColors(colors) => {
                log::trace!("ResetColors: {:?}", colors);
                if colors.is_empty() {
                    // Reset all colors
                    self.palette.take();
                } else {
                    // Reset individual colors
                    if self.palette.is_none() {
                        // Already at the defaults
                    } else {
                        let base = self.config.color_palette();
                        for c in colors {
                            let c = c as usize;
                            self.palette_mut().colors.0[c] = base.colors.0[c];
                        }
                    }
                }
                self.implicit_palette_reset_if_same_as_configured();
                self.palette_did_change();
            }

            OperatingSystemCommand::ChangeDynamicColors(first_color, colors) => {
                log::trace!("ChangeDynamicColors: {:?} {:?}", first_color, colors);
                use frankenterm_escape_parser::osc::DynamicColorNumber;
                for (idx, color) in (first_color as u8..).zip(colors) {
                    let which_color: Option<DynamicColorNumber> = FromPrimitive::from_u8(idx);
                    log::trace!("ChangeDynamicColors item: {:?}", which_color);
                    if let Some(which_color) = which_color {
                        macro_rules! set_or_query {
                            ($name:ident) => {
                                match color {
                                    ColorOrQuery::Query => {
                                        let response = OperatingSystemCommand::ChangeDynamicColors(
                                            which_color,
                                            vec![ColorOrQuery::Color(self.palette().$name.into())],
                                        );
                                        log::trace!("Color Query response {:?}", response);
                                        write!(self.writer, "{}", response).ok();
                                        self.writer.flush().ok();
                                    }
                                    ColorOrQuery::Color(c) => self.palette_mut().$name = c.into(),
                                }
                            };
                        }
                        match which_color {
                            DynamicColorNumber::TextForegroundColor => set_or_query!(foreground),
                            DynamicColorNumber::TextBackgroundColor => set_or_query!(background),
                            DynamicColorNumber::TextCursorColor => {
                                if let ColorOrQuery::Color(c) = color {
                                    // We set the border to the background color; we don't
                                    // have an escape that sets that independently, and this
                                    // way just looks better.
                                    self.palette_mut().cursor_border = c.into();
                                }
                                set_or_query!(cursor_bg)
                            }
                            DynamicColorNumber::HighlightForegroundColor => {
                                set_or_query!(selection_fg)
                            }
                            DynamicColorNumber::HighlightBackgroundColor => {
                                set_or_query!(selection_bg)
                            }
                            DynamicColorNumber::MouseForegroundColor
                            | DynamicColorNumber::MouseBackgroundColor
                            | DynamicColorNumber::TektronixForegroundColor
                            | DynamicColorNumber::TektronixBackgroundColor
                            | DynamicColorNumber::TektronixCursorColor => {}
                        }
                    }
                }
                self.implicit_palette_reset_if_same_as_configured();
                self.palette_did_change();
            }

            OperatingSystemCommand::ResetDynamicColor(color) => {
                log::trace!("ResetDynamicColor: {:?}", color);
                use frankenterm_escape_parser::osc::DynamicColorNumber;
                let which_color: Option<DynamicColorNumber> = FromPrimitive::from_u8(color as u8);
                if let Some(which_color) = which_color {
                    macro_rules! reset {
                        ($name:ident) => {
                            if self.palette.is_none() {
                                // Already at the defaults
                            } else {
                                let base = self.config.color_palette();
                                self.palette_mut().$name = base.$name;
                            }
                        };
                    }
                    match which_color {
                        DynamicColorNumber::TextForegroundColor => reset!(foreground),
                        DynamicColorNumber::TextBackgroundColor => reset!(background),
                        DynamicColorNumber::TextCursorColor => {
                            reset!(cursor_bg);
                            // Since we set the border to the bg, we consider it reset
                            // by resetting the bg too!
                            reset!(cursor_border);
                        }
                        DynamicColorNumber::HighlightForegroundColor => reset!(selection_fg),
                        DynamicColorNumber::HighlightBackgroundColor => reset!(selection_bg),
                        DynamicColorNumber::MouseForegroundColor
                        | DynamicColorNumber::MouseBackgroundColor
                        | DynamicColorNumber::TektronixForegroundColor
                        | DynamicColorNumber::TektronixBackgroundColor
                        | DynamicColorNumber::TektronixCursorColor => {}
                    }
                }
                self.implicit_palette_reset_if_same_as_configured();
                self.palette_did_change();
            }
            OperatingSystemCommand::ConEmuProgress(prog) => {
                use frankenterm_escape_parser::osc::Progress as TProg;
                let prog = match prog {
                    TProg::None => Progress::None,
                    TProg::SetPercentage(p) => Progress::Percentage(p),
                    TProg::SetError(p) => Progress::Error(p),
                    TProg::SetIndeterminate => Progress::Indeterminate,
                    TProg::Paused => Progress::None,
                };
                if prog != self.progress {
                    self.progress = prog.clone();
                    if let Some(handler) = self.alert_handler.as_mut() {
                        handler.alert(Alert::Progress(prog));
                    }
                }
            }
            OperatingSystemCommand::SetMouseShape(shape) => {
                // OSC 22 (ft-7yiu2). The term layer doesn't own a
                // native mouse cursor — it routes the requested
                // shape to the embedder. Without an alert handler
                // installed the request is dropped silently (no
                // observable terminal state changes either way).
                if let Some(handler) = self.alert_handler.as_mut() {
                    handler.alert(Alert::MouseShapeRequested { shape });
                }
            }
        }
    }
}

fn selection_to_selection(sel: Selection) -> ClipboardSelection {
    match sel {
        Selection::CLIPBOARD => ClipboardSelection::Clipboard,
        Selection::PRIMARY => ClipboardSelection::PrimarySelection,
        // xterm will use a configurable selection in the NONE case
        Selection::NONE => ClipboardSelection::Clipboard,
        // otherwise we just use clipboard.  Could potentially
        // also use the same fallback configuration as NONE,
        // if/when we add it
        _ => ClipboardSelection::Clipboard,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::ColorPalette;
    use crate::config::ScrollbackTierConfig;
    use crate::terminal::{Terminal, TerminalSize};
    use crate::{CellAttributes, CursorPosition, Line, TerminalConfiguration};
    use frankenterm_escape_parser::parser::Parser;
    use std::sync::Arc;

    #[derive(Debug)]
    struct GateTermConfig;

    impl TerminalConfiguration for GateTermConfig {
        fn scrollback_size(&self) -> usize {
            64
        }

        fn scrollback_tier_config(&self) -> ScrollbackTierConfig {
            ScrollbackTierConfig::default()
        }

        fn color_palette(&self) -> ColorPalette {
            ColorPalette::default()
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    struct LineSnapshot {
        text: String,
        wrapped: bool,
        seqno: usize,
        cells: Vec<(String, usize, CellAttributes)>,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct TerminalSnapshot {
        cursor: CursorPosition,
        title: String,
        current_dir: Option<String>,
        progress: Progress,
        palette: ColorPalette,
        all_lines: Vec<LineSnapshot>,
    }

    #[derive(Debug, PartialEq)]
    struct GateRun {
        actions: Vec<Action>,
        terminal: TerminalSnapshot,
    }

    struct ScalarScanOverride;

    impl ScalarScanOverride {
        fn set(force_scalar: bool) -> Self {
            FORCE_SCALAR_PRINTABLE_ASCII_SCAN
                .store(force_scalar, std::sync::atomic::Ordering::Relaxed);
            Self
        }
    }

    impl Drop for ScalarScanOverride {
        fn drop(&mut self) {
            FORCE_SCALAR_PRINTABLE_ASCII_SCAN.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Serializes the tests that switch the process-wide print paths below:
    /// run at once, one read the other's switches (the cluster-run test
    /// then saw no cluster-run append at all). Taken once per render, since
    /// a render sets two switches and the lock is not reentrant.
    fn test_switches() -> std::sync::MutexGuard<'static, ()> {
        static SWITCHES: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SWITCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    struct BulkAsciiRowWriteOverride;

    impl BulkAsciiRowWriteOverride {
        fn set(force_bulk: bool) -> Self {
            BULK_ASCII_ROW_WRITE_TEST_OVERRIDE.store(
                if force_bulk { 2 } else { 1 },
                std::sync::atomic::Ordering::Relaxed,
            );
            Self
        }
    }

    impl Drop for BulkAsciiRowWriteOverride {
        fn drop(&mut self) {
            BULK_ASCII_ROW_WRITE_TEST_OVERRIDE.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    }

    struct AsciiClusterRunAppendOverride;

    impl AsciiClusterRunAppendOverride {
        fn set(force_bulk_append: bool) -> Self {
            crate::screen::set_ascii_cluster_run_append_test_override(Some(force_bulk_append));
            Self
        }
    }

    impl Drop for AsciiClusterRunAppendOverride {
        fn drop(&mut self) {
            crate::screen::set_ascii_cluster_run_append_test_override(None);
        }
    }

    fn gate_corpus() -> Vec<(&'static str, Vec<u8>)> {
        let mut cases = vec![
            ("pure_ascii_short", b"simple printable ascii run".to_vec()),
            ("pure_ascii_long", std::iter::repeat_n(b'x', 96).collect()),
            ("ascii_control_mix", b"abc\r\ndef\tghi\x08!".to_vec()),
            (
                "utf8_multibyte",
                b"caf\xc3\xa9 \xe2\x82\xac A\xcc\x81 \xf0\x9f\x9a\x80 end".to_vec(),
            ),
            (
                "embedded_sgr_csi",
                b"lead\x1b[31mred\x1b[0mtail\x1b[2Jafter".to_vec(),
            ),
            ("embedded_osc", b"\x1b]0;swar gate\x07after".to_vec()),
        ];

        for boundary in [8, 16, 64] {
            cases.push(("ascii_run_boundary_lf", boundary_case(boundary, b"\n")));
            cases.push((
                "ascii_run_boundary_csi",
                boundary_case(boundary, b"\x1b[4m"),
            ));
            cases.push((
                "ascii_run_boundary_utf8",
                boundary_case(boundary, b"\xc3\xa9"),
            ));
        }

        cases
    }

    fn boundary_case(printable_prefix_len: usize, boundary_bytes: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(printable_prefix_len + boundary_bytes.len() + 8);
        bytes.extend(std::iter::repeat_n(b'a', printable_prefix_len));
        bytes.extend_from_slice(boundary_bytes);
        bytes.extend_from_slice(b"tail");
        bytes
    }

    fn make_terminal() -> Terminal {
        Terminal::new(
            TerminalSize {
                rows: 8,
                cols: 80,
                pixel_width: 640,
                pixel_height: 128,
                dpi: 96,
            },
            Arc::new(GateTermConfig),
            "WezTerm",
            "test",
            Box::new(Vec::new()),
        )
    }

    #[test]
    fn semantic_command_end_clears_a_previous_exit_code_when_status_is_unknown() {
        let mut term = make_terminal();
        for end in [b"\x1b]133;D\x07".as_slice(), b"\x1b]133;D;bad\x1b\\"] {
            term.advance_bytes(b"\x1b]133;D;23\x07");
            assert_eq!(term.last_semantic_command_status(), Some(23));
            term.advance_bytes(end);
            assert_eq!(term.last_semantic_command_status(), None);
        }
        term.advance_bytes(b"\x1b]133;D;0\x07");
        assert_eq!(term.last_semantic_command_status(), Some(0));
    }

    fn snapshot_line(line: &Line) -> LineSnapshot {
        LineSnapshot {
            text: line.as_str().to_string(),
            wrapped: line.last_cell_was_wrapped(),
            seqno: line.current_seqno(),
            cells: line
                .visible_cells()
                .map(|cell| (cell.str().to_string(), cell.width(), cell.attrs().clone()))
                .collect(),
        }
    }

    fn snapshot_terminal(term: &Terminal) -> TerminalSnapshot {
        let mut cursor = term.cursor_pos();
        cursor.seqno = 0;
        TerminalSnapshot {
            cursor,
            title: term.get_title().to_string(),
            current_dir: term.get_current_dir().map(|url| url.to_string()),
            progress: term.get_progress(),
            palette: term.palette(),
            all_lines: term
                .screen()
                .all_lines()
                .iter()
                .map(snapshot_line)
                .collect(),
        }
    }

    fn run_gate_stream(bytes: &[u8], force_scalar: bool) -> GateRun {
        let _switches = test_switches();
        let _scan_override = ScalarScanOverride::set(force_scalar);
        let mut parser = Parser::new();
        let actions = parser.parse_as_vec(bytes);
        let mut term = make_terminal();
        term.advance_bytes(bytes);
        GateRun {
            actions,
            terminal: snapshot_terminal(&term),
        }
    }

    #[test]
    fn swar_terminal_effects_match_scalar_for_representative_vte_streams() {
        for (name, bytes) in gate_corpus() {
            let swar = run_gate_stream(&bytes, false);
            let scalar = run_gate_stream(&bytes, true);
            assert_eq!(swar, scalar, "SWAR diverged from scalar for {name}");
        }
    }

    /// ft-yccm0.2.4: a configuration whose hot getters count their calls and
    /// whose values can change between batches, as the GUI's `TermConfig`
    /// values do under one shared `Arc`.
    #[derive(Debug)]
    struct LiveConfig {
        scrollback: std::sync::atomic::AtomicUsize,
        title_cap: std::sync::atomic::AtomicUsize,
        bidi: std::sync::atomic::AtomicBool,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl LiveConfig {
        fn new(scrollback: usize) -> Arc<Self> {
            Arc::new(Self {
                scrollback: std::sync::atomic::AtomicUsize::new(scrollback),
                title_cap: std::sync::atomic::AtomicUsize::new(8192),
                bidi: std::sync::atomic::AtomicBool::new(false),
                reads: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn read(&self) {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        fn reads(&self) -> usize {
            self.reads.swap(0, std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl TerminalConfiguration for LiveConfig {
        fn scrollback_size(&self) -> usize {
            self.read();
            self.scrollback.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn scrollback_tier_config(&self) -> ScrollbackTierConfig {
            self.read();
            ScrollbackTierConfig {
                enabled: false,
                hot_lines: self
                    .scrollback
                    .load(std::sync::atomic::Ordering::SeqCst)
                    .max(1),
                warm_max_bytes: 0,
            }
        }

        fn max_accumulating_title_len(&self) -> usize {
            self.read();
            self.title_cap.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn normalize_output_to_unicode_nfc(&self) -> bool {
            self.read();
            false
        }

        fn bidi_mode(&self) -> crate::config::BidiMode {
            self.read();
            crate::config::BidiMode {
                enabled: self.bidi.load(std::sync::atomic::Ordering::SeqCst),
                hint: ParagraphDirectionHint::LeftToRight,
            }
        }

        fn color_palette(&self) -> ColorPalette {
            ColorPalette::default()
        }
    }

    fn live_terminal(config: &Arc<LiveConfig>) -> Terminal {
        Terminal::new(
            TerminalSize {
                rows: 8,
                cols: 40,
                pixel_width: 320,
                pixel_height: 128,
                dpi: 96,
            },
            Arc::clone(config) as Arc<dyn TerminalConfiguration + Send + Sync>,
            "WezTerm",
            "test",
            Box::new(Vec::new()),
        )
    }

    fn numbered_lines(count: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for line in 0..count {
            bytes.extend_from_slice(format!("line {line:04} xxxxxxxxxxxxxxxxxxxx\r\n").as_bytes());
        }
        bytes
    }

    /// ft-yccm0.2.4: printing and scrolling read the configuration once per
    /// batch, not per character or per row, so the count is independent of
    /// the batch's size.
    #[test]
    fn hot_config_is_read_per_batch_not_per_character_or_row() {
        let config = LiveConfig::new(16);
        let mut term = live_terminal(&config);
        config.reads();

        // About 6,600 printed characters and 200 scrolls, most evicting.
        term.advance_bytes(numbered_lines(200));
        let one_batch = config.reads();
        assert!(
            one_batch <= 16,
            "{} configuration reads for one batch",
            one_batch
        );

        term.advance_bytes(numbered_lines(400));
        let double_batch = config.reads();
        assert!(
            double_batch <= 16,
            "{} configuration reads for a batch twice the size",
            double_batch
        );

        // The two-stage path refreshes once per batch as well.
        let mut parser = frankenterm_escape_parser::parser::Parser::new();
        term.perform_actions(parser.parse_as_vec(&numbered_lines(200)));
        let two_stage = config.reads();
        assert!(two_stage <= 16, "{} reads for perform_actions", two_stage);
    }

    /// ft-yccm0.2.4: a changed configuration takes effect at the next batch.
    #[test]
    fn hot_config_changes_take_effect_at_the_next_batch() {
        let config = LiveConfig::new(16);
        let mut term = live_terminal(&config);
        term.advance_bytes(numbered_lines(40));
        assert_eq!(term.screen().scrollback_rows(), 8 + 16);

        config
            .scrollback
            .store(4, std::sync::atomic::Ordering::SeqCst);
        term.advance_bytes(b"one more\r\n");
        assert_eq!(term.screen().scrollback_rows(), 8 + 4);

        term.advance_bytes(b"\x1bkabc");
        assert_eq!(term.pending_tmux_title_bytes(), 3);
        config
            .title_cap
            .store(4, std::sync::atomic::Ordering::SeqCst);
        term.advance_bytes(b"de");
        assert_eq!(
            term.pending_tmux_title_bytes(),
            0,
            "the lowered cap discards the title in the next batch"
        );

        let cursor_row_bidi = |term: &Terminal| {
            let screen = term.screen();
            let row = screen.phys_row(term.cursor_pos().y);
            let mut enabled = None;
            screen.with_phys_lines(row..row + 1, |lines| {
                enabled = Some(lines[0].bidi_info().0);
            });
            enabled.expect("the cursor row exists")
        };
        config.bidi.store(true, std::sync::atomic::Ordering::SeqCst);
        term.advance_bytes(b"\x1b[2K");
        assert!(cursor_row_bidi(&term), "erase applies the new bidi mode");
        config
            .bidi
            .store(false, std::sync::atomic::Ordering::SeqCst);
        term.advance_bytes(b"\x1b[2K");
        assert!(!cursor_row_bidi(&term));
    }

    struct RowWalkOverride;

    impl RowWalkOverride {
        fn set(force_walk: bool) -> Self {
            FORCE_RECLUSTER_ROW_WALK.with(|force| force.set(force_walk));
            Self
        }
    }

    impl Drop for RowWalkOverride {
        fn drop(&mut self) {
            FORCE_RECLUSTER_ROW_WALK.with(|force| force.set(false));
        }
    }

    /// ft-yccm0.2.11: `print` skips the multi-byte continuation scan while no
    /// cell can end in ZWJ. Forcing `zwj_tail_cell_possible` on and disabling
    /// the ft-yccm0.2.14 last-printed shortcut restores the unconditional row
    /// walk, so identical terminals prove both the gate and the shortcut
    /// exact. Streams mix emoji, ZWJ, VS16, skin-tone modifiers, combining
    /// marks, regional indicators, CJK, SGR changes, line breaks, cursor
    /// moves, erases, insertions, deletions and scrolls (which rewrite the
    /// cursor row without moving the cursor), and each one is split at two
    /// varying bytes so continuations also cross `advance_bytes` calls.
    #[test]
    fn zwj_tail_gate_matches_unconditional_continuation_scan() {
        use std::convert::TryFrom;

        let pieces: &[&str] = &[
            "😀",
            "🚀",
            "A",
            "中",
            "é",
            "e\u{301}",
            "\u{301}",
            "❤",
            "\u{FE0F}",
            "👨",
            "\u{200D}",
            "👩",
            "🇺",
            "🇸",
            "\x1b[38;5;196m",
            "\x1b[48;5;21m",
            "\x1b[0m",
            "\r\n",
            "\x1b[3D",
            "\x1b[2C",
            "\x1b[K",
            "\x1b[1;5H",
            " ",
            "\u{1F3FD}",
            "\x1b[1K",
            "\x1b[S",
            "\x1b[T",
            "\x1b[L",
            "\x1b[M",
            "\x1b[@",
            "\x1b[P",
        ];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..200 {
            let mut stream = String::new();
            for _ in 0..64 {
                let pick = usize::try_from(next() % pieces.len() as u64).unwrap_or(0);
                stream.push_str(pieces[pick]);
            }
            let bytes = stream.as_bytes();
            let split = usize::try_from(next() % (bytes.len() as u64 + 1)).unwrap_or(0);
            let second_split = split + (bytes.len() - split) / 2;
            let run = |force_scan: bool, force_walk: bool| {
                let _walk = RowWalkOverride::set(force_walk);
                let mut term = make_terminal();
                if force_scan {
                    term.zwj_tail_cell_possible = true;
                }
                term.advance_bytes(&bytes[..split]);
                term.advance_bytes(&bytes[split..second_split]);
                term.advance_bytes(&bytes[second_split..]);
                snapshot_terminal(&term)
            };
            let unconditional_walk = run(true, true);
            assert_eq!(
                run(false, false),
                unconditional_walk,
                "ZWJ-tail gate diverged from the unconditional scan in case {case}: {stream:?}"
            );
            assert_eq!(
                run(true, false),
                unconditional_walk,
                "last-printed shortcut diverged from the row walk in case {case}: {stream:?}"
            );
        }
    }

    /// ft-cklgg: two pieces that join with no ZWJ between them, though both
    /// have width, render the same whatever byte a PTY read splits them at.
    #[test]
    fn non_zwj_joins_render_the_same_at_every_split() {
        let cases: &[&str] = &[
            // Regional-indicator pair (GB12/13), and flags then a lone one.
            "\u{1F1FA}\u{1F1F8}",
            "\u{1F1FA}\u{1F1F8}\u{1F1EC}\u{1F1E7}\u{1F1EB}",
            // Emoji modifier, an Extend two cells wide (GB9).
            "\u{1F469}\u{1F3FD}",
            // Hangul L + V and L + LV syllable (GB6).
            "\u{1100}\u{1161}",
            "\u{1100}\u{AC00}",
            // Spacing marks (GB9a): Devanagari AA, and Thai SARA AM, which
            // has width.
            "\u{0915}\u{093E}",
            "\u{0E01}\u{0E33}",
            // Halfwidth voiced sound mark, an Extend with width.
            "\u{FF76}\u{FF9E}",
            // Devanagari conjunct (GB9c).
            "\u{0915}\u{094D}\u{0937}",
        ];
        let mixed = format!("ab{}\x1b[31m{}cd{}", cases.concat(), cases[0], cases[2]);
        let render = |chunks: &[&[u8]]| {
            let mut term = make_terminal();
            for chunk in chunks {
                term.advance_bytes(chunk);
            }
            let mut snapshot = snapshot_terminal(&term);
            // Each call stamps the lines it changes with a new seqno.
            for line in &mut snapshot.all_lines {
                line.seqno = 0;
            }
            snapshot
        };
        for stream in cases.iter().copied().chain(std::iter::once(mixed.as_str())) {
            let bytes = stream.as_bytes();
            let whole = render(&[bytes]);
            for split in 1..bytes.len() {
                assert_eq!(
                    render(&[&bytes[..split], &bytes[split..]]),
                    whole,
                    "{:?} split at byte {}",
                    stream,
                    split
                );
            }
            for size in 1..=7 {
                let chunks: Vec<&[u8]> = bytes.chunks(size).collect();
                assert_eq!(
                    render(&chunks),
                    whole,
                    "{:?} in {}-byte chunks",
                    stream,
                    size
                );
            }
        }
        // The pairs this is about do form one cell when whole.
        for (stream, x) in [("\u{1F1FA}\u{1F1F8}", 2), ("\u{1F469}\u{1F3FD}", 2)] {
            let mut term = make_terminal();
            term.advance_bytes(stream.as_bytes());
            assert_eq!(term.cursor_pos().x, x, "{:?}", stream);
        }
    }

    /// ft-cklgg: by the segmenter itself, no head `may_continue_without_zwj`
    /// rules out continues a tail that does not end in ZWJ (that path's) or
    /// a Prepend (left apart, as documented). Sampled, since unoptimized
    /// segmenter lookups are slow; the blocks' first and last characters are
    /// always checked.
    #[test]
    fn ruled_out_heads_never_continue_a_non_zwj_tail() {
        let tails = [
            "a",
            "\u{1F1FA}",
            "\u{1F600}",
            "\u{1F469}\u{1F3FD}",
            "\u{1100}",
            "\u{1161}",
            "\u{11A8}",
            "\u{AC00}",
            "\u{AC01}",
            "\u{0915}\u{094D}",
            "e\u{0301}",
            "\u{0E01}",
        ];
        let edges = [
            0x2100, 0x2BFF, 0x3041, 0x3096, 0x30A0, 0x30FF, 0x3400, 0x4DBF, 0x4E00, 0x9FFF, 0xE000,
            0xF8FF, 0x1F000, 0x1F1E5, 0x1F200, 0x1F3FA, 0x1F400, 0x1FAFF, 0x20000, 0x3FFFF,
            0xF0000, 0x10FFFF,
        ];
        let mut checked = 0;
        for cp in (0x20_u32..0x7F)
            .chain((0x2000..=0x10FFFF).step_by(29))
            .chain(edges)
        {
            let Some(head) = char::from_u32(cp) else {
                continue;
            };
            let head = head.to_string();
            if may_continue_without_zwj(&head) {
                continue;
            }
            checked += 1;
            for tail in tails {
                let pair = format!("{}{}", tail, head);
                assert_ne!(
                    Graphemes::new(&pair).count(),
                    1,
                    "U+{:X} continued {:?}",
                    cp,
                    tail
                );
            }
        }
        assert!(checked > 5_000, "only {} heads checked", checked);
        for head in [
            "\u{1F1F8}",
            "\u{1F3FD}",
            "\u{1161}",
            "\u{AC00}",
            "\u{FF9E}",
            "\u{0E33}",
            "\u{0937}",
        ] {
            assert!(may_continue_without_zwj(head), "{:?}", head);
        }
    }

    /// ft-yccm0.2.14 batch verify 4: the differential stream above panicked in
    /// `Line::erase_cell_with_margin` ("removal index should be < len"). A
    /// grapheme that clusters with the previous cell but arrives in a later
    /// flush (a split regional-indicator pair, or a skin-tone modifier after
    /// an emoji, as in the operator's emoji corpus) was appended to clustered
    /// storage, which re-segmented the two cells into one, so the row's
    /// `len()` exceeded its materialized cells. Minimized: the second scalar
    /// in a later call or after an SGR, then CUB and DCH inside the row.
    /// Since ft-cklgg the two join into one cell, split or not.
    #[test]
    fn zwj_tail_gate_regression_clustering_neighbours_then_dch() {
        let cases: &[(&str, &str)] = &[("\u{1F1FA}", "\u{1F1F8}"), ("\u{1F600}", "\u{1F3FD}")];
        for &(first, second) in cases {
            for &gap in &["", "\x1b[38;5;1m"] {
                for &force_walk in &[false, true] {
                    let _walk = RowWalkOverride::set(force_walk);
                    let mut term = make_terminal();
                    term.advance_bytes(first.as_bytes());
                    term.advance_bytes(format!("{gap}{second}").as_bytes());
                    term.advance_bytes(b"\x1b[D\x1b[P");
                    let screen = term.screen();
                    let top = screen.physical_rows.min(screen.scrollback_rows());
                    let row = screen.scrollback_rows() - top;
                    // Split or not, the two now form one cell (ft-cklgg).
                    let mut whole = make_terminal();
                    whole.advance_bytes(format!("{first}{gap}{second}\x1b[D\x1b[P").as_bytes());
                    let expected = snapshot_terminal(&whole).all_lines[row]
                        .cells
                        .first()
                        .map(|cell| cell.0.clone());
                    screen.with_phys_lines(row..row + 1, |lines| {
                        let line = lines[0];
                        let widths: usize = line.visible_cells().map(|cell| cell.width()).sum();
                        assert_eq!(
                            line.len(),
                            widths,
                            "row length diverged from its cells for {first:?} {gap:?} {second:?}"
                        );
                        assert_eq!(
                            line.visible_cells()
                                .next()
                                .map(|cell| cell.str().to_string()),
                            expected
                        );
                    });
                }
            }
        }
    }

    /// ft-yccm0.2.14: after a ZWJ-tail cell has existed (here, a ZWJ sequence
    /// split across calls), `zwj_tail_cell_possible` stays set, yet multi-byte
    /// prints separated only by SGR must not walk the row: the cell printed
    /// last answers the continuation question. The grid must match the
    /// unconditional row walk's.
    #[test]
    fn multibyte_prints_after_a_zwj_tail_cell_skip_the_row_walk() {
        let glyphs = ["😀", "🚀", "A", "中", "🫠"];
        let mut stream = String::new();
        for i in 0..400_usize {
            stream.push_str(&format!(
                "\x1b[38;5;{}m\x1b[48;5;{}m{}",
                (i * 37) % 256,
                (i * 101 + 7) % 256,
                glyphs[i % glyphs.len()]
            ));
        }
        let multibyte_prints = (0..400_usize)
            .filter(|i| glyphs[i % glyphs.len()].len() > 1)
            .count();

        let run = |force_walk: bool| {
            let _walk = RowWalkOverride::set(force_walk);
            let mut term = make_terminal();
            term.advance_bytes("👨\u{200D}".as_bytes());
            assert!(term.zwj_tail_cell_possible, "a ZWJ-tail cell sets the flag");
            term.advance_bytes(b"\r\n");
            RECLUSTER_ROW_WALKS.with(|walks| walks.set(0));
            // Long enough to wrap, scroll, and print with a wrap pending.
            term.advance_bytes(stream.as_bytes());
            let walks = RECLUSTER_ROW_WALKS.with(std::cell::Cell::get);
            (snapshot_terminal(&term), walks)
        };
        let (shortcut, shortcut_walks) = run(false);
        let (walked, walked_walks) = run(true);
        assert_eq!(shortcut, walked, "the shortcut changed the grid");
        assert_eq!(
            walked_walks, multibyte_prints,
            "the oracle walks every time"
        );
        // Only the call's first multi-byte print, which has no printed cell
        // to consult yet, walks the row.
        assert_eq!(shortcut_walks, 1, "{shortcut_walks} row walks");

        // A ZWJ tail printed earlier in the same call still absorbs the next
        // emoji: the shortcut defers to the walk for it.
        let joined = |force_walk: bool| {
            let _walk = RowWalkOverride::set(force_walk);
            let mut term = make_terminal();
            term.advance_bytes("👨\u{200D}\x1b[38;5;1m👩!".as_bytes());
            snapshot_terminal(&term)
        };
        let shortcut = joined(false);
        assert_eq!(shortcut, joined(true));
        let top = &shortcut.all_lines[shortcut.all_lines.len() - 8];
        assert_eq!(top.cells[0].0, "👨\u{200D}👩");
        assert_eq!(top.cells[0].1, 2);
        assert_eq!(top.cells[1].0, "!");

        // A scroll rewrites the cursor row without moving the cursor, so the
        // printed cell must be forgotten: here SU brings a ZWJ-tail cell up
        // beside the cursor, and the next emoji must join it.
        let scrolled = |force_walk: bool| {
            let _walk = RowWalkOverride::set(force_walk);
            let mut term = make_terminal();
            term.advance_bytes("\x1b[2;1H👨\u{200D}".as_bytes());
            term.advance_bytes("\x1b[1;1H😀\x1b[S👩".as_bytes());
            snapshot_terminal(&term)
        };
        let shortcut = scrolled(false);
        assert_eq!(shortcut, scrolled(true));
        let top = &shortcut.all_lines[shortcut.all_lines.len() - 8];
        assert_eq!(top.cells[0].0, "👨\u{200D}👩");
    }

    /// Round-5 D1 (ft-round5-gauntlet-lw0s7.10): the parser printable-run
    /// batching optimization emits `Action::PrintString` for ground-state
    /// printable runs instead of one `Action::Print` per codepoint. The
    /// rendered terminal must be byte-identical either way: a `PrintString`
    /// and the equivalent `Print` sequence both accumulate into the print
    /// buffer before `flush_print`.
    fn render_actions(actions: Vec<Action>) -> TerminalSnapshot {
        let mut term = make_terminal();
        term.perform_actions(actions);
        snapshot_terminal(&term)
    }

    fn parse_with_batching(bytes: &[u8], on: bool) -> Vec<Action> {
        let mut parser = Parser::new();
        parser.set_print_batching(on);
        parser.parse_as_vec(bytes)
    }

    fn render_actions_with_bulk_ascii_row_write(
        actions: Vec<Action>,
        force_bulk: bool,
    ) -> TerminalSnapshot {
        let _switches = test_switches();
        let _bulk_override = BulkAsciiRowWriteOverride::set(force_bulk);
        let _cluster_override = AsciiClusterRunAppendOverride::set(false);
        render_actions(actions)
    }

    fn render_actions_with_ascii_cluster_run_append(
        actions: Vec<Action>,
        force_bulk_append: bool,
    ) -> TerminalSnapshot {
        let _switches = test_switches();
        let _bulk_override = BulkAsciiRowWriteOverride::set(true);
        let _cluster_override = AsciiClusterRunAppendOverride::set(force_bulk_append);
        render_actions(actions)
    }

    #[test]
    fn parser_print_batching_terminal_effects_match_scalar() {
        for (name, bytes) in gate_corpus() {
            let scalar = render_actions(parse_with_batching(&bytes, false));
            let batched = render_actions(parse_with_batching(&bytes, true));
            assert_eq!(
                scalar, batched,
                "print-batching diverged from scalar terminal render for {name}"
            );
            // The batched action stream must actually differ from scalar on
            // printable-bearing corpus entries (otherwise the gate is vacuous);
            // we only assert render equality above, which holds for all entries.
        }
    }

    #[test]
    fn parser_print_batching_bulk_ascii_row_write_matches_scalar_over_wrap_margins_attrs() {
        let mut cases = gate_corpus();
        cases.push(("exact_right_edge_wrap", vec![b'w'; 80]));
        cases.push(("attrs_exact_right_edge_then_wrap", {
            let mut bytes = b"\x1b[1;31m".to_vec();
            bytes.extend(std::iter::repeat_n(b'r', 80));
            bytes.extend_from_slice(b"\x1b[0mZ");
            bytes
        }));
        cases.push((
            "left_right_margin_exact_wrap",
            b"\x1b[?69h\x1b[5;12smargins!\x1b[0mZ".to_vec(),
        ));
        cases.push((
            "insert_mode_fallback",
            b"\x1b[4hinsert\x1b[4lplain".to_vec(),
        ));
        cases.push(("charset_fallback", b"\x1b(0abc\x1b(Btail".to_vec()));

        let mut total_bulk_hits = 0;
        for (name, bytes) in cases {
            let scalar =
                render_actions_with_bulk_ascii_row_write(parse_with_batching(&bytes, true), false);
            BULK_ASCII_ROW_WRITE_HITS.store(0, std::sync::atomic::Ordering::Relaxed);
            let bulk =
                render_actions_with_bulk_ascii_row_write(parse_with_batching(&bytes, true), true);
            let bulk_hits = BULK_ASCII_ROW_WRITE_HITS.load(std::sync::atomic::Ordering::Relaxed);
            total_bulk_hits += bulk_hits;
            assert_eq!(
                scalar, bulk,
                "bulk ASCII row writer diverged from scalar terminal render for {name}"
            );
        }
        assert!(
            total_bulk_hits > 0,
            "bulk ASCII row writer was not exercised by the oracle corpus"
        );
    }

    #[test]
    fn parser_print_batching_ascii_cluster_run_append_matches_per_cell_materialization() {
        let mut cases = gate_corpus();
        cases.push(("dense_ascii_line", vec![b'd'; 96]));
        cases.push(("exact_right_edge_wrap", vec![b'w'; 80]));
        cases.push(("attrs_exact_right_edge_then_wrap", {
            let mut bytes = b"\x1b[1;31m".to_vec();
            bytes.extend(std::iter::repeat_n(b'r', 80));
            bytes.extend_from_slice(b"\x1b[0mZ");
            bytes
        }));
        cases.push((
            "left_right_margin_exact_wrap",
            b"\x1b[?69h\x1b[5;12smargins!\x1b[0mZ".to_vec(),
        ));
        cases.push((
            "insert_mode_fallback",
            b"\x1b[4hinsert\x1b[4lplain".to_vec(),
        ));
        cases.push(("charset_fallback", b"\x1b(0abc\x1b(Btail".to_vec()));

        let mut total_cluster_hits = 0;
        for (name, bytes) in cases {
            let per_cell = render_actions_with_ascii_cluster_run_append(
                parse_with_batching(&bytes, true),
                false,
            );
            crate::screen::reset_ascii_cluster_run_append_hits();
            let bulk_append = render_actions_with_ascii_cluster_run_append(
                parse_with_batching(&bytes, true),
                true,
            );
            let cluster_hits = crate::screen::ascii_cluster_run_append_hits();
            total_cluster_hits += cluster_hits;
            assert_eq!(
                per_cell, bulk_append,
                "ASCII cluster-run append diverged from per-cell materialization for {name}"
            );
        }
        // Cluster-run append is the legacy `Line`'s: PageGrid rows store an
        // ASCII run natively, so under FT_GRID_ENGINE=page the oracle corpus
        // never reaches it. That lane only passed when another test's legacy
        // append bumped the shared counter mid-render; alone it failed.
        if make_terminal().screen().grid_engine() == crate::config::GridEngine::Legacy {
            assert!(
                total_cluster_hits > 0,
                "ASCII cluster-run append was not exercised by the oracle corpus"
            );
        }
    }

    #[test]
    fn parser_print_batching_chunked_terminal_effects_match_scalar() {
        for (name, bytes) in gate_corpus() {
            // Reference: scalar, whole buffer.
            let reference = render_actions(parse_with_batching(&bytes, false));
            for split in 0..=bytes.len() {
                let mut parser = Parser::new();
                parser.set_print_batching(true);
                let mut actions = Vec::new();
                parser.parse(&bytes[..split], |a| actions.push(a));
                parser.parse(&bytes[split..], |a| actions.push(a));
                let chunked = render_actions(actions);
                assert_eq!(
                    chunked, reference,
                    "chunked print-batching diverged from scalar render for {name} at split {split}"
                );
            }
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn swar_prefix_scan_matches_scalar_on_every_gate_stream_suffix() {
        for (name, bytes) in gate_corpus() {
            for offset in 0..=bytes.len() {
                let suffix = &bytes[offset..];
                assert_eq!(
                    Performer::printable_ascii_prefix_len_swar(suffix),
                    Performer::printable_ascii_prefix_len_scalar(suffix),
                    "SWAR prefix length diverged from scalar for {name} at offset {offset}"
                );
            }
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn swar_prefix_scan_matches_scalar_on_adversarial_boundaries() {
        let fixed_cases: &[(&str, &[u8])] = &[
            ("empty", b""),
            ("single_space", b" "),
            ("single_tilde", b"~"),
            ("single_nul", b"\0"),
            ("single_us", b"\x1f"),
            ("single_del", b"\x7f"),
            ("single_non_ascii", b"\x80"),
        ];
        for (name, bytes) in fixed_cases {
            assert_eq!(
                Performer::printable_ascii_prefix_len_swar(bytes),
                Performer::printable_ascii_prefix_len_scalar(bytes),
                "SWAR prefix length diverged from scalar for {name}"
            );
        }

        for run_len in 0..=17 {
            let printable_run = vec![b'x'; run_len];
            assert_eq!(
                Performer::printable_ascii_prefix_len_swar(&printable_run),
                Performer::printable_ascii_prefix_len_scalar(&printable_run),
                "SWAR prefix length diverged for printable tail length {run_len}"
            );

            for (name, marker) in [
                ("nul", b"\0".as_slice()),
                ("lf", b"\n".as_slice()),
                ("del", b"\x7f".as_slice()),
                ("non_ascii", b"\xc3".as_slice()),
            ] {
                let mut bytes = printable_run.clone();
                bytes.extend_from_slice(marker);
                assert_eq!(
                    Performer::printable_ascii_prefix_len_swar(&bytes),
                    Performer::printable_ascii_prefix_len_scalar(&bytes),
                    "SWAR prefix length diverged for {name} after printable run length {run_len}"
                );
            }
        }

        for (name, run_len, marker) in [
            ("utf8_two_byte_split_at_8", 7, b"\xc3\xa9".as_slice()),
            ("utf8_three_byte_split_at_8", 6, b"\xe2\x82\xac".as_slice()),
            (
                "utf8_four_byte_split_at_16",
                15,
                b"\xf0\x9f\x9a\x80".as_slice(),
            ),
            (
                "utf8_first_byte_at_word_boundary",
                8,
                b"\xc3\xa9".as_slice(),
            ),
            ("control_at_word_boundary", 8, b"\x1b".as_slice()),
            ("non_ascii_at_word_boundary", 16, b"\x80".as_slice()),
        ] {
            let mut bytes = vec![b'a'; run_len];
            bytes.extend_from_slice(marker);
            assert_eq!(
                Performer::printable_ascii_prefix_len_swar(&bytes),
                Performer::printable_ascii_prefix_len_scalar(&bytes),
                "SWAR prefix length diverged for {name}"
            );
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn swar_non_printable_mask_matches_scalar_for_both_byte_orders() {
        assert_eq!(
            Performer::swar_non_printable_ascii_mask(u64::from_le_bytes(*b"ABCDEFGH")),
            0
        );
        assert_eq!(
            Performer::swar_non_printable_ascii_mask(u64::from_be_bytes(*b"ABCDEFGH")),
            0
        );

        for pos in 0..8 {
            for byte in [0x00, 0x1f, 0x20, 0x7e, 0x7f, 0x80, 0xc3, 0xff] {
                let mut bytes = [b'A'; 8];
                bytes[pos] = byte;
                let expected = bytes.iter().any(|byte| !matches!(*byte, 0x20..=0x7e));
                assert_eq!(
                    Performer::swar_non_printable_ascii_mask(u64::from_le_bytes(bytes)) != 0,
                    expected,
                    "little-endian SWAR mask diverged at byte position {pos} for byte {byte:#04x}"
                );
                assert_eq!(
                    Performer::swar_non_printable_ascii_mask(u64::from_be_bytes(bytes)) != 0,
                    expected,
                    "big-endian SWAR mask diverged at byte position {pos} for byte {byte:#04x}"
                );
            }
        }
    }

    /// ft-yccm0.3.2.2, found by the M.7 campaign (seed 20349669): an ASCII
    /// run written straight into the rows, then an escape sequence the parser
    /// ignores (nothing dispatched, so nothing flushed), then a grapheme that
    /// continues the run's last character. The buffered paths segment the
    /// run and that grapheme together, so the fused path must print the same
    /// cell, with autowrap off at the last column too.
    #[test]
    fn a_one_char_print_buffer_prints_as_the_segmenter_would_print_it() {
        // ft-yccm0.3.2.6: an SGR before every char flushes print buffers of
        // one char each. Emoji and wide chars, a lone combining mark, ZWJ,
        // VS16 and a skin-tone modifier joining the cell before, regional
        // indicators pairing across flushes, a SpacingMark, a zero-width
        // space and ASCII, in shifting orders, then a multi-char tail that
        // keeps the segmenter.
        let chars = [
            "a",
            "\u{1f600}",
            "\u{4e2d}",
            "\u{301}",
            "\u{200d}",
            "\u{fe0f}",
            "\u{1f1fa}",
            "\u{1f1f8}",
            "\u{200b}",
            "\u{2764}",
            " ",
            "\u{e9}",
            "\u{1f3fb}",
            "\u{903}",
        ];
        let mut stream = String::new();
        let mut color = 0u32;
        for round in 0..chars.len() {
            for c in chars.iter().cycle().skip(round).take(chars.len()) {
                stream.push_str(&format!("\x1b[38;5;{}m{}", color % 256, c));
                color += 7;
            }
        }
        stream.push_str("\x1b[mab\u{301}c\u{1f468}\u{200d}\u{1f469}");
        let print = |force_segmenter: bool| {
            FORCE_GRAPHEME_SEGMENTER.with(|force| force.set(force_segmenter));
            let config: Arc<dyn TerminalConfiguration + Send + Sync> = Arc::new(GateTermConfig);
            let size = TerminalSize {
                rows: 6,
                cols: 17,
                pixel_width: 136,
                pixel_height: 96,
                dpi: 96,
            };
            let mut terminal = Terminal::new(size, config, "WezTerm", "test", Box::new(Vec::new()));
            terminal.advance_bytes(stream.as_bytes());
            FORCE_GRAPHEME_SEGMENTER.with(|force| force.set(false));
            snapshot_terminal(&terminal)
        };
        assert_eq!(print(false), print(true));
    }

    /// A letter and its combining marks, which the segmentation's fast path
    /// settles without `Graphemes` (4ece39911): every row, the cursor and
    /// the pending wrap end as with the segmenter alone, mid-row, at the
    /// right margin with autowrap on and off, with VS15 and VS16, around
    /// ZWJ, in insert mode, between colors, and split into reads of a few
    /// bytes.
    #[test]
    fn combining_mark_clusters_print_as_the_segmenter_prints_them() {
        let mut stream = String::new();
        for _ in 0..3 {
            stream.push_str("a\u{301}b\u{308}\u{301}c \u{4e2d}\u{301}x");
            stream.push_str("\u{5d0}\u{5b8}\u{645}\u{64b}");
            stream.push_str("e\u{301}\u{fe0f}\u{2764}\u{fe0e}\u{301}q\u{200d}\u{301}r\u{200d} ");
        }
        stream.push_str(concat!(
            // A wide base with a mark at the right margin, autowrap on, then off.
            "\x1b[2;16H\u{4e2d}\u{301}z\u{4e2d}\u{301}",
            "\x1b[?7l\x1b[3;16Hab\u{4e2d}\u{301}c\u{301}\x1b[?7h",
            // After a ZWJ tail.
            "\x1b[4;1Ha\u{200d}e\u{301}\u{4e2d}",
            // Insert mode.
            "\x1b[4h\x1b[5;2Hy\u{301}\u{4e2d}\u{301}\x1b[4l",
            // Colors between clusters.
            "\x1b[31me\u{301}\x1b[32mi\u{308}\x1b[m",
        ));
        let bytes = stream.as_bytes();
        let print = |force_segmenter: bool, read: usize| {
            FORCE_GRAPHEME_SEGMENTER.with(|force| force.set(force_segmenter));
            let config: Arc<dyn TerminalConfiguration + Send + Sync> = Arc::new(GateTermConfig);
            let size = TerminalSize {
                rows: 6,
                cols: 17,
                pixel_width: 136,
                pixel_height: 96,
                dpi: 96,
            };
            let mut terminal = Terminal::new(size, config, "WezTerm", "test", Box::new(Vec::new()));
            for chunk in bytes.chunks(read) {
                terminal.advance_bytes(chunk);
            }
            terminal.advance_bytes(b"Z");
            FORCE_GRAPHEME_SEGMENTER.with(|force| force.set(false));
            snapshot_terminal(&terminal)
        };
        for read in [bytes.len(), 1, 2, 3, 5, 7] {
            assert_eq!(
                print(false, read),
                print(true, read),
                "reads of {read} bytes"
            );
        }
    }

    /// ft-yccm0.3.2.6: printed cells written in runs leave every row, the
    /// cursor and each row's storage form as writing them one by one does,
    /// on both grid engines, whole and split into reads of a few bytes.
    #[test]
    fn printed_cell_runs_match_cell_by_cell_printing() {
        #[derive(Debug)]
        struct EngineConfig(crate::config::GridEngine);
        impl TerminalConfiguration for EngineConfig {
            fn scrollback_size(&self) -> usize {
                64
            }
            fn scrollback_tier_config(&self) -> ScrollbackTierConfig {
                ScrollbackTierConfig::default()
            }
            fn color_palette(&self) -> ColorPalette {
                ColorPalette::default()
            }
            fn grid_engine(&self) -> crate::config::GridEngine {
                self.0
            }
        }
        let mixed = "\u{4e2d}\u{6587} abc \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} e\u{301}x \
                     \u{5d0}\u{5d1} \u{645}\u{631} \u{1f1fa}\u{1f1f8}\u{2764}\u{fe0f}|";
        let mut stream = String::new();
        for _ in 0..4 {
            stream.push_str(mixed);
        }
        stream.push_str(concat!(
            // Over existing cells: wide over narrow, narrow over wide, and
            // a run that ends past the row's end.
            "\x1b[1;3H\u{4e2d}a\u{1f600}b\u{6587}\u{6587}\u{6587}\u{6587}\u{6587}\u{6587}",
            // Past the end of an empty row.
            "\x1b[5;15Hxy\u{4e2d}",
            // Autowrap off: a wide cell on the last column, then VS16.
            "\x1b[?7l\x1b[6;14H\u{4e2d}\u{4e2d}a\u{2764}\u{fe0f}\u{4e2d}\x1b[?7h",
            // Insert mode.
            "\x1b[4h\x1b[2;2H\u{4e2d}z\u{6587}\x1b[4l",
            // DEC special graphics.
            "\x1b(0lqqk\u{4e2d}x\x1b(B",
            // A hyperlink, then protected cells.
            "\x1b]8;;http://example.com\x1b\\link\u{4e2d}\u{1f600}\x1b]8;;\x1b\\",
            "\x1b[1\"qprot\u{4e2d}\u{6587}\x1b[0\"q",
            // A ZWJ tail, continued after a flush; a mark after a flush.
            "a\u{200d}\x1b[m\u{1f600}\u{4e2d}b e\x1b[1m\u{301}\u{4e2d}\x1b[m",
            // Left and right margins.
            "\x1b[?69h\x1b[3;10s\x1b[7;3H\u{4e2d}\u{6587}\u{4e2d}\u{6587}abcdef\u{1f600}\x1b[?69l",
            // A scroll region, scrolled.
            "\x1b[2;5r\x1b[5;1H\n\n\u{4e2d}x\u{1f600}\n\u{6587}\x1b[r",
            // Colors, a tab and a backspace.
            "\x1b[38;5;100m\u{4e2d}abc\x1b[48;2;1;2;3m\u{1f600}\u{6587}\x1b[m",
            "\x1b[8;1Ha\tb\x08\u{4e2d}\u{6587}z",
            // Overwrites over wide cells.
            "\x1b[1;1H\u{4e2d}\u{6587}\x1b[1;2Hab\u{1f600}",
        ));
        let bytes = stream.as_bytes();
        let print = |engine: crate::config::GridEngine, cell_by_cell: bool, read: usize| {
            FORCE_CELL_BY_CELL_PRINT.with(|force| force.set(cell_by_cell));
            let config: Arc<dyn TerminalConfiguration + Send + Sync> =
                Arc::new(EngineConfig(engine));
            let size = TerminalSize {
                rows: 8,
                cols: 17,
                pixel_width: 136,
                pixel_height: 128,
                dpi: 96,
            };
            let mut terminal = Terminal::new(size, config, "WezTerm", "test", Box::new(Vec::new()));
            for chunk in bytes.chunks(read) {
                terminal.advance_bytes(chunk);
            }
            FORCE_CELL_BY_CELL_PRINT.with(|force| force.set(false));
            let storage: Vec<bool> = terminal
                .screen()
                .all_lines()
                .iter()
                .map(Line::has_clustered_storage)
                .collect();
            (snapshot_terminal(&terminal), storage)
        };
        for engine in [
            crate::config::GridEngine::Legacy,
            crate::config::GridEngine::Page,
        ] {
            for read in [bytes.len(), 7, 3] {
                assert_eq!(
                    print(engine, false, read),
                    print(engine, true, read),
                    "{engine:?}, reads of {read} bytes"
                );
            }
        }
    }

    /// Prints `pieces` in reads of `read` bytes, with the segmenter alone
    /// or not, into a `cols`-wide screen on the chosen engine.
    fn print_pieces(
        pieces: &[&str],
        cols: usize,
        read: usize,
        page: bool,
        force_segmenter: bool,
    ) -> String {
        #[derive(Debug)]
        struct EngineConfig(crate::config::GridEngine);
        impl TerminalConfiguration for EngineConfig {
            fn scrollback_size(&self) -> usize {
                16
            }
            fn scrollback_tier_config(&self) -> ScrollbackTierConfig {
                ScrollbackTierConfig::default()
            }
            fn color_palette(&self) -> ColorPalette {
                ColorPalette::default()
            }
            fn grid_engine(&self) -> crate::config::GridEngine {
                self.0
            }
        }
        let engine = if page {
            crate::config::GridEngine::Page
        } else {
            crate::config::GridEngine::Legacy
        };
        let stream = pieces.concat();
        FORCE_GRAPHEME_SEGMENTER.with(|force| force.set(force_segmenter));
        let config: Arc<dyn TerminalConfiguration + Send + Sync> = Arc::new(EngineConfig(engine));
        let size = TerminalSize {
            rows: 4,
            cols,
            pixel_width: cols * 8,
            pixel_height: 64,
            dpi: 96,
        };
        let mut terminal = Terminal::new(size, config, "WezTerm", "test", Box::new(Vec::new()));
        for chunk in stream.as_bytes().chunks(read) {
            terminal.advance_bytes(chunk);
        }
        terminal.advance_bytes(b"Z");
        FORCE_GRAPHEME_SEGMENTER.with(|force| force.set(false));
        format!("{:?}", snapshot_terminal(&terminal))
    }

    /// The proptest's first failure, which was another test's global
    /// switch flipping between its two prints (both now hold
    /// `test_switches`), kept as a fixed case.
    #[test]
    fn plain_run_regression_insert_mode_after_a_zwj_tail() {
        let _switches = test_switches();
        let pieces = [
            "\x1b[?7h",
            "\x08",
            "\x1b[?69l",
            "\u{4e2d}",
            "\u{1f600}",
            "\t",
            "\x1b[4l",
            " ",
            "\n",
            "\n",
            "a\u{200d}",
            "\u{1f3fb}",
            "\t",
            "\u{903}",
            "\x1b[m",
            "\u{200b}",
            "\x1b[31m",
            "\n",
            "\x1b[m",
            "\x1b[4h",
            "\u{645}\u{631}",
            "\u{1f3fb}",
            "\x1b[4l",
        ];
        assert_eq!(
            print_pieces(&pieces, 9, 11, false, false),
            print_pieces(&pieces, 9, 11, false, true)
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(160))]

        /// The plain runs the fast path takes whole
        /// (`PrintSegments::plain_run`) print what the segmenter alone
        /// prints, one grapheme at a time: any mix of one- and multi-byte
        /// lone characters, wide ones at the margin, clusters, ZWJ tails,
        /// colors, line ends, cursor moves, margins, autowrap off and insert
        /// mode, in narrow screens on both engines, split into any reads.
        #[test]
        fn plain_runs_print_as_the_segmenter_prints_them(
            pieces in proptest::collection::vec(proptest::sample::select(vec![
                "abc", "x", " ", "\u{4e2d}", "\u{6587}\u{5b57}", "\u{5d0}\u{5d1}",
                "\u{645}\u{631}", "\u{e9}", "e\u{301}", "\u{301}", "\u{1f600}",
                "\u{1f468}\u{200d}\u{1f469}", "a\u{200d}", "\u{200d}", "\u{2764}\u{fe0f}",
                "\u{1f1fa}\u{1f1f8}", "\u{1f3fb}", "\u{200b}", "\u{903}", "\x1b[31m",
                "\x1b[m", "\r\n", "\n", "\r", "\x1b[2;3H", "\x1b[1;9H", "\x1b[?7l",
                "\x1b[?7h", "\x1b[4h", "\x1b[4l", "\x1b[?69h\x1b[2;7s", "\x1b[?69l",
                "\x08", "\t",
            ]), 1..48),
            cols in 3usize..14,
            read in 1usize..24,
            page in proptest::bool::ANY,
        ) {
            // Other tests flip process-wide print switches while holding it.
            let _switches = test_switches();
            proptest::prop_assert_eq!(
                print_pieces(&pieces, cols, read, page, false),
                print_pieces(&pieces, cols, read, page, true)
            );
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(192))]

        /// A printable ASCII character the parser hands over alone (between
        /// two escape sequences, as a 256-color flood prints) is a run of one
        /// that the fused path writes straight into the rows, where the
        /// two-stage path buffers an `Action::Print` until the next flush.
        /// Both leave the same terminal for any mix of such characters with
        /// SGR, combining marks, ZWJ tails, emoji, pending wraps, autowrap
        /// off, insert mode, DEC line drawing and titles, in narrow screens
        /// on both engines, split into any reads.
        #[test]
        fn lone_ascii_characters_print_as_the_two_stage_path_prints_them(
            pieces in proptest::collection::vec(proptest::sample::select(vec![
                "x", "y", " ", "~", "ab", "\x1b[31m", "\x1b[38;5;196m", "\x1b[m", "\u{301}",
                "\u{200d}", "\u{1f600}", "\u{e9}", "\u{903}", "\x1b[?7l", "\x1b[?7h", "\x1b[4h",
                "\x1b[4l", "\x1b(0", "\x1b(B", "\x1b]0;t\x07", "\x1b]0;", "\x07", "\r\n", "\x08",
                "\t",
            ]), 1..64),
            cols in 2usize..9,
            read in 1usize..16,
            page in proptest::bool::ANY,
        ) {
            #[derive(Debug)]
            struct EngineConfig(crate::config::GridEngine);
            impl TerminalConfiguration for EngineConfig {
                fn scrollback_size(&self) -> usize {
                    16
                }
                fn scrollback_tier_config(&self) -> ScrollbackTierConfig {
                    ScrollbackTierConfig::default()
                }
                fn color_palette(&self) -> ColorPalette {
                    ColorPalette::default()
                }
                fn grid_engine(&self) -> crate::config::GridEngine {
                    self.0
                }
            }
            let _switches = test_switches();
            // The direct row write the fused path takes for a run of one.
            let _bulk = BulkAsciiRowWriteOverride::set(true);
            let engine = if page {
                crate::config::GridEngine::Page
            } else {
                crate::config::GridEngine::Legacy
            };
            let stream = pieces.concat();
            let size = TerminalSize {
                rows: 4,
                cols,
                pixel_width: cols * 8,
                pixel_height: 64,
                dpi: 96,
            };
            let terminal = || {
                let config: Arc<dyn TerminalConfiguration + Send + Sync> =
                    Arc::new(EngineConfig(engine));
                Terminal::new(size, config, "WezTerm", "test", Box::new(Vec::new()))
            };
            let mut fused = terminal();
            let mut two_stage = terminal();
            let mut parser = Parser::new();
            for chunk in stream.as_bytes().chunks(read).chain([b"Z".as_slice()]) {
                fused.advance_bytes(chunk);
                two_stage.perform_actions(parser.parse_as_vec(chunk));
            }
            // Every `advance_bytes` call moves the sequence number, and a
            // read inside an escape sequence leaves the two-stage path no
            // action to apply: rows' sequence numbers count calls here.
            let snapshot = |terminal: &Terminal| {
                let mut snapshot = snapshot_terminal(terminal);
                for line in &mut snapshot.all_lines {
                    line.seqno = 0;
                }
                snapshot
            };
            proptest::prop_assert_eq!(snapshot(&fused), snapshot(&two_stage), "{:?}", stream);
        }
    }

    #[test]
    fn a_direct_ascii_run_joins_the_next_grapheme_across_an_ignored_sequence() {
        let _switches = test_switches();
        let _bulk = BulkAsciiRowWriteOverride::set(true);
        let cases: &[(&[u8], &str)] = &[
            (b"\x1b[?7lcY691164;\x1b[,1_\xe2\x80\x8d", ";\u{200d}"),
            ("ab\x1b[,1_\u{301}z".as_bytes(), "b\u{301}"),
            ("ka\x1b[,1_\u{903}".as_bytes(), "a\u{903}"),
            ("x\x1b[,1_\u{200d}\u{1f600}".as_bytes(), "x\u{200d}"),
            // SGR flushes, so every path reclusters at the cursor instead.
            ("ab\x1b[m\u{301}".as_bytes(), "b\u{301}"),
        ];
        for (bytes, cell) in cases {
            let config: Arc<dyn TerminalConfiguration + Send + Sync> = Arc::new(GateTermConfig);
            let size = TerminalSize {
                rows: 5,
                cols: 9,
                pixel_width: 72,
                pixel_height: 80,
                dpi: 96,
            };
            let mut fused = Terminal::new(
                size,
                Arc::clone(&config),
                "WezTerm",
                "test",
                Box::new(Vec::new()),
            );
            fused.advance_bytes(bytes);
            let mut two_stage =
                Terminal::new(size, config, "WezTerm", "test", Box::new(Vec::new()));
            two_stage.perform_actions(Parser::new().parse_as_vec(bytes));
            let what = String::from_utf8_lossy(bytes).to_string();
            assert_eq!(
                snapshot_terminal(&fused),
                snapshot_terminal(&two_stage),
                "{:?}",
                what
            );
            let cells: Vec<String> = fused.screen().all_lines()[0]
                .visible_cells()
                .map(|cell| cell.str().to_string())
                .collect();
            assert!(
                cells.iter().any(|text| text == cell),
                "{:?}: no cell {:?} in {:?}",
                what,
                cell,
                cells
            );
        }
    }

    /// Pieces of a line-feed flood and of what interrupts or disables one
    /// (ft-wd6cy): plain lines and line feeds most often, then what changes
    /// a condition the flood checks once (margins, modes, charset, a pen
    /// whose blank is colored), moves the cursor off the bottom row, or
    /// ends a plain line early (UTF-8, a combining mark, a control).
    fn line_flood_piece() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        prop_oneof![
            8 => proptest::collection::vec(0x20u8..=0x7e, 0..30),
            8 => Just(b"\n".to_vec()),
            2 => Just(b"\r\n".to_vec()),
            1 => Just(b"\r".to_vec()),
            1 => Just(b"\t".to_vec()),
            1 => Just(b"\x08".to_vec()),
            1 => Just(b"\x1b[31m".to_vec()),
            1 => Just(b"\x1b[41m".to_vec()),
            1 => Just(b"\x1b[0m".to_vec()),
            1 => Just(b"\x1b[3;2H".to_vec()),
            1 => Just(b"\x1b[99;1H".to_vec()),
            1 => Just(b"\x1b[2;3r".to_vec()),
            1 => Just(b"\x1b[r".to_vec()),
            1 => Just(b"\x1b[?6h".to_vec()),
            1 => Just(b"\x1b[?6l".to_vec()),
            1 => Just(b"\x1b[4h".to_vec()),
            1 => Just(b"\x1b[4l".to_vec()),
            1 => Just(b"\x1b[20h".to_vec()),
            1 => Just(b"\x1b[20l".to_vec()),
            1 => Just(b"\x1b[?7l".to_vec()),
            1 => Just(b"\x1b[?7h".to_vec()),
            1 => Just(b"\x1b(0".to_vec()),
            1 => Just(b"\x1b(B".to_vec()),
            1 => Just(b"\x1b[?69h\x1b[2;4s".to_vec()),
            1 => Just(b"\x1b[?69l".to_vec()),
            1 => Just("\u{e9}".as_bytes().to_vec()),
            1 => Just("\u{301}".as_bytes().to_vec()),
            1 => Just("\u{1f680}".as_bytes().to_vec()),
            1 => Just(b"\x1b]0;title\x07".to_vec()),
            // Semantic prompts: input until the end of the line (which a
            // carriage return ends), input, output.
            1 => Just(b"\x1b]133;I\x07".to_vec()),
            1 => Just(b"\x1b]133;B\x07".to_vec()),
            1 => Just(b"\x1b]133;C\x07".to_vec()),
        ]
    }

    struct NoLineFeedDivert;

    impl crate::terminal::FeedGate for NoLineFeedDivert {
        fn diverts(&mut self, _action: &Action) -> bool {
            false
        }
    }

    fn line_flood_terminal(rows: usize, cols: usize, flood: bool) -> Terminal {
        line_flood_terminal_with(rows, cols, flood, 64, None)
    }

    /// A flood test's scrollback size and, when given, grid engine (else
    /// `FT_GRID_ENGINE`'s): line batches need the scrollback full.
    #[derive(Debug)]
    struct FloodTermConfig {
        scrollback: usize,
        engine: Option<crate::config::GridEngine>,
    }

    impl TerminalConfiguration for FloodTermConfig {
        fn scrollback_size(&self) -> usize {
            self.scrollback
        }
        fn scrollback_tier_config(&self) -> ScrollbackTierConfig {
            ScrollbackTierConfig::default()
        }
        fn color_palette(&self) -> ColorPalette {
            ColorPalette::default()
        }
        fn grid_engine(&self) -> crate::config::GridEngine {
            self.engine
                .unwrap_or_else(crate::config::GridEngine::from_env)
        }
    }

    fn line_flood_terminal_with(
        rows: usize,
        cols: usize,
        flood: bool,
        scrollback: usize,
        engine: Option<crate::config::GridEngine>,
    ) -> Terminal {
        let mut term = Terminal::new(
            TerminalSize {
                rows,
                cols,
                pixel_width: cols * 8,
                pixel_height: rows * 16,
                dpi: 96,
            },
            Arc::new(FloodTermConfig { scrollback, engine }),
            "WezTerm",
            "test",
            Box::new(Vec::new()),
        );
        term.line_flood = flood;
        term
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(512))]

        /// ft-wd6cy: with line-feed floods on, every chunking of any mix of
        /// plain lines, line feeds and what interrupts them leaves the
        /// terminal exactly as the per-line path does: every row's cells,
        /// attributes, wrap flag and sequence number (scrollback included),
        /// and the cursor. One more character then shows the pending wrap
        /// agrees too. The fused mux path (`feed`) agrees as well.
        #[test]
        fn line_floods_leave_what_the_per_line_path_leaves(
            pieces in proptest::collection::vec(line_flood_piece(), 1..60),
            rows in 1usize..6,
            cols in 1usize..14,
            cuts in proptest::collection::vec(1usize..40, 1..8),
            // Small enough for the scrollback to fill, which line batches need.
            scrollback in proptest::prop_oneof![
                proptest::strategy::Just(0usize),
                proptest::strategy::Just(2usize),
                proptest::strategy::Just(64usize),
            ],
        ) {
            let bytes: Vec<u8> = pieces.concat();
            let mut per_line = line_flood_terminal_with(rows, cols, false, scrollback, None);
            let mut flood = line_flood_terminal_with(rows, cols, true, scrollback, None);
            let mut fed = line_flood_terminal_with(rows, cols, true, scrollback, None);
            let mut fed_parser = Parser::new();
            let mut diverted = Vec::new();
            let mut start = 0;
            let mut cut = 0;
            while start < bytes.len() {
                let end = (start + cuts[cut % cuts.len()]).min(bytes.len());
                cut += 1;
                per_line.advance_bytes(&bytes[start..end]);
                flood.advance_bytes(&bytes[start..end]);
                fed.feed(&mut fed_parser, &bytes[start..end], &mut NoLineFeedDivert, &mut diverted);
                start = end;
            }
            proptest::prop_assert!(diverted.is_empty());
            let what = String::from_utf8_lossy(&bytes).to_string();
            let expected = snapshot_terminal(&per_line);
            proptest::prop_assert_eq!(&snapshot_terminal(&flood), &expected, "{:?}", what);
            proptest::prop_assert_eq!(&snapshot_terminal(&fed), &expected, "{:?} fed", what);
            for term in [&mut per_line, &mut flood, &mut fed] {
                term.advance_bytes(b"Z");
            }
            let expected = snapshot_terminal(&per_line);
            proptest::prop_assert_eq!(&snapshot_terminal(&flood), &expected, "{:?} + Z", what);
            proptest::prop_assert_eq!(&snapshot_terminal(&fed), &expected, "{:?} fed + Z", what);
        }
    }

    /// ft-wd6cy: a flood takes a run of plain lines in one call, stops
    /// before a line it cannot take whole, and declines off the bottom row.
    #[test]
    fn a_line_feed_flood_takes_whole_plain_lines_on_the_bottom_row() {
        use frankenterm_escape_parser::parser::AsciiScan;
        let mut term = line_flood_terminal(3, 10, true);
        let mut performer = Performer::new(&mut term);
        // The cursor starts on the top row: declined.
        assert_eq!(performer.line_flood(b"\nab\n", AsciiScan::DEFAULT), 0);
        performer.cursor.y = 2;
        // Two whole lines, then one that ends in UTF-8: up to its start.
        let bytes = "\nab\n\ncd\u{e9}\n".as_bytes();
        assert_eq!(performer.line_flood(bytes, AsciiScan::DEFAULT), 5);
        // A line without its line feed stays for the parser.
        assert_eq!(performer.line_flood(b"\nxyz", AsciiScan::DEFAULT), 1);
        drop(performer);
        term.line_flood = false;
        let mut performer = Performer::new(&mut term);
        assert_eq!(performer.line_flood(b"\nab\n", AsciiScan::DEFAULT), 0);
    }

    /// ft-wd6cy: with the scrollback full on the page engine, where each
    /// flood line scrolls a row out through `PageList::scroll_line`'s trim,
    /// a flood leaves what the per-line path leaves: `seq`'s staircase of
    /// line feeds without carriage returns, which reaches the margin and
    /// wraps now and then, CR LF lines, empty lines, lines too long for a
    /// row, and staircases of spaces, which a blank pen leaves unwritten past
    /// a row's end and a colored one writes, in reads that split lines
    /// anywhere. (A batch that scrolled a screenful of such lines at once
    /// and then wrote them cut seq's instructions 8% but cost 6.6% more
    /// cycles: the bulk scroll still
    /// trims, appends and rotates views row by row, every line was scanned
    /// twice and every row touched twice.)
    #[test]
    fn floods_with_the_scrollback_full_leave_what_the_per_line_path_leaves() {
        let mut bytes = Vec::new();
        for n in 0..400 {
            bytes.extend_from_slice(format!("{n}\n").as_bytes());
        }
        for n in 0..300 {
            bytes.extend_from_slice(format!("line {n}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\n\n\r\n\r\n");
        for n in 0..60 {
            bytes.extend_from_slice(format!("{}\r\n", "x".repeat(n % 23)).as_bytes());
        }
        for pen in ["", "\x1b[31m"] {
            bytes.extend_from_slice(pen.as_bytes());
            for n in 0..40 {
                bytes.extend_from_slice(format!("{}\n", " ".repeat(n % 7)).as_bytes());
            }
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(b"\x1b[0m");
        let page = Some(crate::config::GridEngine::Page);
        for (rows, cols, scrollback, read) in [
            (5, 17, 0, 997),
            (5, 17, 3, 61),
            (8, 40, 7, 4096),
            (3, 9, 0, 13),
            (1, 9, 0, 997),
        ] {
            let mut per_line = line_flood_terminal_with(rows, cols, false, scrollback, page);
            let mut flood = line_flood_terminal_with(rows, cols, true, scrollback, page);
            for chunk in bytes.chunks(read) {
                per_line.advance_bytes(chunk);
                flood.advance_bytes(chunk);
            }
            assert_eq!(
                snapshot_terminal(&flood),
                snapshot_terminal(&per_line),
                "{rows}x{cols} scrollback {scrollback}, reads of {read}"
            );
            per_line.advance_bytes(b"Z");
            flood.advance_bytes(b"Z");
            assert_eq!(
                snapshot_terminal(&flood),
                snapshot_terminal(&per_line),
                "{rows}x{cols} scrollback {scrollback}, reads of {read} + Z"
            );
        }
    }

    /// A flood remembers where a line's first tabs and carriage returns
    /// are and finds any later ones again: a line with more of them than it
    /// remembers, one that starts with a tab, and one that ends in CR LF
    /// all leave what the per-line path leaves.
    #[test]
    fn a_flood_line_with_many_tabs_and_carriage_returns_matches_the_per_line_path() {
        let mut bytes = b"start\r\n".to_vec();
        for _ in 0..3 {
            bytes.extend_from_slice(b"\ta\tbb\rc\t\td\re\tf\tgg\th\ri\tjjjjjjj\tk\tl\r\n");
            bytes.extend_from_slice(b"\t\tlead\tthen text\r\n");
            bytes.extend_from_slice(b"plain\n");
        }
        for cols in [7, 12, 40] {
            let mut per_line = line_flood_terminal(3, cols, false);
            let mut flood = line_flood_terminal(3, cols, true);
            per_line.advance_bytes(&bytes);
            flood.advance_bytes(&bytes);
            assert_eq!(
                snapshot_terminal(&flood),
                snapshot_terminal(&per_line),
                "{cols} columns"
            );
            per_line.advance_bytes(b"Z");
            flood.advance_bytes(b"Z");
            assert_eq!(
                snapshot_terminal(&flood),
                snapshot_terminal(&per_line),
                "{cols} columns + Z"
            );
        }
    }
}
