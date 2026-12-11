//! The fleet viewer: a FrankenTUI model of panes and detections.
//!
//! The host (browser JavaScript) owns all network I/O. It fetches `/panes` and
//! `/events`, follows `/stream/events`, and hands the bodies to the model;
//! the model only decodes, keeps bounded state and renders. It is read-only:
//! no key sends anything to a pane.

use std::collections::VecDeque;

use ftui_core::event::{Event, KeyCode, KeyEvent, KeyEventKind};
use ftui_render::cell::{Cell, CellAttrs, PackedRgba, StyleFlags};
use ftui_render::frame::Frame;
use ftui_runtime::program::{Cmd, Model};

use crate::wire::{self, Detection, Pane, StreamUpdate};

/// Detections kept for display; older ones fall off the end.
pub const MAX_EVENTS: usize = 500;
/// Panes kept; a larger fleet is shown truncated with a visible count.
pub const MAX_PANES: usize = 4096;
/// Data older than this is labelled stale.
pub const STALE_AFTER_MS: i64 = 30_000;

fn pane_capture_uuid(pane: &Pane) -> Option<&str> {
    // Distributed registration UUIDs name the remote source; capture_uuid
    // names the stored output. Local inventories use pane_uuid for both.
    // An explicit empty binding must not fall back to the registration.
    pane.capture_uuid
        .as_deref()
        .or(pane.pane_uuid.as_deref())
        .filter(|uuid| !uuid.is_empty())
}

/// Which list the viewer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Panes,
    Events,
}

/// State of the live `/stream/events` subscription, as the host reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// Not yet connected, or the host closed it.
    Disconnected,
    /// Connecting or reconnecting.
    Connecting,
    /// The server sent `ready`; frames are flowing.
    Live,
}

/// Messages: terminal-style input from the renderer.
#[derive(Debug)]
pub enum FleetMsg {
    Input(Event),
}

/// An empty initial list may select its first arriving row. Losing an existing
/// selection is different: only deliberate navigation may select another pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selection {
    Pending,
    Row(usize),
    Removed,
}

#[derive(Debug)]
enum SelectionAnchor {
    Pane {
        id: u64,
        uuid: Option<String>,
        first_seen_at: Option<i64>,
    },
    PersistedDetection {
        id: i64,
        event_cursor: Option<String>,
        pane_id: u64,
        pane_uuid: Option<String>,
    },
    UnstoredDetection(Detection),
}

impl From<Event> for FleetMsg {
    fn from(event: Event) -> Self {
        Self::Input(event)
    }
}

/// The browser fleet viewer.
#[derive(Debug)]
pub struct FleetModel {
    view: View,
    panes: Vec<Pane>,
    panes_truncated: u64,
    panes_loaded_at_ms: Option<i64>,
    events: VecDeque<Detection>,
    events_loaded_at_ms: Option<i64>,
    stream: StreamState,
    last_frame_at_ms: Option<i64>,
    lag_frames: u64,
    gap_panes: Vec<u64>,
    selection: Selection,
    now_ms: i64,
    last_error: Option<String>,
    refresh_requested: bool,
}

impl Default for FleetModel {
    fn default() -> Self {
        Self::new()
    }
}

impl FleetModel {
    #[must_use]
    pub fn new() -> Self {
        Self {
            view: View::Panes,
            panes: Vec::new(),
            panes_truncated: 0,
            panes_loaded_at_ms: None,
            events: VecDeque::new(),
            events_loaded_at_ms: None,
            stream: StreamState::Disconnected,
            last_frame_at_ms: None,
            lag_frames: 0,
            gap_panes: Vec::new(),
            selection: Selection::Pending,
            now_ms: 0,
            last_error: None,
            refresh_requested: false,
        }
    }

    /// Wall-clock time from the host, used only for freshness labels.
    pub fn set_now_ms(&mut self, now_ms: i64) {
        self.now_ms = now_ms;
    }

    /// Replace the pane inventory with a `/panes` body.
    pub fn ingest_panes(&mut self, body: &str) -> Result<usize, wire::WireError> {
        match wire::decode_panes(body) {
            Ok(inventory) => {
                let mut panes = inventory.panes;
                let selected = if self.view == View::Panes {
                    self.selection_anchor()
                } else {
                    None
                };
                panes.sort_by_key(|p| p.pane_id);
                self.panes_truncated = inventory
                    .omitted
                    .saturating_add(panes.len().saturating_sub(MAX_PANES) as u64);
                panes.truncate(MAX_PANES);
                let count = panes.len();
                self.panes = panes;
                self.panes_loaded_at_ms = Some(self.now_ms);
                self.last_error = None;
                self.reconcile_selection(selected);
                Ok(count)
            }
            Err(err) => {
                self.last_error = Some(format!("panes: {err}"));
                Err(err)
            }
        }
    }

    /// Replace the detection history with an `/events` body (newest first).
    pub fn ingest_events(&mut self, body: &str) -> Result<usize, wire::WireError> {
        match wire::decode_events(body) {
            Ok(mut events) => {
                let selected = if self.view == View::Events {
                    self.selection_anchor()
                } else {
                    None
                };
                events.sort_by_key(|e| std::cmp::Reverse(e.detected_at_ms));
                events.truncate(MAX_EVENTS);
                let count = events.len();
                self.events = events.into();
                self.events_loaded_at_ms = Some(self.now_ms);
                self.last_error = None;
                self.reconcile_selection(selected);
                Ok(count)
            }
            Err(err) => {
                self.last_error = Some(format!("events: {err}"));
                Err(err)
            }
        }
    }

    /// Apply one `/stream/events` frame payload.
    pub fn ingest_stream_frame(&mut self, payload: &str) -> Result<(), wire::WireError> {
        let update = match wire::decode_stream_frame(payload) {
            Ok(update) => update,
            Err(err) => {
                self.last_error = Some(format!("stream: {err}"));
                return Err(err);
            }
        };
        let selected = match (&update, self.view) {
            (StreamUpdate::Detection(_), View::Events)
            | (
                StreamUpdate::PaneDiscovered { .. } | StreamUpdate::PaneDisappeared { .. },
                View::Panes,
            ) => self.selection_anchor(),
            _ => None,
        };
        self.last_frame_at_ms = Some(self.now_ms);
        match update {
            StreamUpdate::Ready => self.stream = StreamState::Live,
            StreamUpdate::Detection(detection) => self.push_detection(detection),
            StreamUpdate::PaneDiscovered {
                pane_id,
                domain,
                title,
            } => {
                if let Some(pane) = self.panes.iter_mut().find(|p| p.pane_id == pane_id) {
                    pane.title = Some(title);
                    pane.domain = domain;
                    pane.last_seen_at = self.now_ms;
                } else if self.panes.len() < MAX_PANES {
                    self.panes.push(Pane {
                        pane_id,
                        pane_uuid: None,
                        capture_uuid: None,
                        first_seen_at: None,
                        domain,
                        title: Some(title),
                        cwd: None,
                        last_seen_at: self.now_ms,
                    });
                    self.panes.sort_by_key(|p| p.pane_id);
                } else {
                    // Repeated discovery of an omitted pane is not a new
                    // stored row. Refresh the authoritative bounded counts.
                    self.refresh_requested = true;
                }
            }
            StreamUpdate::PaneDisappeared { pane_id } => {
                self.panes.retain(|p| p.pane_id != pane_id);
            }
            StreamUpdate::Gap { pane_id } => {
                if !self.gap_panes.contains(&pane_id) {
                    self.gap_panes.push(pane_id);
                }
            }
            StreamUpdate::Lag => self.lag_frames = self.lag_frames.saturating_add(1),
            StreamUpdate::Other => {}
        }
        self.reconcile_selection(selected);
        Ok(())
    }

    /// Host-side stream lifecycle (open, error, reconnect).
    pub fn set_stream_state(&mut self, state: StreamState) {
        self.stream = state;
    }

    /// The host shows a fetch failure (network, HTTP status) it could not decode.
    pub fn report_error(&mut self, message: &str) {
        self.last_error = Some(message.chars().take(200).collect());
    }

    /// True once after the operator pressed `r`; the host then refetches.
    pub fn take_refresh_request(&mut self) -> bool {
        std::mem::take(&mut self.refresh_requested)
    }

    #[must_use]
    pub fn active_view(&self) -> View {
        self.view
    }

    #[must_use]
    pub fn panes(&self) -> &[Pane] {
        &self.panes
    }

    #[must_use]
    pub fn events(&self) -> &VecDeque<Detection> {
        &self.events
    }

    #[must_use]
    pub fn selected(&self) -> Option<usize> {
        match self.selection {
            Selection::Row(index) => Some(index),
            Selection::Pending | Selection::Removed => None,
        }
    }

    /// The pane selected by an actual row, never by a stale display offset.
    #[must_use]
    pub fn selected_pane_id(&self) -> Option<u64> {
        let index = self.selected()?;
        match self.view {
            View::Panes => self.panes.get(index).map(|pane| pane.pane_id),
            View::Events => self.events.get(index).map(|event| event.pane_id),
        }
    }

    /// Capture identity of the selected row, if it still names a listed pane.
    ///
    /// Events without a recorded identity, or from a replaced pane, cannot
    /// borrow the current inventory's identity just because its numeric ID
    /// matches. This is a capture binding for the server to verify, not native
    /// mux authority or permission to read raw terminal state.
    #[must_use]
    pub fn selected_pane_uuid(&self) -> Option<&str> {
        let index = self.selected()?;
        match self.view {
            View::Panes => self.panes.get(index).and_then(pane_capture_uuid),
            View::Events => {
                let event = self.events.get(index)?;
                let uuid = event.pane_uuid.as_deref().filter(|uuid| !uuid.is_empty())?;
                let pane = self
                    .panes
                    .iter()
                    .find(|pane| pane.pane_id == event.pane_id)?;
                (pane_capture_uuid(pane) == Some(uuid)).then_some(uuid)
            }
        }
    }

    /// The original event capture, even after a pane closes or its ID is reused.
    #[must_use]
    pub fn selected_detection_capture(&self) -> Option<(&str, u64, &str)> {
        if self.view != View::Events {
            return None;
        }
        let row = self.events.get(self.selected()?)?;
        let id = row.id.filter(|id| *id > 0)?;
        let cursor = row.event_cursor.as_deref()?;
        let (epoch, decimal) = cursor.strip_prefix("event-v1:")?.split_once(":all:")?;
        let uuid = row.pane_uuid.as_deref()?;
        let hex_identity = |value: &str| {
            value.len() == 32
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        (hex_identity(epoch) && hex_identity(uuid) && decimal == id.to_string()).then_some((
            cursor,
            row.pane_id,
            uuid,
        ))
    }

    fn selection_anchor(&self) -> Option<SelectionAnchor> {
        let index = self.selected()?;
        match self.view {
            View::Panes => self.panes.get(index).map(|pane| SelectionAnchor::Pane {
                id: pane.pane_id,
                uuid: pane.pane_uuid.clone(),
                first_seen_at: pane.first_seen_at,
            }),
            View::Events => self.events.get(index).map(|event| match event.id {
                Some(id) => SelectionAnchor::PersistedDetection {
                    id,
                    event_cursor: event.event_cursor.clone(),
                    pane_id: event.pane_id,
                    pane_uuid: event.pane_uuid.clone(),
                },
                None => SelectionAnchor::UnstoredDetection(event.clone()),
            }),
        }
    }

    fn push_detection(&mut self, detection: Detection) {
        // A reconnect replays persisted events the history already holds.
        if detection.id.is_some() && self.events.iter().any(|e| e.id == detection.id) {
            return;
        }
        self.events.push_front(detection);
        self.events.truncate(MAX_EVENTS);
    }

    fn rows_in_view(&self) -> usize {
        match self.view {
            View::Panes => self.panes.len(),
            View::Events => self.events.len(),
        }
    }

    fn reconcile_selection(&mut self, anchor: Option<SelectionAnchor>) {
        let selected = match anchor {
            Some(SelectionAnchor::Pane {
                id,
                uuid,
                first_seen_at,
            }) => self.panes.iter().position(|pane| {
                pane.pane_id == id && pane.pane_uuid == uuid && pane.first_seen_at == first_seen_at
            }),
            Some(SelectionAnchor::PersistedDetection {
                id,
                event_cursor,
                pane_id,
                pane_uuid,
            }) => self.events.iter().position(|event| {
                event.id == Some(id)
                    && event.event_cursor == event_cursor
                    && event.pane_id == pane_id
                    && event.pane_uuid == pane_uuid
            }),
            Some(SelectionAnchor::UnstoredDetection(selected)) => {
                self.events.iter().position(|event| event == &selected)
            }
            None => {
                if self.selection == Selection::Pending && self.rows_in_view() > 0 {
                    self.selection = Selection::Row(0);
                }
                return;
            }
        };
        self.selection = selected.map_or(Selection::Removed, Selection::Row);
    }

    fn select_row(&mut self, index: usize) {
        let rows = self.rows_in_view();
        self.selection = if rows == 0 {
            Selection::Pending
        } else {
            Selection::Row(index.min(rows - 1))
        };
    }

    fn change_view(&mut self, view: View) {
        self.view = view;
        self.select_row(0);
    }

    fn move_selection(&mut self, forward: bool) {
        let index = match self.selected() {
            Some(index) if forward => index.saturating_add(1),
            Some(index) => index.saturating_sub(1),
            None => 0,
        };
        self.select_row(index);
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.change_view(match self.view {
                    View::Panes => View::Events,
                    View::Events => View::Panes,
                });
            }
            KeyCode::Char('1') => self.change_view(View::Panes),
            KeyCode::Char('2') => self.change_view(View::Events),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(true),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(false),
            KeyCode::Home | KeyCode::Char('g') => self.select_row(0),
            KeyCode::End | KeyCode::Char('G') => {
                self.select_row(self.rows_in_view().saturating_sub(1));
            }
            KeyCode::Char('r') => self.refresh_requested = true,
            _ => {}
        }
    }

    fn age_label(&self, at_ms: Option<i64>) -> String {
        match at_ms {
            None => "never".to_string(),
            Some(at) => {
                let age = (self.now_ms - at).max(0) / 1000;
                if age < 60 {
                    format!("{age}s ago")
                } else if age < 3600 {
                    format!("{}m ago", age / 60)
                } else {
                    format!("{}h ago", age / 3600)
                }
            }
        }
    }

    fn is_stale(&self, at_ms: Option<i64>) -> bool {
        at_ms.is_none_or(|at| self.now_ms - at > STALE_AFTER_MS)
    }

    fn status_text(&self) -> (String, PackedRgba) {
        let (label, color) = match self.stream {
            StreamState::Live => ("live", GREEN),
            StreamState::Connecting => ("connecting", YELLOW),
            StreamState::Disconnected => ("offline", RED),
        };
        let mut text = format!(
            "{label} · {} panes · {} events · data {}",
            self.panes.len(),
            self.events.len(),
            self.age_label(self.panes_loaded_at_ms.max(self.last_frame_at_ms))
        );
        if self.lag_frames > 0 {
            text.push_str(&format!(" · {} lag", self.lag_frames));
        }
        let stale = self.stream != StreamState::Live && self.is_stale(self.panes_loaded_at_ms);
        (text, if stale { YELLOW } else { color })
    }
}

const FG: PackedRgba = PackedRgba::rgb(0xCC, 0xCC, 0xCC);
const DIM: PackedRgba = PackedRgba::rgb(0x80, 0x80, 0x80);
const BAR_BG: PackedRgba = PackedRgba::rgb(0x20, 0x24, 0x2C);
const SELECTED_FG: PackedRgba = PackedRgba::rgb(0x0A, 0x0A, 0x0A);
const ACCENT: PackedRgba = PackedRgba::rgb(0x5F, 0xAF, 0xFF);
const GREEN: PackedRgba = PackedRgba::rgb(0x5F, 0xD7, 0x87);
const YELLOW: PackedRgba = PackedRgba::rgb(0xFF, 0xD7, 0x5F);
const RED: PackedRgba = PackedRgba::rgb(0xFF, 0x5F, 0x5F);

#[derive(Clone, Copy)]
struct Style {
    fg: PackedRgba,
    bg: Option<PackedRgba>,
    flags: StyleFlags,
}

impl Style {
    const fn fg(fg: PackedRgba) -> Self {
        Self {
            fg,
            bg: None,
            flags: StyleFlags::empty(),
        }
    }

    const fn bg(mut self, bg: PackedRgba) -> Self {
        self.bg = Some(bg);
        self
    }

    fn bold(mut self) -> Self {
        self.flags |= StyleFlags::BOLD;
        self
    }

    /// Highlight with explicit colors. `StyleFlags::REVERSE` is not used:
    /// with no explicit background the web renderer swaps in a transparent
    /// one, so reversed text vanishes.
    const fn selected(self) -> Self {
        Self {
            fg: SELECTED_FG,
            bg: Some(self.fg),
            flags: self.flags,
        }
    }
}

/// Write `text` at (col, row), clipped to `max_cols` and the frame.
fn put(frame: &mut Frame, col: u16, row: u16, text: &str, max_cols: u16, style: Style) {
    let buffer = &mut frame.buffer;
    if row >= buffer.height() {
        return;
    }
    let end = col.saturating_add(max_cols).min(buffer.width());
    for (x, ch) in (col..end).zip(text.chars()) {
        let mut cell = Cell::from_char(ch)
            .with_fg(style.fg)
            .with_attrs(CellAttrs::new(style.flags, 0));
        if let Some(bg) = style.bg {
            cell = cell.with_bg(bg);
        }
        buffer.set(x, row, cell);
    }
}

/// Paint a full-width bar background on `row`.
fn fill_row(frame: &mut Frame, row: u16, bg: PackedRgba) {
    let width = frame.buffer.width();
    let blank = " ".repeat(usize::from(width));
    put(frame, 0, row, &blank, width, Style::fg(FG).bg(bg));
}

fn severity_color(severity: &str) -> PackedRgba {
    match severity {
        "critical" => RED,
        "warning" => YELLOW,
        _ => FG,
    }
}

fn format_clock(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let day_secs = secs.rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        day_secs / 3600,
        (day_secs / 60) % 60,
        day_secs % 60
    )
}

impl FleetModel {
    fn render_header(&self, frame: &mut Frame) {
        let width = frame.buffer.width();
        fill_row(frame, 0, BAR_BG);
        let title = " FrankenTerm · fleet viewer (read-only) ";
        put(
            frame,
            0,
            0,
            title,
            width,
            Style::fg(ACCENT).bg(BAR_BG).bold(),
        );
        let (status, color) = self.status_text();
        let status_cols = status.chars().count() as u16 + 1;
        if width > status_cols + title.chars().count() as u16 {
            put(
                frame,
                width - status_cols,
                0,
                &status,
                status_cols,
                Style::fg(color).bg(BAR_BG),
            );
        }

        let mut col = 1;
        for (label, view) in [(" 1 Panes ", View::Panes), (" 2 Events ", View::Events)] {
            let style = if view == self.view {
                Style::fg(FG).bold().selected()
            } else {
                Style::fg(DIM)
            };
            put(frame, col, 1, label, width.saturating_sub(col), style);
            col += label.chars().count() as u16 + 1;
        }
    }

    fn render_footer(&self, frame: &mut Frame) {
        let width = frame.buffer.width();
        let row = frame.buffer.height().saturating_sub(1);
        fill_row(frame, row, BAR_BG);
        if let Some(error) = &self.last_error {
            put(
                frame,
                1,
                row,
                error,
                width.saturating_sub(2),
                Style::fg(RED).bg(BAR_BG),
            );
        } else {
            let hint = if self.selection == Selection::Removed {
                "Selected row disappeared. Choose a row before inspecting a pane."
            } else {
                "1/2 switch view · j/k move · g/G top/bottom · r refresh"
            };
            put(
                frame,
                1,
                row,
                hint,
                width.saturating_sub(2),
                Style::fg(DIM).bg(BAR_BG),
            );
        }
    }

    fn render_panes(&self, frame: &mut Frame, top: u16, rows: u16) {
        let width = frame.buffer.width();
        put(
            frame,
            1,
            top,
            "PANE  TITLE                          DOMAIN        LAST SEEN  CWD",
            width.saturating_sub(1),
            Style::fg(DIM).bold(),
        );
        if self.panes.is_empty() {
            let message = if self.panes_truncated > 0 {
                "Recorded panes exceed the inventory limits. Search captured history."
            } else if self.panes_loaded_at_ms.is_some() {
                "No panes recorded. Start `ft watch` so captured panes appear here."
            } else {
                "Loading panes..."
            };
            put(
                frame,
                1,
                top + 2,
                message,
                width.saturating_sub(2),
                Style::fg(DIM),
            );
            if self.panes_truncated == 0 {
                return;
            }
        }
        let visible =
            usize::from(rows.saturating_sub(if self.panes_truncated > 0 { 2 } else { 1 }));
        let first = self
            .selected()
            .unwrap_or(0)
            .saturating_sub(visible.saturating_sub(1));
        for (i, pane) in self.panes.iter().enumerate().skip(first).take(visible) {
            let row = top + 1 + (i - first) as u16;
            let gap = if self.gap_panes.contains(&pane.pane_id) {
                "!"
            } else {
                " "
            };
            let line = format!(
                "{gap}{:<4}  {:<29}  {:<12}  {:>9}  {}",
                pane.pane_id,
                truncate(pane.title.as_deref().unwrap_or("-"), 29),
                truncate(&pane.domain, 12),
                self.age_label(Some(pane.last_seen_at)),
                pane.cwd
                    .as_deref()
                    .map_or_else(|| "-".to_string(), display_cwd),
            );
            let style = if self.selected() == Some(i) {
                Style::fg(FG).selected()
            } else {
                Style::fg(FG)
            };
            put(frame, 0, row, &line, width, style);
        }
        if self.panes_truncated > 0 {
            let note = format!("Last inventory omitted {} panes", self.panes_truncated);
            put(
                frame,
                1,
                top + rows.saturating_sub(1),
                &note,
                width.saturating_sub(2),
                Style::fg(YELLOW),
            );
        }
    }

    fn render_events(&self, frame: &mut Frame, top: u16, rows: u16) {
        let width = frame.buffer.width();
        put(
            frame,
            1,
            top,
            "TIME      SEVERITY  PANE  RULE",
            width.saturating_sub(1),
            Style::fg(DIM).bold(),
        );
        if self.events.is_empty() {
            let message = if self.events_loaded_at_ms.is_some() {
                "No detections yet."
            } else {
                "Loading detections..."
            };
            put(
                frame,
                1,
                top + 2,
                message,
                width.saturating_sub(2),
                Style::fg(DIM),
            );
            return;
        }
        let visible = usize::from(rows.saturating_sub(1));
        let first = self
            .selected()
            .unwrap_or(0)
            .saturating_sub(visible.saturating_sub(1));
        for (i, event) in self.events.iter().enumerate().skip(first).take(visible) {
            let row = top + 1 + (i - first) as u16;
            let line = format!(
                " {}  {:<8}  {:<4}  {}",
                format_clock(event.detected_at_ms),
                truncate(&event.severity, 8),
                event.pane_id,
                event.rule_id,
            );
            let mut style = Style::fg(severity_color(&event.severity));
            if self.selected() == Some(i) {
                style = style.selected();
            }
            put(frame, 0, row, &line, width, style);
        }
    }
}

/// The mux reports a pane's working directory as a `file://host/path` URL;
/// show the path. Percent-escapes are decoded only when they form valid UTF-8.
fn display_cwd(cwd: &str) -> String {
    let Some(rest) = cwd.strip_prefix("file://") else {
        return cwd.to_string();
    };
    let path = rest.find('/').map_or(rest, |slash| &rest[slash..]);
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(byte) = escape {
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| path.to_string())
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

impl Model for FleetModel {
    type Message = FleetMsg;

    fn update(&mut self, msg: FleetMsg) -> Cmd<FleetMsg> {
        let FleetMsg::Input(event) = msg;
        if let Event::Key(key) = event {
            self.handle_key(key);
        }
        Cmd::none()
    }

    fn view(&self, frame: &mut Frame) {
        let height = frame.buffer.height();
        if height < 4 || frame.buffer.width() < 20 {
            put(
                frame,
                0,
                0,
                "window too small",
                frame.buffer.width(),
                Style::fg(FG),
            );
            return;
        }
        self.render_header(frame);
        let top = 2;
        let rows = height - 3;
        match self.view {
            View::Panes => self.render_panes(frame, top, rows),
            View::Events => self.render_events(frame, top, rows),
        }
        self.render_footer(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ftui_core::event::Modifiers;
    use ftui_render::grapheme_pool::GraphemePool;

    const PANES: &str = r#"{"ok":true,"version":"x","data":{"total":2,"panes":[
        {"pane_id":7,"domain":"local","title":"codex worker","cwd":"/repo","first_seen_at":1000,"last_seen_at":9000},
        {"pane_id":2,"domain":"SSH:gpu","title":"claude","first_seen_at":1000,"last_seen_at":8000}]}}"#;
    const EVENTS: &str = r#"{"ok":true,"version":"x","data":{"total":1,"events":[
        {"id":5,"pane_id":7,"rule_id":"codex.usage.reached","event_type":"usage","severity":"warning","confidence":0.9,"detected_at":9500}]}}"#;

    fn key(code: KeyCode) -> FleetMsg {
        FleetMsg::Input(Event::Key(KeyEvent {
            code,
            modifiers: Modifiers::empty(),
            kind: KeyEventKind::Press,
        }))
    }

    fn render(model: &FleetModel, width: u16, height: u16) -> Vec<String> {
        let mut pool = GraphemePool::new();
        let mut frame = Frame::new(width, height, &mut pool);
        model.view(&mut frame);
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| {
                        frame
                            .buffer
                            .get(x, y)
                            .and_then(|cell| cell.content.as_char())
                            .unwrap_or(' ')
                    })
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn panes_render_sorted_with_title_domain_and_age() {
        let mut model = FleetModel::new();
        model.set_now_ms(10_000);
        assert_eq!(model.ingest_panes(PANES), Ok(2));
        let screen = render(&model, 100, 10);
        assert!(screen[0].contains("fleet viewer (read-only)"), "{screen:?}");
        let pane2 = screen
            .iter()
            .position(|l| l.contains("claude"))
            .expect("pane 2 row");
        let pane7 = screen
            .iter()
            .position(|l| l.contains("codex worker"))
            .expect("pane 7 row");
        assert!(pane2 < pane7, "panes sort by id: {screen:?}");
        assert!(screen[pane7].contains("1s ago") && screen[pane7].contains("/repo"));
        assert!(screen[pane2].contains("SSH:gpu"));
    }

    #[test]
    fn partial_inventory_stays_visible_above_the_footer() {
        let mut model = FleetModel::new();
        let body = r#"{"ok":true,"data":{"total":5000,"returned":1,"omitted":4999,"truncated":true,
            "panes":[{"pane_id":7,"domain":"local","title":"recent worker","last_seen_at":9}]}}"#;
        model.ingest_panes(body).expect("bounded inventory");
        let screen = render(&model, 100, 8);
        assert!(screen[3].contains("recent worker"), "{screen:?}");
        assert!(
            screen[6].contains("Last inventory omitted 4999 panes"),
            "{screen:?}"
        );
        assert!(!screen[7].contains("inventory omitted"));
        for (w, h) in [(1, 1), (19, 3), (20, 4), (100, 5)] {
            let _ = render(&model, w, h);
        }
    }

    #[test]
    fn omitted_records_are_never_presented_as_an_empty_fleet() {
        let mut model = FleetModel::new();
        model
            .ingest_panes(
                r#"{"ok":true,"data":{"total":8,"returned":0,"omitted":8,"truncated":true,"panes":[]}}"#,
            )
            .unwrap();
        let screen = render(&model, 100, 8);
        assert!(screen[4].contains("Recorded panes exceed the inventory limits"));
        assert!(screen[6].contains("Last inventory omitted 8 panes"));
        assert!(!screen.iter().any(|row| row.contains("No panes recorded")));
        assert_eq!(model.selected_pane_id(), None);
    }

    #[test]
    fn invalid_inventory_preserves_data_and_partial_refresh_clears_missing_selection() {
        let mut model = FleetModel::new();
        model.ingest_panes(&panes_body(&[7, 8])).unwrap();
        model.update(key(KeyCode::End));
        assert!(
            model
                .ingest_panes(r#"{"ok":true,"data":{"total":2,"returned":0,"omitted":0,"truncated":false,"panes":[]}}"#)
                .is_err()
        );
        assert_eq!(model.panes().len(), 2);
        assert_eq!(model.selected_pane_id(), Some(8));
        model
            .ingest_panes(
                r#"{"ok":true,"data":{"total":2,"returned":1,"omitted":1,"truncated":true,
                    "panes":[{"pane_id":7,"domain":"local","last_seen_at":1}]}}"#,
            )
            .unwrap();
        assert_eq!(model.selected_pane_id(), None);
        assert_eq!(model.panes_truncated, 1);
    }

    #[test]
    fn local_limits_add_to_server_omissions_without_counting_replayed_discoveries() {
        let mut model = FleetModel::new();
        let ids: Vec<u64> = (0..MAX_PANES as u64 + 3).collect();
        let mut inventory: serde_json::Value = serde_json::from_str(&panes_body(&ids)).unwrap();
        inventory["data"]["total"] = serde_json::json!(ids.len() + 7);
        inventory["data"]["omitted"] = serde_json::json!(7);
        inventory["data"]["truncated"] = serde_json::json!(true);
        assert_eq!(model.ingest_panes(&inventory.to_string()), Ok(MAX_PANES));
        assert_eq!(model.panes_truncated, 10);
        let discovery = serde_json::json!({"schema": "ft.stream.v1", "kind": "event",
            "data": {"event": {"type": "pane_discovered", "pane_id": MAX_PANES + 1,
                "domain": "local", "title": "omitted worker"}}})
        .to_string();
        for _ in 0..2 {
            model.ingest_stream_frame(&discovery).unwrap();
            assert!(model.take_refresh_request());
            assert!(!model.take_refresh_request());
            assert_eq!(model.panes_truncated, 10);
        }
    }

    #[test]
    fn events_view_shows_history_then_live_detections_without_replay_duplicates() {
        let mut model = FleetModel::new();
        model.set_now_ms(10_000);
        assert_eq!(model.ingest_events(EVENTS), Ok(1));
        let live = r#"{"schema":"ft.stream.v1","stream":"events","kind":"event","seq":2,"ts_ms":9900,
            "data":{"event":{"type":"pattern_detected","pane_id":2,"event_id":6,
            "detection":{"rule_id":"claude_code.approval_needed","agent_type":"claude_code","event_type":"prompt","severity":"critical","confidence":1.0,"extracted":{},"matched_text":"x"}}}}"#;
        model.ingest_stream_frame(live).expect("live frame");
        // A reconnect replays event 5, which the history already holds.
        let replay = r#"{"schema":"ft.stream.v1","stream":"events","kind":"event","seq":3,"ts_ms":9500,
            "data":{"replayed":true,"event":{"type":"pattern_detected","pane_id":7,"event_id":5,
            "detection":{"rule_id":"codex.usage.reached","agent_type":"codex","event_type":"usage","severity":"warning","confidence":0.9,"extracted":{},"matched_text":"x"}}}}"#;
        model.ingest_stream_frame(replay).expect("replayed frame");
        assert_eq!(model.events().len(), 2);
        model.update(key(KeyCode::Tab));
        assert_eq!(model.active_view(), View::Events);
        let screen = render(&model, 100, 10);
        let newest = screen
            .iter()
            .position(|l| l.contains("claude_code.approval_needed"))
            .expect("live detection row");
        let older = screen
            .iter()
            .position(|l| l.contains("codex.usage.reached"))
            .expect("history row");
        assert!(newest < older, "{screen:?}");
    }

    #[test]
    fn stream_state_and_errors_reach_the_screen() {
        let mut model = FleetModel::new();
        model.set_now_ms(1_000);
        assert!(render(&model, 100, 8)[0].contains("offline"));
        let ready = r#"{"schema":"ft.stream.v1","stream":"events","kind":"ready","seq":1,"ts_ms":1,"data":{}}"#;
        model.ingest_stream_frame(ready).expect("ready");
        assert!(render(&model, 100, 8)[0].contains("live"));
        assert!(
            model
                .ingest_panes(
                    r#"{"ok":false,"error":"down","error_code":"storage_error","version":"x"}"#
                )
                .is_err()
        );
        let screen = render(&model, 100, 8);
        assert!(
            screen[7].contains("panes: storage_error: down"),
            "{screen:?}"
        );
    }

    #[test]
    fn navigation_is_bounded_and_refresh_is_one_shot() {
        let mut model = FleetModel::new();
        model.ingest_panes(PANES).expect("panes");
        model.update(key(KeyCode::Char('j')));
        model.update(key(KeyCode::Char('j')));
        assert_eq!(model.selected(), Some(1), "selection stops at the last row");
        model.update(key(KeyCode::Char('g')));
        assert_eq!(model.selected(), Some(0));
        model.update(key(KeyCode::Char('r')));
        assert!(model.take_refresh_request());
        assert!(!model.take_refresh_request());
        let gone = r#"{"schema":"ft.stream.v1","stream":"events","kind":"event","seq":1,"ts_ms":1,"data":{"event":{"type":"pane_disappeared","pane_id":7}}}"#;
        model.update(key(KeyCode::Char('G')));
        model.ingest_stream_frame(gone).expect("disappeared");
        assert_eq!(model.panes().len(), 1);
        assert_eq!(
            model.selected(),
            None,
            "a vanished pane cannot select its neighbor"
        );
        assert_eq!(model.selected_pane_id(), None);
        assert!(render(&model, 100, 8)[7].contains("Selected row disappeared"));
        model.update(key(KeyCode::Char('j')));
        assert_eq!(model.selected_pane_id(), Some(2));
    }

    fn panes_body(ids: &[u64]) -> String {
        serde_json::json!({"ok": true, "data": {"panes": ids.iter().map(|id| {
            serde_json::json!({"pane_id": id, "domain": "local", "last_seen_at": 1})
        }).collect::<Vec<_>>()}})
        .to_string()
    }

    fn detection_frame(id: i64, pane: u64, time: i64) -> String {
        serde_json::json!({"schema": "ft.stream.v1", "kind": "event", "ts_ms": time,
            "data": {"event": {"type": "pattern_detected", "pane_id": pane, "event_id": id,
                "detection": {"rule_id": "test.rule", "severity": "warning"}}}})
        .to_string()
    }

    #[test]
    fn pane_selection_follows_identity_across_refresh_and_live_reordering() {
        let mut model = FleetModel::new();
        model.ingest_panes(&panes_body(&[20, 30])).unwrap();
        model.update(key(KeyCode::Down));
        assert_eq!(model.selected_pane_id(), Some(30));
        model.ingest_panes(&panes_body(&[30, 10, 20])).unwrap();
        assert_eq!(model.selected(), Some(2));
        assert_eq!(model.selected_pane_id(), Some(30));
        model
            .ingest_stream_frame(
                r#"{"schema":"ft.stream.v1","kind":"event","data":{"event":{"type":"pane_discovered","pane_id":5,"domain":"local","title":"new"}}}"#,
            )
            .unwrap();
        assert_eq!(model.selected(), Some(3));
        assert_eq!(model.selected_pane_id(), Some(30));
        model
            .ingest_stream_frame(
                r#"{"schema":"ft.stream.v1","kind":"event","data":{"event":{"type":"pane_disappeared","pane_id":20}}}"#,
            )
            .unwrap();
        assert_eq!(model.selected(), Some(2));
        assert_eq!(model.selected_pane_id(), Some(30));
    }

    #[test]
    fn removed_selection_never_reappears_without_operator_navigation() {
        let mut model = FleetModel::new();
        model.ingest_panes(&panes_body(&[20, 30])).unwrap();
        model.ingest_panes(&panes_body(&[30])).unwrap();
        assert_eq!(model.selected_pane_id(), None);
        // Even the same numeric id returning is not consent to inspect it.
        model.ingest_panes(&panes_body(&[20, 30, 40])).unwrap();
        model.ingest_events(EVENTS).unwrap();
        model
            .ingest_stream_frame(r#"{"schema":"ft.stream.v1","kind":"ready"}"#)
            .unwrap();
        assert_eq!(model.selected_pane_id(), None);
        model.update(key(KeyCode::Char('r')));
        assert_eq!(
            model.selected_pane_id(),
            None,
            "refresh is not row navigation"
        );
        model.update(key(KeyCode::End));
        assert_eq!(model.selected_pane_id(), Some(40));
    }

    #[test]
    fn empty_initial_view_selects_first_data_but_empty_replacement_does_not() {
        let mut model = FleetModel::new();
        model.ingest_panes(&panes_body(&[])).unwrap();
        assert_eq!(model.selected(), None);
        model.ingest_panes(&panes_body(&[30])).unwrap();
        assert_eq!(model.selected_pane_id(), Some(30));
        model.ingest_panes(&panes_body(&[])).unwrap();
        model.ingest_panes(&panes_body(&[40])).unwrap();
        assert_eq!(model.selected(), None);
        model.update(key(KeyCode::Home));
        assert_eq!(model.selected_pane_id(), Some(40));
    }

    #[test]
    fn replaced_pane_registration_requires_explicit_reselection() {
        for field in ["pane_uuid", "first_seen_at"] {
            let mut model = FleetModel::new();
            let mut pane = serde_json::json!({"pane_id": 7, "pane_uuid": "registration-a",
                "first_seen_at": 10, "last_seen_at": 20, "domain": "local"});
            let initial = serde_json::json!({"ok": true, "data": {"panes": [&pane]}});
            model.ingest_panes(&initial.to_string()).unwrap();
            assert_eq!(model.selected_pane_id(), Some(7));
            assert_eq!(model.selected_pane_uuid(), Some("registration-a"));
            if field == "pane_uuid" {
                pane[field] = serde_json::json!("registration-b");
            } else {
                pane[field] = serde_json::json!(30);
            }
            let replacement = serde_json::json!({"ok": true, "data": {"panes": [&pane]}});
            model.ingest_panes(&replacement.to_string()).unwrap();
            assert_eq!(model.selected_pane_id(), None, "changed {field}");
            assert_eq!(model.selected_pane_uuid(), None, "changed {field}");
            model.update(key(KeyCode::Home));
            assert_eq!(model.selected_pane_id(), Some(7));
            assert_eq!(model.selected_pane_uuid(), pane["pane_uuid"].as_str());
        }
    }

    #[test]
    fn selected_event_requires_its_own_capture_identity() {
        for event_uuid in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("old-capture"),
        ] {
            let mut model = FleetModel::new();
            model
                .ingest_panes(
                    r#"{"ok":true,"data":{"panes":[{"pane_id":7,"pane_uuid":"current-capture","domain":"local","last_seen_at":10000}]}}"#,
                )
                .unwrap();
            assert_eq!(model.selected_pane_uuid(), Some("current-capture"));
            let history = serde_json::json!({"ok": true, "data": {"events": [{
                "id": 5, "pane_id": 7, "pane_uuid": event_uuid,
                "rule_id": "test.rule", "severity": "warning", "detected_at": 9500
            }]}});
            model.ingest_events(&history.to_string()).unwrap();
            model.update(key(KeyCode::Char('2')));
            assert_eq!(model.selected_pane_id(), Some(7));
            assert_eq!(
                model.selected_pane_uuid(),
                None,
                "a numeric pane match cannot replace the event's capture identity"
            );
        }
    }

    #[test]
    fn historical_detection_only_opens_its_persisted_capture() {
        let mut model = FleetModel::new();
        let uuid = "b".repeat(32);
        let token = format!("event-v1:{}:all:9007199254740995", "a".repeat(32));
        let mut history = serde_json::json!({"ok": true, "data": {"events": [{
            "id": 9_007_199_254_740_995_i64, "pane_id": u64::MAX, "pane_uuid": uuid,
            "event_cursor": token, "rule_id":"build.done", "severity":"info", "detected_at": 100
        }]}});
        model.ingest_events(&history.to_string()).unwrap();
        assert_eq!(model.selected_detection_capture(), None);
        model.update(key(KeyCode::Char('2')));
        assert_eq!(model.selected_pane_uuid(), None);
        assert_eq!(
            model.selected_detection_capture(),
            Some((token.as_str(), u64::MAX, uuid.as_str()))
        );
        history["data"]["events"][0]["event_cursor"] =
            format!("event-v1:{}:all:9007199254740995", "c".repeat(32)).into();
        model.ingest_events(&history.to_string()).unwrap();
        assert_eq!(
            model.selected(),
            None,
            "new database reused the numeric event ID"
        );
        let mismatch = format!("event-v1:{}:all:1", "a".repeat(32));
        for invalid in ["", "event-v1:bad:all:9007199254740995", mismatch.as_str()] {
            history["data"]["events"][0]["event_cursor"] = invalid.into();
            model.ingest_events(&history.to_string()).unwrap();
            model.update(key(KeyCode::Home));
            assert_eq!(model.selected_detection_capture(), None);
        }
    }

    #[test]
    fn selected_remote_detection_uses_its_capture_binding_from_history_and_stream() {
        let pane_id = 4_611_686_018_427_387_911_u64;
        let capture_uuid = "a".repeat(32);
        let registration = format!("distributed:build:7:{}", "b".repeat(32));
        let event_cursor = format!("event-v1:{}:all:5", "d".repeat(32));
        for live in [false, true] {
            let mut model = FleetModel::new();
            let mut inventory = serde_json::json!({"ok": true, "data": {"panes": [{
                "pane_id": pane_id, "pane_uuid": registration, "capture_uuid": capture_uuid,
                "domain": "distributed:build", "first_seen_at": 100, "last_seen_at": 10000
            }]}});
            model.ingest_panes(&inventory.to_string()).unwrap();
            assert_eq!(model.selected_pane_id(), Some(pane_id));
            assert_eq!(model.selected_pane_uuid(), Some(capture_uuid.as_str()));
            if live {
                let frame = serde_json::json!({"schema": "ft.stream.v1", "kind": "event",
                    "ts_ms": 10000, "data": {"delivery": "durable", "detected_at": 9500,
                        "event_cursor": event_cursor, "event": {
                            "type": "pattern_detected", "event_id": 5, "pane_id": pane_id,
                            "pane_uuid": capture_uuid,
                            "detection": {"rule_id": "test.rule", "severity": "warning"}
                        }}});
                model.ingest_stream_frame(&frame.to_string()).unwrap();
            } else {
                let history = serde_json::json!({"ok": true, "data": {"events": [{
                    "id": 5, "pane_id": pane_id, "pane_uuid": capture_uuid,
                    "event_cursor": event_cursor, "rule_id": "test.rule",
                    "severity": "warning", "detected_at": 9500
                }]}});
                model.ingest_events(&history.to_string()).unwrap();
            }
            model.update(key(KeyCode::Char('2')));
            assert_eq!(model.selected_pane_id(), Some(pane_id));
            assert_eq!(model.selected_pane_uuid(), Some(capture_uuid.as_str()));
            assert_eq!(
                model.selected_detection_capture(),
                Some((event_cursor.as_str(), pane_id, capture_uuid.as_str()))
            );

            let replacement = "c".repeat(32);
            for binding in [Some(replacement.as_str()), Some(""), None] {
                inventory["data"]["panes"][0]["capture_uuid"] = serde_json::json!(binding);
                model.ingest_panes(&inventory.to_string()).unwrap();
                assert_eq!(model.selected_pane_id(), Some(pane_id));
                assert_eq!(
                    model.selected_pane_uuid(),
                    None,
                    "live={live}: a replaced or missing binding must not retarget the detection"
                );
            }
            inventory["data"]["panes"] = serde_json::json!([]);
            model.ingest_panes(&inventory.to_string()).unwrap();
            assert_eq!(model.selected_pane_uuid(), None);
            assert_eq!(
                model.selected_detection_capture(),
                Some((event_cursor.as_str(), pane_id, capture_uuid.as_str())),
                "the original historical capture remains available independently of current inventory"
            );
        }
    }

    #[test]
    fn selected_detection_never_translates_registration_into_another_capture() {
        let registration = "a".repeat(32);
        let capture_uuid = "b".repeat(32);
        for binding in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!("invalid"),
            serde_json::json!(capture_uuid),
        ] {
            let mut model = FleetModel::new();
            let inventory = serde_json::json!({"ok": true, "data": {"panes": [{
                "pane_id": 7, "pane_uuid": registration, "capture_uuid": binding,
                "domain": "local", "last_seen_at": 10000
            }]}});
            model.ingest_panes(&inventory.to_string()).unwrap();
            let history = serde_json::json!({"ok": true, "data": {"events": [{
                "id": 5, "pane_id": 7, "pane_uuid": registration,
                "rule_id": "test.rule", "severity": "warning", "detected_at": 9500
            }]}});
            model.ingest_events(&history.to_string()).unwrap();
            model.update(key(KeyCode::Char('2')));
            assert_eq!(
                model.selected_pane_uuid(),
                binding.is_null().then_some(registration.as_str()),
                "only an absent explicit capture binding may use the local pane identity"
            );
        }
    }

    #[test]
    fn selected_live_event_uuid_is_fenced_by_current_inventory() {
        let mut model = FleetModel::new();
        let inventory = r#"{"ok":true,"data":{"panes":[{"pane_id":7,"pane_uuid":"capture-a","domain":"local","last_seen_at":10000}]}}"#;
        model.ingest_panes(inventory).unwrap();
        model
            .ingest_stream_frame(
                r#"{"schema":"ft.stream.v1","kind":"event","ts_ms":9500,"data":{"event":{"type":"pattern_detected","pane_id":7,"pane_uuid":"capture-a","event_id":5,"detection":{"rule_id":"test.rule","severity":"warning"}}}}"#,
            )
            .unwrap();
        model.update(key(KeyCode::Char('2')));
        assert_eq!(model.selected_pane_uuid(), Some("capture-a"));
        model
            .ingest_panes(&inventory.replace("capture-a", "capture-b"))
            .unwrap();
        assert_eq!(model.selected_pane_id(), Some(7));
        assert_eq!(model.selected_pane_uuid(), None);
        model.ingest_panes(&panes_body(&[])).unwrap();
        assert_eq!(model.selected_pane_uuid(), None);
    }

    #[test]
    fn changed_event_capture_identity_requires_explicit_reselection() {
        let mut model = FleetModel::new();
        model
            .ingest_panes(
                r#"{"ok":true,"data":{"panes":[{"pane_id":7,"pane_uuid":"capture-b","domain":"local","last_seen_at":10000}]}}"#,
            )
            .unwrap();
        let history = r#"{"ok":true,"data":{"events":[{"id":5,"pane_id":7,"pane_uuid":"capture-a","rule_id":"test.rule","severity":"warning","detected_at":9500}]}}"#;
        model.ingest_events(history).unwrap();
        model.update(key(KeyCode::Char('2')));
        assert_eq!(model.selected_pane_id(), Some(7));
        assert_eq!(model.selected_pane_uuid(), None);
        model
            .ingest_events(&history.replace("capture-a", "capture-b"))
            .unwrap();
        assert_eq!(model.selected_pane_id(), None);
        assert_eq!(model.selected_pane_uuid(), None);
        model.update(key(KeyCode::Home));
        assert_eq!(model.selected_pane_id(), Some(7));
        assert_eq!(model.selected_pane_uuid(), Some("capture-b"));
    }

    #[test]
    fn detection_selection_survives_prepend_and_reordered_snapshot() {
        let mut model = FleetModel::new();
        model.ingest_events(EVENTS).unwrap();
        model.update(key(KeyCode::Char('2')));
        assert_eq!(model.selected_pane_id(), Some(7));
        model
            .ingest_stream_frame(&detection_frame(6, 2, 10_000))
            .unwrap();
        assert_eq!(model.selected(), Some(1));
        assert_eq!(model.selected_pane_id(), Some(7));
        // Stored timestamps may differ from replay envelope timestamps. The
        // persisted identity, not display content or position, owns selection.
        model
            .ingest_events(
                r#"{"ok":true,"data":{"events":[
                    {"id":5,"pane_id":7,"rule_id":"updated.rule","severity":"critical","detected_at":12000},
                    {"id":6,"pane_id":2,"rule_id":"test.rule","severity":"warning","detected_at":10000}]}}"#,
            )
            .unwrap();
        assert_eq!(model.selected(), Some(0));
        assert_eq!(model.selected_pane_id(), Some(7));
        model
            .ingest_stream_frame(&detection_frame(5, 7, 99_000))
            .unwrap();
        assert_eq!(
            model.selected_pane_id(),
            Some(7),
            "deduplicated replay is inert"
        );
        model.ingest_panes(&panes_body(&[])).unwrap();
        assert_eq!(
            model.selected_pane_id(),
            Some(7),
            "unrelated inventory is inert"
        );
    }

    #[test]
    fn detection_removal_and_eviction_clear_actionable_selection() {
        let mut model = FleetModel::new();
        model.ingest_events(EVENTS).unwrap();
        model.update(key(KeyCode::Char('2')));
        for id in 6..(6 + MAX_EVENTS as i64) {
            model
                .ingest_stream_frame(&detection_frame(id, 2, id))
                .unwrap();
        }
        assert_eq!(model.events().len(), MAX_EVENTS);
        assert_eq!(
            model.selected_pane_id(),
            None,
            "eviction cannot retarget inspection"
        );
        model.update(key(KeyCode::Home));
        assert_eq!(model.selected_pane_id(), Some(2));
        model.ingest_events(EVENTS).unwrap();
        assert_eq!(
            model.selected_pane_id(),
            None,
            "refresh cannot retarget inspection"
        );
        model.update(key(KeyCode::Up));
        assert_eq!(model.selected_pane_id(), Some(7));
        model
            .ingest_events(
                r#"{"ok":true,"data":{"events":[{"id":5,"pane_id":99,"rule_id":"test.rule","severity":"warning","detected_at":9500}]}}"#,
            )
            .unwrap();
        assert_eq!(
            model.selected_pane_id(),
            None,
            "event ids cannot change their pane target"
        );
    }

    #[test]
    fn event_history_is_bounded() {
        let mut model = FleetModel::new();
        for id in 0..(MAX_EVENTS as i64 + 25) {
            let frame = format!(
                r#"{{"schema":"ft.stream.v1","stream":"events","kind":"event","seq":1,"ts_ms":{id},"data":{{"event":{{"type":"pattern_detected","pane_id":1,"event_id":{id},"detection":{{"rule_id":"r","severity":"info"}}}}}}}}"#
            );
            model.ingest_stream_frame(&frame).expect("frame");
        }
        assert_eq!(model.events().len(), MAX_EVENTS);
        assert_eq!(model.events()[0].id, Some(MAX_EVENTS as i64 + 24));
    }

    #[test]
    fn highlights_use_explicit_opaque_colors() {
        // A REVERSE-flagged cell with no background rendered as an empty bar in
        // the web renderer; every highlighted cell must carry its own colors.
        let mut model = FleetModel::new();
        model.ingest_panes(PANES).expect("panes");
        let mut pool = GraphemePool::new();
        let mut frame = Frame::new(100, 10, &mut pool);
        model.view(&mut frame);
        let tab_row = 1;
        let selected_row = 3;
        for (row, col) in [(tab_row, 2), (selected_row, 1)] {
            let cell = frame.buffer.get(col, row).expect("cell");
            assert!(!cell.attrs.flags().contains(StyleFlags::REVERSE));
            assert_ne!(
                cell.bg.a(),
                0,
                "row {row} highlight needs an opaque background"
            );
            assert_ne!(
                cell.fg, cell.bg,
                "row {row} text must differ from its background"
            );
        }
    }

    #[test]
    fn cwd_urls_show_as_paths() {
        assert_eq!(display_cwd("file:///Users/j/work/"), "/Users/j/work/");
        assert_eq!(
            display_cwd("file://mac-studio/Users/j/my%20repo"),
            "/Users/j/my repo"
        );
        assert_eq!(display_cwd("/already/a/path"), "/already/a/path");
        // Escapes that do not decode to UTF-8 are left as they arrived.
        assert_eq!(display_cwd("file:///bad%FF%FE"), "/bad%FF%FE");
        assert_eq!(display_cwd("file:///trailing%2"), "/trailing%2");
    }

    #[test]
    fn tiny_frames_do_not_panic() {
        let mut model = FleetModel::new();
        model.ingest_panes(PANES).expect("panes");
        for (w, h) in [(1, 1), (19, 3), (20, 4), (300, 2)] {
            let _ = render(&model, w, h);
        }
    }
}
