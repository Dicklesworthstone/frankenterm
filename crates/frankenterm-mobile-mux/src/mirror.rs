//! One remote pane mirrored onto a phone terminal of the pane's size.
//!
//! The server describes the pane by stable row: the viewport starts at
//! `physical_top` and every row keeps its index as it scrolls into history.
//! The mirror compares that with what the phone last drew and writes the
//! difference: rows that changed in place, or a scroll that pushes the rows
//! leaving the top into the phone's own scrollback, each in its final form.
//! A row that wraps is drawn so the phone's terminal wraps it too: copied
//! text and addresses run on across the rows as they do on the desktop.

use crate::render;
use crate::wire::{
    CursorPosition, Dimensions, LineEntries, LineReadLayout, PaneRenderMetadata, RenderHead,
    StableRowIndex,
};
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use termwiz::surface::{CursorVisibility, Line};

/// The most history the phone's terminal keeps (`NativeTerminalModel`'s
/// `scrollbackRows`).
const PHONE_HISTORY_ROWS: usize = 256;
/// The cells the phone's terminal holds: both screens and the history
/// beside them (`native::MAX_RESIDENT_CELLS`).
const PHONE_RESIDENT_CELLS: usize = 65_536;
/// Both native screens share the resident-cell budget. The Swift model and
/// renderer also cap either viewport dimension at 512 cells.
const PHONE_VIEWPORT_DIMENSION: usize = 512;

/// Remote history the phone's scrollback receives when a `rows` by `cols`
/// pane is first drawn, and the most rows one catch-up after a burst of
/// output replays: what the phone's terminal keeps, no more.
pub fn history_rows(rows: usize, cols: usize) -> usize {
    PHONE_HISTORY_ROWS.min(PHONE_RESIDENT_CELLS.saturating_sub(2 * rows * cols) / cols.max(1))
}
/// The largest pane, either way, a server may report; anything bigger is a
/// broken or hostile server, whose rows the mirror would walk one by one.
pub const MAX_PANE_CELLS_EACH_WAY: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    dims: Dimensions,
    cursor: CursorPosition,
    alt: bool,
    mouse_grabbed: bool,
    title: String,
}

impl Target {
    fn top(&self) -> StableRowIndex {
        self.dims.physical_top
    }

    fn rows(&self) -> usize {
        self.dims.viewport_rows
    }

    fn fits_native_viewport(&self) -> bool {
        self.rows() <= PHONE_VIEWPORT_DIMENSION
            && self.dims.cols <= PHONE_VIEWPORT_DIMENSION
            && self
                .rows()
                .checked_mul(self.dims.cols)
                .is_some_and(|cells| cells <= PHONE_RESIDENT_CELLS / 2)
    }

    fn viewport(&self) -> Range<StableRowIndex> {
        self.top()..offset(self.top(), self.rows())
    }

    /// The displayed rows leaving the viewport can be repainted in their
    /// final form only while the server still retains their coordinates.
    fn leaving(&self, old_top: StableRowIndex) -> Range<StableRowIndex> {
        old_top.max(self.dims.scrollback_top)..self.top().min(offset(old_top, self.rows()))
    }
}

fn offset(row: StableRowIndex, by: usize) -> StableRowIndex {
    row.saturating_add(StableRowIndex::try_from(by).unwrap_or(StableRowIndex::MAX))
}

fn distance(from: StableRowIndex, to: StableRowIndex) -> usize {
    usize::try_from(to.saturating_sub(from)).unwrap_or(0)
}

/// Draws `line`, above `next`, on screen row `y`, where the cursor is; true
/// when it wraps (see `render::paint_line`). A row `blank` already (it
/// scrolled in, or the screen was just wiped) is not erased: each erase
/// costs the phone's terminal a row's width of the work budget it has for a
/// piece of output.
fn paint(
    out: &mut String,
    line: Option<&Line>,
    next: Option<&Line>,
    cols: usize,
    y: usize,
    blank: bool,
) -> bool {
    if blank {
        render::paint_blank_line(out, line, next, cols)
    } else if y == 0 {
        render::paint_top_line(out, line, next, cols)
    } else {
        render::paint_line(out, line, next, cols)
    }
}

/// What the phone's terminal currently shows.
#[derive(Debug, Default)]
struct Shown {
    painted: bool,
    rows: usize,
    cols: usize,
    /// The top row of the alternate screen while the phone shows it.
    alt: Option<StableRowIndex>,
    /// The top row of the primary screen as last drawn.
    primary: Option<StableRowIndex>,
    /// Number of retained remote history rows represented at the last primary
    /// publication. Kept across alternate-screen updates with its primary top.
    primary_history_rows: usize,
    title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// The primary screen was never drawn: write history, then the screen,
    /// line after line so the history scrolls into the phone's scrollback.
    Stream { from: StableRowIndex },
    /// Redraw every row in place.
    Full,
    /// The primary screen scrolled down from `old_top`; the rows from
    /// `entering` on enter at the bottom one at a time.
    Scroll {
        old_top: StableRowIndex,
        entering: StableRowIndex,
        all: bool,
    },
    /// Redraw the rows that changed.
    Dirty,
}

/// Bytes for the phone terminal, which must be `rows` by `cols` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub rows: usize,
    pub cols: usize,
    pub bytes: Vec<u8>,
    /// A reset alone does not publish a usable destination frame.
    pub complete: bool,
    /// Ordered after any reset and before this output's cells.
    pub palette: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct PaneMirror {
    target: Option<Target>,
    drawn: Option<Target>,
    shown: Shown,
    visible: bool,
    fetching: bool,
    lines: HashMap<StableRowIndex, Line>,
    /// Rows the server was asked for and does not have.
    absent: BTreeSet<StableRowIndex>,
    dirty: BTreeSet<StableRowIndex>,
    /// A requested size (rows, cols) the server has not answered yet: the
    /// pane is not drawn at any other size until it does.
    resizing: Option<(usize, usize)>,
    /// Bumped by every show and hide. Rows fetched in an earlier epoch may
    /// predate changes pushed while the pane was hidden, which the mirror
    /// did not track, so their reply is dropped.
    epoch: u64,
    fetch_epoch: u64,
    observation: Option<LineReadLayout>,
    awaiting_observation: bool,
    observation_request: Option<u64>,
    /// Only the one outstanding read's rows can be invalidated by a push.
    /// This stays bounded by the already bounded viewport/history request.
    fetch_ranges: Vec<Range<StableRowIndex>>,
    fetch_invalidated: BTreeSet<StableRowIndex>,
    /// A coherent publication is offered only by backends that actually own
    /// one. Generic/proxy fallback remains explicitly narrower.
    metadata_required: bool,
    metadata: Option<Box<PaneRenderMetadata>>,
    metadata_verified: bool,
    metadata_request: Option<u64>,
    /// Changes of render mode or visit, not ordinary cursor/scroll progress.
    /// An intervening mode change cannot be hidden by changing back before a
    /// metadata reply arrives.
    publication: u64,
    shown_palette: Option<Box<[termwiz::color::SrgbaTuple; 265]>>,
    /// One geometry-only event lets the native owner fit an oversized pane
    /// before rows are fetched or converted into an unusable ANSI screen.
    reported_oversized: Option<(usize, usize)>,
}

impl PaneMirror {
    pub fn new(visible: bool) -> Self {
        Self {
            visible,
            ..Self::default()
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn title(&self) -> Option<&str> {
        self.target.as_ref().map(|target| target.title.as_str())
    }

    /// One past the pane's newest row, as last reported.
    pub fn end_row(&self) -> Option<StableRowIndex> {
        self.target.as_ref().map(|target| target.viewport().end)
    }

    /// Starts drawing again; the phone terminal is redrawn from scratch.
    pub fn show(&mut self) {
        self.visible = true;
        self.shown = Shown::default();
        self.drawn = None;
        self.shown_palette = None;
        self.forget_rows();
    }

    /// Stops drawing; later changes only update what the pane looks like.
    pub fn hide(&mut self) {
        self.visible = false;
        self.forget_rows();
    }

    fn forget_rows(&mut self) {
        self.epoch += 1;
        self.publication += 1;
        self.reported_oversized = None;
        self.metadata = None;
        self.metadata_verified = false;
        self.metadata_request = None;
        self.observation_request = None;
        self.lines.clear();
        self.absent.clear();
        self.dirty.clear();
    }

    pub fn require_render_metadata(&mut self) {
        self.metadata_required = true;
        self.metadata = None;
        self.metadata_verified = false;
    }

    pub fn requires_render_metadata(&self) -> bool {
        self.metadata_required
    }

    /// Publish pointer routing only with the exact accepted screen. A new
    /// unconfirmed render observation must not change how the old frame's
    /// gestures are interpreted.
    pub fn confirmed_mouse_grab(&self) -> Option<bool> {
        (self.metadata_required && self.metadata_verified)
            .then(|| self.metadata.as_ref().map(|facts| facts.mouse_grabbed))
            .flatten()
    }

    /// One bounded request brackets each candidate's row reads. The second
    /// must confirm the same render policy and palette; ordinary output may
    /// advance its sequence, cursor, and retained row bounds in the meantime.
    pub fn metadata_check(&self) -> Option<(u64, Option<Box<PaneRenderMetadata>>)> {
        if !self.metadata_required
            || self.metadata_request.is_some()
            || !self.visible
            || self.awaiting_observation
            || self.fetching
            || self.metadata_verified
            || self.target.as_ref().is_none_or(|target| {
                !target.fits_native_viewport() || self.waiting_for_size(target)
            })
        {
            return None;
        }
        if self.metadata.is_none() || self.wanted().is_empty() {
            Some((self.publication, self.metadata.clone()))
        } else {
            None
        }
    }

    pub fn begin_metadata_check(&mut self, publication: u64) {
        self.metadata_request = Some(publication);
    }

    pub fn owns_metadata_check(&self, publication: u64) -> bool {
        self.metadata_request == Some(publication)
    }

    pub fn needs_metadata_before_rows(&self) -> bool {
        self.metadata_required && self.metadata.is_none()
    }

    pub fn accept_metadata(
        &mut self,
        publication: u64,
        facts: Box<PaneRenderMetadata>,
        before: Option<&PaneRenderMetadata>,
    ) -> bool {
        if self.metadata_request != Some(publication) {
            return false;
        }
        self.metadata_request = None;
        let matches = self.publication == publication
            && self.observation.is_some_and(|layout| {
                facts.seqno >= layout.seqno
                    && layout.dimensions.same_line_layout(&facts.dimensions)
            })
            && self.target.as_ref().is_some_and(|target| {
                target.dims.same_line_layout(&facts.dimensions)
                    && target.alt == facts.alt_screen_active
                    && target.mouse_grabbed == facts.mouse_grabbed
            })
            && before.is_none_or(|previous| {
                facts.seqno >= previous.seqno
                    && previous.dimensions.same_line_layout(&facts.dimensions)
                    && previous.alt_screen_active == facts.alt_screen_active
                    && previous.mouse_grabbed == facts.mouse_grabbed
                    && previous.bracketed_paste == facts.bracketed_paste
                    && previous.focus_tracking == facts.focus_tracking
                    && previous.palette_generation == facts.palette_generation
                    && previous.palette == facts.palette
            });
        if !matches {
            return false;
        }
        self.metadata_verified = before.is_some();
        self.metadata = Some(facts);
        true
    }

    pub fn reject_metadata(&mut self) {
        self.metadata_request = None;
        self.metadata = None;
        self.metadata_verified = false;
        self.lines.clear();
        self.absent.clear();
        self.require_observation();
    }

    pub fn observation(&self) -> Option<LineReadLayout> {
        self.observation
    }

    /// The focused Swift view also asks to fit a drawable screen when
    /// keeping it would crowd out part of the phone's scrollback.
    pub fn reported_oversized_dimensions(&self) -> Option<Dimensions> {
        let target = self.target.as_ref()?;
        if !self.visible || self.awaiting_observation || self.resizing.is_some() {
            return None;
        }
        let (rows, cols) = (target.rows(), target.dims.cols);
        let reported = self.reported_oversized == Some((rows, cols));
        let drawn =
            self.drawn.as_ref() == Some(target) && history_rows(rows, cols) < PHONE_HISTORY_ROWS;
        (reported || drawn).then_some(target.dims)
    }

    pub fn require_observation(&mut self) {
        self.awaiting_observation = true;
        self.observation_request = None;
    }

    pub fn expect_observation(&mut self, serial: u64) {
        self.awaiting_observation = true;
        self.observation_request = Some(serial);
    }

    pub fn expects_observation(&self, serial: u64) -> bool {
        self.observation_request == Some(serial)
    }

    /// A newer push may overtake a correlated reply. It must not rewind the
    /// target, but the reply still settles the pending observation request.
    pub fn observe(&mut self, layout: LineReadLayout, correlated: bool) -> bool {
        if correlated {
            self.awaiting_observation = false;
            self.observation_request = None;
        }
        if self
            .observation
            .is_some_and(|current| current.seqno > layout.seqno)
        {
            return false;
        }
        self.observation = Some(layout);
        true
    }

    fn invalidate_fetched_rows(&mut self, range: Range<StableRowIndex>) {
        if self.fetching {
            for requested in &self.fetch_ranges {
                let start = range.start.max(requested.start);
                let end = range.end.min(requested.end);
                self.fetch_invalidated.extend(start..end);
            }
        }
    }

    /// A pushed update. Without its lines (they did not decode) every row
    /// of the screen is fetched again. A size no terminal has is refused.
    /// True when the pane is hidden and what it shows changed: anything but
    /// a new title alone, which the server sends with the cursor's row.
    pub fn apply_changes(
        &mut self,
        head: RenderHead,
        lines: Option<LineEntries>,
    ) -> Result<bool, crate::Error> {
        let dims = head.dimensions;
        let sane = 1..=MAX_PANE_CELLS_EACH_WAY;
        if !sane.contains(&dims.viewport_rows) || !sane.contains(&dims.cols) {
            return Err(crate::Error::Frame("a pane size no terminal has"));
        }
        let target = Target {
            dims,
            cursor: head.cursor_position,
            alt: head.alt_screen_active,
            mouse_grabbed: head.mouse_grabbed,
            title: head.title,
        };
        let same_render_mode = self.target.as_ref().is_some_and(|previous| {
            previous.dims.same_line_layout(&target.dims)
                && previous.alt == target.alt
                && previous.mouse_grabbed == target.mouse_grabbed
        });
        if !same_render_mode {
            self.publication = self
                .publication
                .checked_add(1)
                .ok_or(crate::Error::Frame("pane publication epoch exhausted"))?;
            self.metadata = None;
            self.metadata_verified = false;
        }
        let changed_hidden = !self.visible
            && self.target.as_ref().is_none_or(|previous| {
                previous.title == target.title
                    || previous.dims != target.dims
                    || previous.cursor != target.cursor
                    || previous.alt != target.alt
                    || !head.dirty_lines.is_empty()
                    || lines.as_ref().is_none_or(|entries| {
                        entries.lines.iter().any(|(row, _)| *row != target.cursor.y)
                    })
            });
        if !target.fits_native_viewport() {
            // A desktop resize can arrive before the next inventory poll.
            // Native code decides whether to fit it or offer View Only's
            // explicit recovery; neither decision needs these rows. Retire
            // cached coordinates now, including an older outstanding read,
            // and rebuild from a full screen if the pane returns to bounds.
            self.epoch = self
                .epoch
                .checked_add(1)
                .ok_or(crate::Error::Frame("pane layout epoch exhausted"))?;
            self.lines.clear();
            self.absent.clear();
            self.dirty.clear();
            self.shown = Shown::default();
            self.drawn = None;
            self.shown_palette = None;
            self.target = Some(target);
            return Ok(changed_hidden);
        }
        self.reported_oversized = None;
        if self.visible {
            let viewport = target.viewport();
            // Resizing an alternate-screen program can reflow the primary
            // screen behind it. Its old stable-row coordinates stay invalid
            // even if the program resizes back before returning. Remember
            // this at observation time, including while a read delays paint.
            let across_alt = target.alt
                || self.shown.alt.is_some()
                || self.target.as_ref().is_some_and(|previous| previous.alt);
            if across_alt && (target.rows(), target.dims.cols) != (self.shown.rows, self.shown.cols)
            {
                self.shown.primary = None;
            }
            if !target.alt
                && self.shown.painted
                && self.shown.primary.is_none_or(|old_top| {
                    let floor = target.dims.scrollback_top;
                    let old_history = self.shown.primary_history_rows;
                    let old_floor = old_top.saturating_sub(offset(0, old_history));
                    floor > offset(old_top, self.shown.rows)
                        || (floor > old_floor && distance(floor, target.top()) < old_history)
                })
            {
                // Only join rows to the old primary screen when its layout is
                // still known, retained history is continuous, and a remote
                // scrollback clear or trim has not removed part of our copy.
                // Resetting the phone clears its old scrollback and exits the
                // alternate screen before replaying the surviving primary.
                self.shown = Shown::default();
                self.drawn = None;
                self.shown_palette = None;
            }
            let retained = self.retained_rows(&target);
            let retain_row =
                |row: &StableRowIndex| retained.iter().any(|range| range.contains(row));
            if let Some(previous) = self.target.clone() {
                if previous.alt != target.alt || !previous.dims.same_line_layout(&target.dims) {
                    self.epoch = self
                        .epoch
                        .checked_add(1)
                        .ok_or(crate::Error::Frame("pane layout epoch exhausted"))?;
                    self.lines.clear();
                    self.absent.clear();
                } else if previous.top() != target.top() {
                    // The server reports the rows that changed on the screen
                    // only. Output lands at and below the cursor, so a row
                    // from there may have been written and scrolled off since
                    // the last update, and what is cached for it is out of
                    // date: fetch it again. Rows above the cursor were done.
                    let unsettled = previous.cursor.y.max(previous.top()).min(target.top());
                    self.invalidate_fetched_rows(unsettled..target.top());
                    self.lines
                        .retain(|row, _| *row < unsettled || viewport.contains(row));
                }
            }
            // A slow row read or repeated metadata contention can hold up
            // rendering while ordinary output continues scrolling. Keep the
            // final rows of the shown screen and the bounded catch-up horizon,
            // not every row that passed through an earlier viewport.
            self.lines.retain(|row, _| retain_row(row));
            self.absent.retain(retain_row);
            self.dirty.retain(|row| viewport.contains(row));
            let dirty = match lines {
                Some(_) => head.dirty_lines,
                None => vec![viewport.clone()],
            };
            for range in dirty {
                let start = range.start.max(viewport.start);
                let end = range.end.min(viewport.end);
                self.invalidate_fetched_rows(start..end);
                self.dirty.extend(start..end);
                self.lines.retain(|row, _| !(start..end).contains(row));
            }
            for (row, line) in lines.map(LineEntries::linked_lines).unwrap_or_default() {
                self.invalidate_fetched_rows(row..row.saturating_add(1));
                if !retain_row(&row) {
                    continue;
                }
                if viewport.contains(&row) {
                    self.dirty.insert(row);
                }
                self.absent.remove(&row);
                self.lines.insert(row, line);
            }
        }
        self.target = Some(target);
        Ok(changed_hidden)
    }

    /// Stores a GetLines reply; rows asked for and not returned are gone
    /// from the server and draw as blank.
    pub fn apply_lines(&mut self, entries: LineEntries, requested: &[Range<StableRowIndex>]) {
        self.fetching = false;
        if self.fetch_epoch != self.epoch {
            self.fetch_ranges.clear();
            self.fetch_invalidated.clear();
            return;
        }
        let retained = self
            .target
            .as_ref()
            .map(|target| self.retained_rows(target))
            .unwrap_or([0..0, 0..0]);
        let retain_row = |row: &StableRowIndex| retained.iter().any(|range| range.contains(row));
        let mut returned = BTreeSet::new();
        for (row, line) in entries.linked_lines() {
            if self.fetch_invalidated.contains(&row)
                || !requested.iter().any(|range| range.contains(&row))
                || !retain_row(&row)
            {
                continue;
            }
            returned.insert(row);
            // A newer pushed row always wins over this asynchronous read.
            self.lines.entry(row).or_insert(line);
        }
        for range in requested {
            self.absent.extend(range.clone().filter(|row| {
                retain_row(row)
                    && !returned.contains(row)
                    && !self.fetch_invalidated.contains(row)
                    && !self.lines.contains_key(row)
            }));
        }
        self.fetch_ranges.clear();
        self.fetch_invalidated.clear();
    }

    pub fn set_fetching(&mut self, ranges: &[Range<StableRowIndex>]) {
        self.fetching = true;
        self.fetch_epoch = self.epoch;
        self.fetch_ranges = ranges.to_vec();
        self.fetch_invalidated.clear();
    }

    /// A rejected fenced read says nothing about whether its rows exist.
    /// Keep the last display and request fresh metadata before another fetch.
    pub fn reject_lines(&mut self) {
        self.fetching = false;
        self.fetch_ranges.clear();
        self.fetch_invalidated.clear();
        self.require_observation();
    }

    /// The pane was asked to become `rows` by `cols`.
    pub fn expect_size(&mut self, rows: usize, cols: usize) {
        self.resizing = Some((rows, cols));
    }

    /// The server answered the resize; draw at whatever size it reports.
    pub fn size_settled(&mut self) {
        self.resizing = None;
    }

    /// Drawing waits while a requested size is pending and not yet reported.
    fn waiting_for_size(&self, target: &Target) -> bool {
        self.resizing
            .is_some_and(|size| size != (target.rows(), target.dims.cols))
    }

    pub fn is_fetching(&self) -> bool {
        self.fetching
    }

    /// The native owner must see an oversized geometry before this mirror
    /// requests or paints its cells. No bytes, colors or completion witness
    /// are published, so this cannot reset the last screen or enable input.
    /// An older bounded row read retains its own slot until its reply arrives.
    pub fn take_oversized_output(&mut self) -> Option<Output> {
        let target = self.target.as_ref()?;
        if !self.visible
            || self.awaiting_observation
            || target.fits_native_viewport()
            || self.waiting_for_size(target)
        {
            return None;
        }
        let geometry = (target.rows(), target.dims.cols);
        if self.reported_oversized == Some(geometry) {
            return None;
        }
        self.reported_oversized = Some(geometry);
        Some(Output {
            rows: geometry.0,
            cols: geometry.1,
            bytes: Vec::new(),
            complete: false,
            palette: None,
        })
    }

    /// A successfully observed unchanged target needs no output bytes, but
    /// still settles a prior busy/waiting state once every row is available.
    pub fn is_drawable(&self) -> bool {
        self.visible
            && !self.fetching
            && !self.awaiting_observation
            && (!self.metadata_required || self.metadata_verified)
            && self.target.as_ref().is_some_and(|target| {
                target.fits_native_viewport() && !self.waiting_for_size(target)
            })
            && self.wanted().is_empty()
    }

    fn plan(&self, target: &Target) -> Plan {
        let top = target.top();
        let resized = (target.rows(), target.dims.cols) != (self.shown.rows, self.shown.cols);
        if target.alt {
            return match self.shown.alt {
                Some(old_top) if !resized && old_top == top => Plan::Dirty,
                _ => Plan::Full,
            };
        }
        let returning = self.shown.alt.is_some();
        let history = history_rows(target.rows(), target.dims.cols);
        match self.shown.primary {
            None => Plan::Stream {
                from: top
                    .saturating_sub(offset(0, history))
                    .max(target.dims.scrollback_top)
                    .min(top),
            },
            Some(old_top) if resized || top < old_top || (top == old_top && returning) => {
                Plan::Full
            }
            Some(old_top) if top == old_top => Plan::Dirty,
            Some(old_top) => {
                let rows = target.rows();
                let entering = if distance(old_top, top) <= rows + history {
                    offset(old_top, rows)
                } else {
                    top.saturating_sub(offset(0, history))
                };
                Plan::Scroll {
                    old_top,
                    entering,
                    all: returning,
                }
            }
        }
    }

    /// Rows that may contribute to the next publication. The second range
    /// preserves the old shown screen until its final rows have scrolled out;
    /// intermediate output beyond the phone's history budget is not retained.
    /// Two fixed ranges avoid an allocation on every pushed update.
    fn retained_rows(&self, target: &Target) -> [Range<StableRowIndex>; 2] {
        let viewport = target.viewport();
        match self.plan(target) {
            Plan::Stream { from } => [from..viewport.end, 0..0],
            Plan::Scroll {
                old_top, entering, ..
            } => {
                let from = if entering == offset(old_top, target.rows()) {
                    entering.saturating_sub(1)
                } else {
                    entering
                };
                [
                    from.max(target.dims.scrollback_top).min(viewport.start)..viewport.end,
                    target.leaving(old_top),
                ]
            }
            Plan::Full | Plan::Dirty => [viewport, 0..0],
        }
    }

    fn needed(&self, target: &Target, plan: Plan) -> Vec<Range<StableRowIndex>> {
        let viewport = target.viewport();
        let dirty = || -> Vec<Range<StableRowIndex>> {
            self.dirty
                .range(viewport.clone())
                .map(|row| *row..row + 1)
                .collect()
        };
        let mut needed = match plan {
            Plan::Stream { from } => std::iter::once(from..viewport.end).collect(),
            Plan::Full => vec![viewport.clone()],
            Plan::Scroll {
                old_top,
                entering,
                all,
            } => {
                // With the row above the entering ones while the phone's
                // bottom row shows it, in case it wraps into them.
                let from = if entering == offset(old_top, target.rows()) {
                    entering.saturating_sub(1)
                } else {
                    entering
                };
                let mut needed = vec![
                    target.leaving(old_top),
                    from.max(target.dims.scrollback_top).min(viewport.end)..viewport.end,
                ];
                if all {
                    needed.push(viewport.clone());
                } else {
                    needed.extend(dirty());
                }
                needed
            }
            Plan::Dirty => dirty(),
        };
        // A row drawn in place that wraps carries on into the row below,
        // whose first cell is then needed as well.
        if matches!(plan, Plan::Scroll { .. } | Plan::Dirty) {
            let below: Vec<_> = needed
                .iter()
                .flat_map(Clone::clone)
                .filter(|row| self.lines.get(row).is_some_and(Line::last_cell_was_wrapped))
                .map(|row| offset(row, 1))
                .filter(|row| viewport.contains(row))
                .map(|row| row..offset(row, 1))
                .collect();
            needed.extend(below);
        }
        needed
    }

    /// The rows to fetch before the pane can be drawn, as GetLines ranges.
    pub fn wanted(&self) -> Vec<Range<StableRowIndex>> {
        let Some(target) = self.target.as_ref().filter(|target| {
            self.visible
                && target.fits_native_viewport()
                && !self.fetching
                && !self.awaiting_observation
                && !self.waiting_for_size(target)
        }) else {
            return Vec::new();
        };
        let mut missing = BTreeSet::new();
        for range in self.needed(target, self.plan(target)) {
            missing.extend(
                range.filter(|row| !self.lines.contains_key(row) && !self.absent.contains(row)),
            );
        }
        let mut ranges: Vec<Range<StableRowIndex>> = Vec::new();
        for row in missing {
            match ranges.last_mut() {
                Some(last) if last.end == row => last.end = row + 1,
                _ => ranges.push(row..row + 1),
            }
        }
        ranges
    }

    /// Draws what changed once every row it needs is here, as outputs for
    /// the phone's terminal to take in order, each a piece of its own.
    pub fn render(&mut self) -> Vec<Output> {
        let mut outputs = Vec::new();
        if !self.visible
            || self.fetching
            || self.awaiting_observation
            || !self.wanted().is_empty()
            || (self.metadata_required && !self.metadata_verified)
        {
            return outputs;
        }
        let Some(target) = self.target.clone() else {
            return outputs;
        };
        if !target.fits_native_viewport() || self.waiting_for_size(&target) {
            return outputs;
        }
        let plan = self.plan(&target);
        let viewport = target.viewport();
        let changed_rows = self.dirty.range(viewport.clone()).count();
        let palette_changed = self
            .metadata
            .as_ref()
            .is_some_and(|facts| self.shown_palette.as_deref() != Some(facts.palette.as_ref()));
        if plan == Plan::Dirty
            && changed_rows == 0
            && self.drawn.as_ref() == Some(&target)
            && !palette_changed
        {
            self.lines.clear();
            self.absent.clear();
            self.dirty.clear();
            return outputs;
        }

        let rows = target.rows();
        let cols = target.dims.cols;
        let top = target.top();
        if !self.shown.painted {
            // Whatever the terminal showed before (another pane, perhaps in
            // its alternate screen) goes, with its history: a full reset,
            // which the phone's terminal charges both screens and the
            // history it keeps, all one piece of output may cost. Pastes are
            // bracketed from here on, so the session can hand each one to
            // the server whole, which brackets it again only if the pane's
            // program asked.
            outputs.push(Output {
                rows,
                cols,
                bytes: b"\x1bc\x1b[?25l\x1b[?2004h".to_vec(),
                complete: false,
                palette: None,
            });
        }
        let mut out = String::from("\x1b[?25l");
        // Global reverse video is presentation state, independent of SGR's
        // per-cell inverse attribute. Always settle it for this candidate.
        out.push_str(if target.dims.reverse_video {
            "\x1b[?5h"
        } else {
            "\x1b[?5l"
        });
        // The screen drawn on is blank now: wiped above, or an alternate
        // screen entered here, which clears it.
        let wiped = !self.shown.painted || (target.alt && self.shown.alt.is_none());
        if target.alt && self.shown.alt.is_none() {
            out.push_str("\x1b[?1049h");
        } else if !target.alt && self.shown.alt.is_some() {
            out.push_str("\x1b[?1049l");
        }
        let line = |row: StableRowIndex| self.lines.get(&row);
        let at = |row: StableRowIndex, from: StableRowIndex| distance(from, row);
        // Draws `row` on screen row `y`. A row that wraps carries on into
        // the first cell of the row below, so the phone marks the wrap too;
        // never from the bottom row, where that would scroll: true when the
        // cursor waits past it there instead.
        let in_place = |out: &mut String, row: StableRowIndex, y: usize| {
            render::move_to(out, y, 0);
            let wraps = paint(out, line(row), line(offset(row, 1)), cols, y, wiped);
            if wraps && y + 1 < rows {
                render::continue_onto(out, line(offset(row, 1)));
                return false;
            }
            wraps
        };
        match plan {
            Plan::Stream { from } => {
                // The primary screen was not drawn since the wipe, so every
                // row lands on a blank one, or scrolls in blank.
                out.push_str("\x1b[H");
                // The row written last, and whether it wraps.
                let mut previous: Option<(StableRowIndex, bool)> = None;
                // The screen row the next one lands on.
                let mut y = 0;
                for row in from..viewport.end {
                    if row < top && line(row).is_none() {
                        continue;
                    }
                    match previous {
                        Some((above, true)) if offset(above, 1) == row => {
                            render::carry_on(&mut out, line(row));
                        }
                        Some(_) => out.push_str("\r\n"),
                        None => {}
                    }
                    let wraps = paint(&mut out, line(row), line(offset(row, 1)), cols, y, true);
                    previous = Some((row, wraps));
                    y = (y + 1).min(rows.saturating_sub(1));
                }
            }
            Plan::Full => {
                for row in viewport.clone() {
                    in_place(&mut out, row, at(row, top));
                }
            }
            Plan::Scroll {
                old_top,
                entering,
                all,
            } => {
                let redrawn = |row: &StableRowIndex| all || self.dirty.contains(row);
                let leaving = target.leaving(old_top);
                let mut wraps = false;
                for row in leaving.clone() {
                    wraps = in_place(&mut out, row, at(row, old_top));
                }
                // The phone's bottom row shows the row above the first one
                // entering; if that row wraps, the first entering row
                // carries it on, from the cursor waiting past it. Drawn there
                // just now if it left; else drawn again, unless it is drawn
                // in place below, where it carries on.
                let above = entering.saturating_sub(1);
                let bottom = rows.saturating_sub(1);
                let continued =
                    entering == offset(old_top, rows) && above >= target.dims.scrollback_top;
                if !(continued && leaving.contains(&above)) {
                    render::move_to(&mut out, bottom, 0);
                    wraps = continued
                        && !redrawn(&above)
                        && line(above).is_some_and(Line::last_cell_was_wrapped)
                        && paint(&mut out, line(above), line(entering), cols, bottom, false);
                }
                // Each entering row scrolls in blank.
                for row in entering..viewport.end {
                    if wraps {
                        render::carry_on(&mut out, line(row));
                    } else {
                        out.push('\n');
                    }
                    wraps = paint(
                        &mut out,
                        line(row),
                        line(offset(row, 1)),
                        cols,
                        bottom,
                        true,
                    );
                }
                for row in top..entering.min(viewport.end) {
                    if redrawn(&row) {
                        in_place(&mut out, row, at(row, top));
                    }
                }
            }
            Plan::Dirty => {
                for row in self.dirty.range(viewport.clone()) {
                    in_place(&mut out, *row, at(*row, top));
                }
            }
        }

        let cursor = target.cursor;
        let mut visibility = cursor.visibility;
        if viewport.contains(&cursor.y) {
            render::move_to(
                &mut out,
                at(cursor.y, top),
                cursor.x.min(cols.saturating_sub(1)),
            );
        } else {
            visibility = CursorVisibility::Hidden;
        }
        render::cursor_style(&mut out, cursor.shape, visibility);
        if target.title != self.shown.title {
            render::title(&mut out, &target.title);
        }

        self.shown.painted = true;
        self.shown.rows = rows;
        self.shown.cols = cols;
        self.shown.title.clone_from(&target.title);
        if target.alt {
            self.shown.alt = Some(top);
        } else {
            self.shown.alt = None;
            self.shown.primary = Some(top);
            self.shown.primary_history_rows =
                distance(target.dims.scrollback_top, top).min(history_rows(rows, cols));
        }
        self.drawn = Some(target);
        self.lines.clear();
        self.absent.clear();
        self.dirty.clear();
        outputs.push(Output {
            rows,
            cols,
            bytes: out.into_bytes(),
            complete: true,
            palette: if palette_changed {
                self.metadata.as_ref().map(|facts| {
                    self.shown_palette = Some(facts.palette.clone());
                    facts.native_palette()
                })
            } else {
                None
            },
        });
        outputs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use termwiz::cell::{Cell, CellAttributes};
    use termwiz::surface::CursorShape;

    fn head(top: StableRowIndex) -> RenderHead {
        RenderHead {
            pane_id: 1,
            mouse_grabbed: false,
            alt_screen_active: false,
            cursor_position: CursorPosition {
                x: 0,
                y: top + 1,
                shape: CursorShape::Default,
                visibility: CursorVisibility::Visible,
            },
            dimensions: Dimensions {
                cols: 32,
                viewport_rows: 2,
                scrollback_rows: usize::try_from(top + 2).unwrap(),
                physical_top: top,
                scrollback_top: 0,
                dpi: 96,
                pixel_width: 320,
                pixel_height: 40,
                reverse_video: false,
            },
            tiered_scrollback_status: None,
            dirty_lines: std::iter::once(top + 1..top + 2).collect(),
            title: "busy pane".to_owned(),
            working_dir: None,
        }
    }

    fn entries(rows: impl IntoIterator<Item = StableRowIndex>) -> LineEntries {
        let mut entries = LineEntries::default();
        entries.lines = rows
            .into_iter()
            .map(|row| {
                let mut line = Line::with_width(0, 0);
                for (column, ch) in format!("row-{row}").chars().enumerate() {
                    line.set_cell(column, Cell::new(ch, CellAttributes::default()), 0);
                }
                (row, line)
            })
            .collect();
        entries
    }

    fn sized_head(rows: usize, cols: usize) -> RenderHead {
        let mut update = head(0);
        update.dimensions.viewport_rows = rows;
        update.dimensions.cols = cols;
        update.dimensions.scrollback_rows = rows;
        update.dirty_lines = std::iter::once(0..offset(0, rows)).collect();
        update
    }

    #[test]
    fn oversized_panes_report_geometry_without_reading_or_painting_cells() {
        for (rows, cols) in [(4096, 4096), (513, 1), (1, 513), (129, 256)] {
            let mut mirror = PaneMirror::new(true);
            mirror.require_render_metadata();
            mirror
                .apply_changes(sized_head(rows, cols), Some(entries([0, 1])))
                .unwrap();
            assert!(
                mirror.lines.is_empty(),
                "oversized bonus rows are not retained"
            );
            assert!(mirror.dirty.is_empty());
            assert!(
                mirror.wanted().is_empty(),
                "do not fetch an unusable screen"
            );
            assert!(mirror.metadata_check().is_none());
            let output = mirror
                .take_oversized_output()
                .expect("native recovery needs geometry");
            assert_eq!((output.rows, output.cols), (rows, cols));
            assert!(output.bytes.is_empty() && output.palette.is_none());
            assert!(!output.complete && !mirror.is_drawable());
            assert!(
                mirror.render().is_empty(),
                "no synthetic truncated or blank screen"
            );
            assert!(
                mirror.take_oversized_output().is_none(),
                "one event per size and visit"
            );
            mirror.apply_changes(sized_head(rows, cols), None).unwrap();
            assert!(
                mirror.take_oversized_output().is_none(),
                "output floods do not repeat recovery"
            );
        }
    }

    #[test]
    fn largest_supported_native_viewports_still_request_the_complete_screen() {
        for (rows, cols) in [(512, 64), (64, 512), (128, 256)] {
            let mut mirror = PaneMirror::new(true);
            mirror.apply_changes(sized_head(rows, cols), None).unwrap();
            assert!(mirror.take_oversized_output().is_none());
            assert_eq!(mirror.wanted(), vec![0..offset(0, rows)]);
            let wanted = mirror.wanted();
            mirror.set_fetching(&wanted);
            mirror.apply_lines(entries(0..offset(0, rows)), &wanted);
            let output = mirror.render();
            assert!(output.last().is_some_and(|output| output.complete));
            assert!(mirror.is_drawable());
        }
    }

    #[test]
    fn oversized_recovery_does_not_wait_for_old_rows_or_reuse_them_after_fitting() {
        let mut mirror = PaneMirror::new(true);
        mirror.apply_changes(head(0), Some(entries(0..2))).unwrap();
        assert!(!mirror.render().is_empty());
        mirror.apply_changes(head(0), None).unwrap();
        let old = mirror.wanted();
        mirror.set_fetching(&old);

        mirror.apply_changes(sized_head(4096, 4096), None).unwrap();
        assert!(
            mirror.is_fetching(),
            "the old read keeps its slot until settlement"
        );
        assert!(
            mirror.take_oversized_output().is_some(),
            "recovery does not wait for it"
        );
        mirror.apply_changes(head(0), None).unwrap();
        mirror.apply_lines(entries(0..2), &old);
        assert!(
            mirror.lines.is_empty(),
            "the old layout cannot populate the new frame"
        );
        assert_eq!(mirror.wanted(), vec![0..2]);
        let fresh = mirror.wanted();
        mirror.set_fetching(&fresh);
        mirror.apply_lines(entries(0..2), &fresh);
        let output = mirror.render();
        assert_eq!(output.len(), 2);
        assert!(
            output[0].bytes.starts_with(b"\x1bc"),
            "rebuild after a missed reflow"
        );
        assert!(output[1].complete);

        mirror.apply_changes(sized_head(4096, 4096), None).unwrap();
        assert!(
            mirror.take_oversized_output().is_some(),
            "a later resize starts a new recovery"
        );
    }

    #[test]
    fn oversized_geometry_respects_visibility_observation_and_resize_gates() {
        let mut mirror = PaneMirror::new(false);
        mirror.apply_changes(sized_head(129, 256), None).unwrap();
        assert!(mirror.take_oversized_output().is_none());
        mirror.show();
        mirror.expect_observation(42);
        assert!(mirror.take_oversized_output().is_none());
        let layout = LineReadLayout {
            seqno: 7,
            dimensions: sized_head(129, 256).dimensions,
        };
        mirror.observe(layout, true);
        mirror.expect_size(2, 32);
        assert!(
            mirror.take_oversized_output().is_none(),
            "do not race an admitted fit"
        );
        mirror.size_settled();
        assert!(mirror.take_oversized_output().is_some());
        mirror.hide();
        assert!(mirror.take_oversized_output().is_none());
        mirror.show();
        assert!(
            mirror.take_oversized_output().is_some(),
            "a new visit may choose a different mode"
        );
    }

    #[test]
    fn scrolling_during_an_unanswered_initial_read_keeps_only_mobile_history() {
        for late_row_exists in [false, true] {
            let mut mirror = PaneMirror::new(true);
            mirror.apply_changes(head(0), Some(entries([1]))).unwrap();
            let requested = mirror.wanted();
            assert_eq!(requested, vec![0..1]);
            mirror.set_fetching(&requested);
            for top in 1..=1024 {
                mirror
                    .apply_changes(head(top), Some(entries([top + 1])))
                    .unwrap();
                assert!(mirror.lines.len() <= PHONE_HISTORY_ROWS + 2);
                assert!(mirror.dirty.len() <= 2);
            }
            // The original read remains valid for its old coordinates, but
            // neither its late row nor its absence belongs to this horizon.
            let reply = if late_row_exists {
                entries([0])
            } else {
                LineEntries::default()
            };
            mirror.apply_lines(reply, &requested);
            assert!(!mirror.lines.contains_key(&0));
            assert!(mirror.absent.is_empty());
            assert!(mirror.wanted().is_empty());
            let outputs = mirror.render();
            let final_output = outputs.last().expect("latest screen can be published");
            assert!(final_output.complete);
            assert!(String::from_utf8_lossy(&final_output.bytes).contains("row-1025"));
        }
    }

    #[test]
    fn stalled_scroll_catch_up_preserves_the_shown_screen_and_latest_history() {
        let mut mirror = PaneMirror::new(true);
        mirror
            .apply_changes(head(0), Some(entries([0, 1])))
            .unwrap();
        assert!(!mirror.render().is_empty());
        mirror.apply_changes(head(1), Some(entries([2]))).unwrap();
        let requested = mirror.wanted();
        assert_eq!(requested, vec![0..2]);
        mirror.set_fetching(&requested);
        for top in 2..=1024 {
            mirror
                .apply_changes(head(top), Some(entries([top + 1])))
                .unwrap();
            assert!(mirror.lines.len() <= PHONE_HISTORY_ROWS + 4);
            assert!(mirror.dirty.len() <= 2);
        }
        // These are the final rows of the screen the phone still shows;
        // pruning only against the latest viewport would discard them.
        mirror.apply_lines(entries([0, 1]), &requested);
        assert!(mirror.lines.contains_key(&0));
        assert!(mirror.lines.contains_key(&1));
        assert!(!mirror.lines.contains_key(&2));
        assert!(mirror.wanted().is_empty());
        let outputs = mirror.render();
        let final_output = outputs.last().expect("scroll catch-up can be published");
        assert!(final_output.complete);
        let painted = String::from_utf8_lossy(&final_output.bytes);
        assert!(painted.contains("row-0"));
        assert!(painted.contains("row-1"));
        assert!(painted.contains("row-1025"));
        assert!(mirror.lines.is_empty());
        assert!(mirror.dirty.is_empty());
    }

    #[test]
    fn pushed_bonus_rows_outside_the_render_horizon_are_not_retained() {
        let mut mirror = PaneMirror::new(true);
        mirror
            .apply_changes(head(0), Some(entries([-10, 0, 1, 2, 100_000])))
            .unwrap();
        assert_eq!(mirror.lines.len(), 2);
        assert_eq!(mirror.dirty, BTreeSet::from([0, 1]));
        assert!(mirror.wanted().is_empty());
        assert!(!mirror.render().is_empty());
    }

    #[test]
    fn partial_eviction_keeps_scrolling_without_reading_past_the_retention_floor() {
        let mut mirror = PaneMirror::new(true);
        mirror.apply_changes(head(0), Some(entries(0..2))).unwrap();
        mirror.render();
        for top in 1..=4 {
            let mut update = head(top);
            update.dimensions.scrollback_top = top;
            update.dimensions.scrollback_rows = 2;
            mirror
                .apply_changes(update, Some(entries([top + 1])))
                .unwrap();
            let wanted = mirror.wanted();
            assert_eq!(wanted, vec![top..top + 1]);
            mirror.set_fetching(&wanted);
            mirror.apply_lines(entries([top]), &wanted);
            let output = mirror.render();
            assert_eq!(
                output.len(),
                1,
                "ordinary scrolling must not reset the phone"
            );
            assert!(output[0].complete);
            assert!(
                String::from_utf8_lossy(&output[0].bytes).contains(&format!("row-{}", top + 1))
            );
        }
    }

    #[test]
    fn advancing_retention_during_a_fetch_rebuilds_only_the_surviving_history() {
        let mut mirror = PaneMirror::new(true);
        mirror.apply_changes(head(0), Some(entries(0..2))).unwrap();
        mirror.render();
        mirror.apply_changes(head(1), Some(entries([2]))).unwrap();
        let stale = mirror.wanted();
        mirror.set_fetching(&stale);
        for top in [20, 40] {
            let mut update = head(top);
            update.dimensions.scrollback_top = top - 3;
            update.dimensions.scrollback_rows = 5;
            mirror
                .apply_changes(update, Some(entries([top + 1])))
                .unwrap();
        }
        mirror.apply_lines(entries(0..2), &stale);
        let surviving = mirror.wanted();
        assert_eq!(surviving, vec![37..41]);
        mirror.set_fetching(&surviving);
        mirror.apply_lines(entries(37..41), &surviving);
        let output = mirror.render();
        assert_eq!(output.len(), 2);
        assert!(!output[0].complete);
        assert!(output[1].complete);
        let painted = String::from_utf8_lossy(&output[1].bytes);
        for row in 37..=41 {
            assert!(painted.contains(&format!("row-{row}")));
        }
        assert!(mirror.is_drawable());
    }

    #[test]
    fn alternate_resize_invalidates_the_old_primary_even_before_paint_or_after_resizing_back() {
        for paint_alternate in [false, true] {
            for return_cols in [16, 32] {
                let mut mirror = PaneMirror::new(true);
                mirror.apply_changes(head(3), Some(entries(0..5))).unwrap();
                mirror.render();

                let mut editor = head(0);
                editor.alt_screen_active = true;
                editor.dimensions.cols = 16;
                mirror.apply_changes(editor, Some(entries(0..2))).unwrap();
                if paint_alternate {
                    assert!(!mirror.render().is_empty());
                }

                let mut shell = head(4);
                shell.dimensions.cols = return_cols;
                mirror.apply_changes(shell, Some(entries([5]))).unwrap();
                let wanted = mirror.wanted();
                assert_eq!(
                    wanted,
                    vec![0..5],
                    "the primary's reflowed history is needed"
                );
                mirror.set_fetching(&wanted);
                mirror.apply_lines(entries(0..5), &wanted);
                let output = mirror.render();
                assert_eq!(output.len(), 2);
                assert!(
                    output[0].bytes.starts_with(b"\x1bc"),
                    "clear the old local history"
                );
                assert!(output[1].complete);
            }
        }
    }

    #[test]
    fn shrinking_retained_history_reseeds_from_the_new_floor() {
        for floor in [2, 4] {
            let mut mirror = PaneMirror::new(true);
            mirror.apply_changes(head(4), Some(entries(0..6))).unwrap();
            mirror.render();

            let mut trimmed = head(4);
            trimmed.dimensions.scrollback_top = floor;
            trimmed.dimensions.scrollback_rows = usize::try_from(6 - floor).unwrap();
            mirror.apply_changes(trimmed, Some(entries([5]))).unwrap();
            let wanted = mirror.wanted();
            assert_eq!(wanted, vec![floor..5]);
            mirror.set_fetching(&wanted);
            mirror.apply_lines(entries(floor..5), &wanted);
            let output = mirror.render();
            assert_eq!(output.len(), 2);
            assert!(output[0].bytes.starts_with(b"\x1bc"));
            assert!(output[1].complete);
        }
    }
}
