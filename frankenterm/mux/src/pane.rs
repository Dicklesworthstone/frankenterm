use crate::domain::DomainId;
use crate::guardian_checkpoint::{
    LiveParserCaptureAuthority, LiveParserCheckpointAck, LiveParserPaneCaptureError,
};
use crate::guardian_output_journal::{GuardianOutputAppendReceipt, GuardianOutputSegmentIdentity};
use crate::renderable::*;
use crate::ExitBehavior;
use async_trait::async_trait;
use config::keyassignment::{KeyAssignment, ScrollbackEraseMode};
use downcast_rs::{impl_downcast, Downcast};
use frankenterm_dynamic::Value;
use frankenterm_term::color::ColorPalette;
use frankenterm_term::render::{MirrorLineMode, RenderRowRef};
use frankenterm_term::terminalstate::checkpoint::TerminalCheckpointLimits;
use frankenterm_term::{
    Clipboard, DownloadHandler, KeyCode, KeyModifiers, MouseEvent, Progress,
    RecoveryTerminalCheckpointV3, SemanticZone, StableRowIndex, TerminalConfiguration,
    TerminalSize,
};
use parking_lot::MappedMutexGuard;
use rangeset::RangeSet;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::TryFrom;
use std::ops::Range;
use std::sync::Arc;
use termwiz::hyperlink::Rule;
use termwiz::input::KeyboardEncoding;
use termwiz::surface::{Line, SequenceNo, SEQ_ZERO};
use url::Url;

static PANE_ID: ::std::sync::atomic::AtomicUsize = ::std::sync::atomic::AtomicUsize::new(0);
pub(crate) fn reserve_recovered_pane_ids(maximum: usize) -> anyhow::Result<()> {
    crate::reserve_recovered_ids(&PANE_ID, maximum, "pane")
}
pub type PaneId = usize;

/// Preconditions for restoring a shared pane to a saved size. Checked again
/// by the native worker that owns the terminal and PTY resize operation.
#[derive(Clone, Copy, Debug)]
pub struct ExpectedPaneGrid {
    pub rows: usize,
    pub cols: usize,
    pub tab_id: crate::tab::TabId,
    pub registration: [u8; 16],
    pub durable_id: [u8; 16],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridResizeAdmission {
    Enqueued,
    GridMismatch,
    Unavailable,
}

/// No snapshot was captured because a producer or model reader owns the source.
/// Callers may retry after yielding without blocking the main thread.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("pane user-variable snapshot source is busy")]
pub struct PaneUserVarsSnapshotBusy;

/// A bounded authoritative user-variable map at one state-publication cut.
/// Keep this guard until its response has been enqueued: later live alerts
/// wait for it, while earlier historical callbacks are free to await RPCs.
pub struct PaneUserVarsSnapshot {
    user_vars: HashMap<String, String>,
    predecessor: Option<crate::PaneStatePublication>,
    _completion: Option<promise::Promise<()>>,
}

impl PaneUserVarsSnapshot {
    /// The caller holds the same model/producer lock used when publishing
    /// alerts to `queue`. Admission precedes cloning and linking the fence.
    pub fn capture(
        user_vars: &HashMap<String, String>,
        max_entries: usize,
        max_text_bytes: usize,
        queue: &crate::PaneAlertDispatchQueue,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            user_vars.len() <= max_entries,
            "user-variable snapshot entry limit"
        );
        let text_bytes = user_vars.iter().try_fold(0usize, |bytes, (name, value)| {
            bytes.checked_add(name.len())?.checked_add(value.len())
        });
        anyhow::ensure!(
            text_bytes.is_some_and(|bytes| bytes <= max_text_bytes),
            "user-variable snapshot byte limit"
        );
        // A sparse source may retain a table sized for many former entries.
        // Build a fresh table so admission bounds the snapshot's allocation,
        // independently of that source allocation's historical high-water mark.
        let mut retained = HashMap::new();
        retained.try_reserve(user_vars.len())?;
        for (name, value) in user_vars {
            retained.insert(name.clone(), value.clone());
        }
        let (predecessor, completion) = queue.fence_state();
        Ok(Self {
            user_vars: retained,
            predecessor,
            _completion: Some(completion),
        })
    }

    pub async fn wait_ready(&mut self) {
        if let Some(predecessor) = self.predecessor.as_mut() {
            predecessor.await;
        }
        self.predecessor = None;
    }

    pub fn take_user_vars(&mut self) -> HashMap<String, String> {
        std::mem::take(&mut self.user_vars)
    }
}

/// Backend-owned state. Only the originating pane may interpret this capability.
pub type PaneSelectionAnchor = Box<dyn std::any::Any + Send + Sync>;
pub type PaneLayoutRead = Box<dyn std::any::Any + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneSelectionAnchorError {
    Busy,
    SourceChanged,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneSelectionAnchorStatus {
    Pending,
    Captured,
}

pub type PaneSelectionAnchorSnapshot = (
    SequenceNo,
    SequenceNo,
    RenderableDimensions,
    Option<[Option<frankenterm_term::screen::SelectionAnchorCoordinate>; 3]>,
);

/// Refusal before applying any action in the returned batch.
///
/// Readers may retry temporary saturation after releasing all model locks.
/// Other producers must return the error to their caller. Ownership stays with
/// the caller so backpressure cannot silently discard terminal input.
pub struct PaneActionAdmissionError {
    pub actions: Vec<termwiz::escape::Action>,
    pub reason: PaneActionAdmissionRefusal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneActionAdmissionRefusal {
    Unsupported,
    Capacity,
    SchedulerUnavailable,
    Retired,
    SizeOverflow,
    Allocation,
}

impl std::fmt::Debug for PaneActionAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaneActionAdmissionError")
            .field("reason", &self.reason)
            .field("action_count", &self.actions.len())
            .finish()
    }
}

impl std::fmt::Display for PaneActionAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pane action batch refused before mutation: {:?}",
            self.reason
        )
    }
}

impl std::error::Error for PaneActionAdmissionError {}

static LINE_READ_WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const MAX_LINE_READ_WORKERS: usize = 4;
type LineReadTask = Box<dyn FnOnce() + Send + 'static>;

#[derive(Clone)]
struct LineReadPool {
    sender: std::sync::mpsc::SyncSender<LineReadTask>,
}

impl LineReadPool {
    fn new() -> std::io::Result<Self> {
        Self::with_spawn(|run| {
            std::thread::Builder::new()
                .name("ft-cold-read".into())
                .spawn(run)
                .map(|_| ())
        })
    }

    fn with_spawn(
        mut spawn: impl FnMut(LineReadTask) -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        let (sender, receiver) =
            std::sync::mpsc::sync_channel::<LineReadTask>(MAX_LINE_READ_WORKERS);
        let receiver = Arc::new(parking_lot::Mutex::new(receiver));
        // Establish every receiver before admitting a capture. On partial
        // startup failure, dropping sender wakes and retires all started
        // workers; no task or source rows have entered the pool yet.
        for _ in 0..MAX_LINE_READ_WORKERS {
            let receiver = Arc::clone(&receiver);
            spawn(Box::new(move || {
                loop {
                    let task = { receiver.lock().recv() };
                    let Ok(task) = task else {
                        break;
                    };
                    // Never hold the receiver lock while hydrating, completing,
                    // or waiting for publication retirement. All four admitted
                    // reads must be able to progress independently.
                    let _ = frankenterm_sigpipe::catch_recoverable(
                        frankenterm_sigpipe::RecoverablePanicSite::MuxPaneCallback,
                        std::panic::AssertUnwindSafe(task),
                    );
                }
            }))?;
        }
        Ok(Self { sender })
    }

    fn dispatch(&self, run: LineReadTask) -> std::io::Result<()> {
        self.sender.try_send(run).map_err(|error| {
            let kind = match error {
                std::sync::mpsc::TrySendError::Full(_) => std::io::ErrorKind::WouldBlock,
                std::sync::mpsc::TrySendError::Disconnected(_) => std::io::ErrorKind::BrokenPipe,
            };
            std::io::Error::new(kind, "line read worker dispatch unavailable")
        })
    }
}

static LINE_READ_POOL: parking_lot::Mutex<Option<LineReadPool>> = parking_lot::Mutex::new(None);

fn dispatch_line_read_task(run: LineReadTask) -> std::io::Result<()> {
    let pool = {
        let mut shared = LINE_READ_POOL.lock();
        match shared.as_ref() {
            Some(pool) => pool.clone(),
            None => {
                let pool = LineReadPool::new()?;
                *shared = Some(pool.clone());
                pool
            }
        }
    };
    // Refused tasks own arbitrary completion captures. Release the pool lock
    // before dispatch so their destructors cannot reenter it under that lock.
    pool.dispatch(run)
}

/// Reserve before capturing row snapshots. Four workers, each with at most
/// 16K rows/32MiB retained serialized payload plus one bounded storage batch.
pub struct LineReadPermit {
    _private: (),
}

type LineReadPlans = Vec<frankenterm_term::screen::ScreenLineRead>;

struct LineReadInput {
    // None: waiting; Some(None): abandoned; Some(Some(plans)): submitted.
    plans: parking_lot::Mutex<Option<Option<LineReadPlans>>>,
    ready: parking_lot::Condvar,
}

/// A worker successfully started before any source rows are cloned. The
/// receiver never consults cancellation until it owns the submitted payload,
/// so cancellation cannot strand a partial capture on the submitting thread.
pub struct LineReadWorker {
    input: Arc<LineReadInput>,
}

impl LineReadWorker {
    pub fn submit(self, plans: LineReadPlans) {
        *self.input.plans.lock() = Some(Some(plans));
        self.input.ready.notify_one();
    }
}

impl Drop for LineReadWorker {
    fn drop(&mut self) {
        let mut plans = self.input.plans.lock();
        if plans.is_none() {
            *plans = Some(None);
            self.input.ready.notify_one();
        }
    }
}

impl LineReadPermit {
    pub fn try_acquire() -> Option<Self> {
        LINE_READ_WORKERS
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |n| {
                    if n < MAX_LINE_READ_WORKERS {
                        Some(n + 1)
                    } else {
                        None
                    }
                },
            )
            .ok()
            .map(|_| Self { _private: () })
    }

    pub fn start<F>(
        self,
        cancelled: impl Fn() -> bool + Send + 'static,
        complete: F,
    ) -> std::io::Result<LineReadWorker>
    where
        F: FnOnce(anyhow::Result<LineReadPlans>, Self) + Send + 'static,
    {
        self.start_with_spawn(cancelled, complete, dispatch_line_read_task)
    }

    fn start_with_spawn<F>(
        self,
        cancelled: impl Fn() -> bool + Send + 'static,
        complete: F,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    ) -> std::io::Result<LineReadWorker>
    where
        F: FnOnce(anyhow::Result<LineReadPlans>, Self) + Send + 'static,
    {
        let input = Arc::new(LineReadInput {
            plans: parking_lot::Mutex::new(None),
            ready: parking_lot::Condvar::new(),
        });
        let receiver = Arc::clone(&input);
        // Opt-in timings stay outside model locks and never include terminal
        // contents. With this target disabled, no clock reads are performed.
        let profile_start = log::log_enabled!(target: "mux::cold_read_profile", log::Level::Debug)
            .then(std::time::Instant::now);
        spawn(Box::new(move || {
            let profile_dispatched = profile_start.map(|_| std::time::Instant::now());
            let plans = {
                let mut slot = receiver.plans.lock();
                while slot.is_none() {
                    receiver.ready.wait(&mut slot);
                }
                match slot.take() {
                    Some(Some(plans)) => plans,
                    _ => return,
                }
            };
            let profile_ready = profile_start.map(|_| std::time::Instant::now());
            let result =
                frankenterm_sigpipe::catch_recoverable(
                    frankenterm_sigpipe::RecoverablePanicSite::MuxPaneCallback,
                    std::panic::AssertUnwindSafe(|| {
                        anyhow::ensure!(!cancelled(), "cold read cancelled");
                        let rows = plans.iter().try_fold(0usize, |sum, plan| {
                            sum.checked_add(plan.requested_row_count())
                        });
                        anyhow::ensure!(
                            plans.len() <= frankenterm_term::screen::ScreenLineRead::MAX_ROWS
                                && rows.is_some_and(|rows| rows
                                    <= frankenterm_term::screen::ScreenLineRead::MAX_ROWS),
                            "line read row limit"
                        );
                        let mut bytes = 0usize;
                        let mut result = Vec::with_capacity(plans.len());
                        for plan in plans {
                            let ready = plan.hydrate_with_payload_limit(
                                frankenterm_term::screen::ScreenLineRead::MAX_PAYLOAD_BYTES - bytes,
                                &cancelled,
                            )?;
                            bytes = bytes.checked_add(ready.payload_bytes()).filter(|n|
                            *n <= frankenterm_term::screen::ScreenLineRead::MAX_PAYLOAD_BYTES)
                            .ok_or_else(|| anyhow::anyhow!("line read aggregate payload limit"))?;
                            result.push(ready);
                        }
                        Ok(result)
                    }),
                )
                .unwrap_or_else(|_| Err(anyhow::anyhow!("cold read worker failed")));
            let profile_hydrated = profile_start.map(|_| std::time::Instant::now());
            let read_ok = result.is_ok();
            // Completion owns the permit through queued publication, so a busy
            // UI cannot accumulate uncharged finished read payloads.
            let completion = frankenterm_sigpipe::catch_recoverable(
                frankenterm_sigpipe::RecoverablePanicSite::MuxPaneCallback,
                std::panic::AssertUnwindSafe(|| complete(result, self)),
            );
            if let (Some(start), Some(dispatched), Some(ready), Some(hydrated)) = (
                profile_start,
                profile_dispatched,
                profile_ready,
                profile_hydrated,
            ) {
                // Completion can include waiting for main-thread publication
                // retirement; it is not itself a presentation timestamp.
                let finished = std::time::Instant::now();
                log::debug!(target: "mux::cold_read_profile",
                    "cold_read_complete dispatch_us={} input_wait_us={} hydrate_us={} completion_us={} total_us={} read_ok={} completion_ok={}",
                    dispatched.duration_since(start).as_micros(),
                    ready.duration_since(dispatched).as_micros(),
                    hydrated.duration_since(ready).as_micros(),
                    finished.duration_since(hydrated).as_micros(),
                    finished.duration_since(start).as_micros(),
                    read_ok,
                    completion.is_ok(),
                );
            }
        }))
        .map(|_| LineReadWorker { input })
    }
}

impl Drop for LineReadPermit {
    fn drop(&mut self) {
        LINE_READ_WORKERS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub fn reserve_pane_ids(count: usize) -> Result<std::ops::Range<PaneId>, crate::IdAllocationError> {
    crate::try_reserve_usize_ids(&PANE_ID, count, "pane")
}

pub fn alloc_pane_id() -> Result<PaneId, crate::IdAllocationError> {
    reserve_pane_ids(1).map(|reserved| reserved.start)
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub struct PaneConstraints {
    pub min_width: usize,
    pub min_height: usize,
    pub max_width: Option<usize>,
    pub max_height: Option<usize>,
    pub preferred_width: Option<usize>,
    pub preferred_height: Option<usize>,
    pub fixed: bool,
}

impl Default for PaneConstraints {
    fn default() -> Self {
        Self {
            min_width: 5,
            min_height: 3,
            max_width: None,
            max_height: None,
            preferred_width: None,
            preferred_height: None,
            fixed: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum CollapsePriority {
    Never,
    Low,
    Normal,
    High,
}

impl Default for CollapsePriority {
    fn default() -> Self {
        Self::Normal
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PerformAssignmentResult {
    /// Continue search for handler
    Unhandled,
    /// Found handler and acted upon the action
    Handled,
    /// Do not perform assignment, but instead treat the key event
    /// as though there was no assignment and run it as a key_down
    /// event.
    BlockAssignmentAndRouteToKeyDown,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SearchResult {
    pub start_y: StableRowIndex,
    /// The cell index into the line of the start of the match
    pub start_x: usize,
    pub end_y: StableRowIndex,
    /// The cell index into the line of the end of the match
    pub end_x: usize,
    /// An identifier that can be used to group results that have
    /// the same textual content
    pub match_id: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub enum Pattern {
    CaseSensitiveString(String),
    CaseInSensitiveString(String),
    Regex(String),
}

impl Default for Pattern {
    fn default() -> Self {
        Self::CaseSensitiveString("".to_string())
    }
}

impl std::ops::Deref for Pattern {
    type Target = String;
    fn deref(&self) -> &String {
        match self {
            Pattern::CaseSensitiveString(s) => s,
            Pattern::CaseInSensitiveString(s) => s,
            Pattern::Regex(s) => s,
        }
    }
}

impl std::ops::DerefMut for Pattern {
    fn deref_mut(&mut self) -> &mut String {
        match self {
            Pattern::CaseSensitiveString(s) => s,
            Pattern::CaseInSensitiveString(s) => s,
            Pattern::Regex(s) => s,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub enum PatternType {
    CaseSensitiveString,
    CaseInSensitiveString,
    Regex,
}

impl From<&Pattern> for PatternType {
    fn from(value: &Pattern) -> Self {
        match value {
            Pattern::CaseSensitiveString(_) => PatternType::CaseSensitiveString,
            Pattern::CaseInSensitiveString(_) => PatternType::CaseInSensitiveString,
            Pattern::Regex(_) => PatternType::Regex,
        }
    }
}

/// Why a close request is being made
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CloseReason {
    /// The containing window is being closed
    Window,
    /// The containing tab is being close
    Tab,
    /// Just this tab is being closed
    Pane,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogicalLine {
    pub physical_lines: Vec<Line>,
    pub logical: Line,
    pub first_row: StableRowIndex,
}

/// Choose the baseline for an incremental changed-row query. Sequence-domain
/// regression and sequence exhaustion both require a full query from zero.
#[must_use]
pub const fn changed_since_query_baseline(
    last_observed_source_end: SequenceNo,
    source_end: SequenceNo,
) -> SequenceNo {
    if source_end == SequenceNo::MAX || source_end < last_observed_source_end {
        SEQ_ZERO
    } else {
        last_observed_source_end
    }
}

fn stable_row_offset(row: StableRowIndex, offset: usize) -> Option<StableRowIndex> {
    let offset = StableRowIndex::try_from(offset).ok()?;
    row.checked_add(offset)
}

fn stable_row_span(row: StableRowIndex, len: usize) -> Option<Range<StableRowIndex>> {
    let end = stable_row_offset(row, len)?;
    Some(row..end)
}

/// Bound used when reconstructing physical rows into a logical line.
///
/// Copy-backed panes and remote render caches must use the same limit as the
/// generic logical-line reconstruction path so that hyperlink normalization
/// cannot turn a pathological wrapped line into unbounded main-thread work.
pub const MAX_LOGICAL_LINE_LEN: usize = 1024;

fn logical_len_exceeds_limit(current: usize, additional: usize, limit: usize) -> bool {
    match current.checked_add(additional) {
        Some(total) => total > limit,
        None => true,
    }
}

impl LogicalLine {
    pub fn contains_y(&self, y: StableRowIndex) -> bool {
        if y < self.first_row {
            return false;
        }

        match stable_row_offset(self.first_row, self.physical_lines.len()) {
            Some(end) => y < end,
            None => true,
        }
    }

    pub fn xy_to_logical_x(&self, x: usize, y: StableRowIndex) -> usize {
        // Explicit type — without it the literal is `{integer}` and
        // `saturating_add` becomes ambiguous below.
        let mut offset: usize = 0;
        for (idx, line) in self.physical_lines.iter().enumerate() {
            let Some(phys_y) = stable_row_offset(self.first_row, idx) else {
                break;
            };
            if y < phys_y {
                // Eg: trying to drag off the top of the viewport.
                // Their y coordinate precedes our first line, so
                // the only logical x we can return is 0
                return 0;
            }
            if phys_y == y {
                return offset.saturating_add(x);
            }
            offset = offset.saturating_add(line.len());
        }
        // Allow selecting off the end of the line
        offset.saturating_add(x)
    }

    pub fn logical_x_to_physical_coord(&self, x: usize) -> (StableRowIndex, usize) {
        let Some(last_physical_line) = self.physical_lines.last() else {
            return (self.first_row, x);
        };

        let mut y = self.first_row;
        let mut idx = 0;
        for line in &self.physical_lines {
            let x_off = x - idx;
            let line_len = line.len();
            if x_off < line_len {
                return (y, x_off);
            }
            let Some(next_y) = y.checked_add(1) else {
                return (y, x.saturating_sub(idx).saturating_add(line_len));
            };
            y = next_y;
            idx = idx.saturating_add(line_len);
        }
        (
            y.saturating_sub(1),
            x.saturating_sub(idx)
                .saturating_add(last_physical_line.len()),
        )
    }
}

fn semantic_zone_row_range(zone: &SemanticZone) -> Option<Range<StableRowIndex>> {
    if zone.end_y < zone.start_y {
        return None;
    }

    let end = zone.end_y.checked_add(1).unwrap_or(StableRowIndex::MAX);
    if end <= zone.start_y {
        return None;
    }

    Some(zone.start_y..end)
}

fn cols_for_semantic_zone_row(zone: &SemanticZone, row: StableRowIndex) -> Range<usize> {
    if row < zone.start_y || row > zone.end_y {
        0..0
    } else if zone.start_y == zone.end_y {
        if zone.start_x <= zone.end_x {
            zone.start_x..zone.end_x.saturating_add(1)
        } else {
            zone.end_x..zone.start_x.saturating_add(1)
        }
    } else if row == zone.end_y {
        0..zone.end_x.saturating_add(1)
    } else if row == zone.start_y {
        zone.start_x..usize::MAX
    } else {
        0..usize::MAX
    }
}

pub fn text_from_semantic_zone<P: Pane + ?Sized>(pane: &P, zone: SemanticZone) -> String {
    let Some(row_range) = semantic_zone_row_range(&zone) else {
        return String::new();
    };

    let logical_lines = pane.get_logical_lines(row_range);
    text_from_semantic_zone_lines(&logical_lines, &zone)
}

fn text_from_semantic_zone_lines(logical_lines: &[LogicalLine], zone: &SemanticZone) -> String {
    let mut text = String::new();
    let mut last_was_wrapped = false;
    let mut wrote_logical_line = false;

    for line in logical_lines {
        if line.physical_lines.is_empty() {
            continue;
        }

        let mut line_text = String::new();
        let mut line_selected = false;
        let mut line_last_was_wrapped = false;
        let last_idx = line.physical_lines.len().saturating_sub(1);
        for (idx, phys) in line.physical_lines.iter().enumerate() {
            let Some(this_row) = stable_row_offset(line.first_row, idx) else {
                break;
            };
            if this_row < zone.start_y || this_row > zone.end_y {
                continue;
            }

            line_selected = true;
            let last_phys_idx = phys.len().saturating_sub(1);
            let cols = cols_for_semantic_zone_row(zone, this_row);
            let last_col_idx = cols.end.saturating_sub(1).min(last_phys_idx);
            let col_span = phys.columns_as_str(cols);

            if idx == last_idx {
                line_text.push_str(col_span.trim_end());
            } else {
                line_text.push_str(&col_span);
            }

            line_last_was_wrapped = last_col_idx == last_phys_idx
                && phys
                    .get_cell(last_col_idx)
                    .map(|cell| cell.attrs().wrapped())
                    .unwrap_or(false);
        }

        if line_selected {
            if wrote_logical_line && !last_was_wrapped {
                text.push('\n');
            }
            text.push_str(&line_text);
            wrote_logical_line = true;
            last_was_wrapped = line_last_was_wrapped;
        }
    }

    text
}

/// Result of one successful typed guardian output poll.
///
/// A checkpoint publisher may perform bounded disk and transport I/O. It must
/// wait for `replay_page_acknowledged` so that work cannot hold an
/// unacknowledged replay snapshot open between records from the same page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardianLiveOutputDelivery {
    /// One record was delivered; its replay page still has buffered records.
    BufferedWithinReplayPage,
    /// The last record in the page was delivered and its Ack completed.
    ReplayPageAcknowledged,
    /// An authenticated completion was acknowledged without delivering a
    /// record. The caller can advance checkpoint and reanchor work before
    /// starting another bounded replay poll.
    IdleAfterReplayCompletion,
}

impl GuardianLiveOutputDelivery {
    #[must_use]
    pub const fn buffered_within_replay_page() -> Self {
        Self::BufferedWithinReplayPage
    }

    #[must_use]
    pub const fn replay_page_acknowledged() -> Self {
        Self::ReplayPageAcknowledged
    }

    #[must_use]
    pub const fn idle_after_replay_completion() -> Self {
        Self::IdleAfterReplayCompletion
    }

    #[must_use]
    pub const fn has_durable_replay_page_ack(self) -> bool {
        !matches!(self, Self::BufferedWithinReplayPage)
    }

    #[must_use]
    pub const fn is_idle(self) -> bool {
        matches!(self, Self::IdleAfterReplayCompletion)
    }
}

/// A Pane represents a view on a terminal
///
/// Guardian-backed panes use a record-aware reader so authenticated journal
/// metadata cannot be flattened away before the live parser registers its
/// exact receipt. Implementations must invoke `deliver` exactly once for a
/// record and must not acknowledge that record or its replay page unless the
/// callback returns success. After an authenticated empty completion and Ack,
/// they return `IdleAfterReplayCompletion` without invoking `deliver`; they
/// must not wait indefinitely for output while hiding this idle progress.
/// The returned delivery state distinguishes an idle poll from a record
/// buffered inside an open replay page and the page-terminal record whose
/// durable Ack completed before return.
pub trait GuardianLiveOutputReader: Send {
    /// True only when the last failure was a transport exchange whose exact
    /// request remains retained. Parser delivery and authenticated failures
    /// must never opt into retrying through this boundary.
    fn has_pending_transport_retry(&self) -> bool {
        false
    }

    /// True only when the last failure was the guardian refusing this
    /// reader's lease because a newer lease holds the pane: another mux took
    /// it over. The tail ends with its lease, and the guardian replays what
    /// it never acknowledged to the new owner.
    fn lease_superseded(&self) -> bool {
        false
    }

    fn deliver_next_record(
        &mut self,
        deliver: &mut dyn FnMut(
            GuardianOutputSegmentIdentity,
            GuardianOutputAppendReceipt,
            Arc<[u8]>,
        ) -> std::io::Result<()>,
    ) -> std::io::Result<GuardianLiveOutputDelivery>;

    /// Anchors the snapshots the reader opens from now on at a checkpoint
    /// this lease just adopted (`checkpoint_id`, captured at lease generation
    /// `capture_generation`), whose output boundary it has already delivered.
    /// An open snapshot pins its anchor's catalog member, and the guardian
    /// reclaims a pane's members oldest first: a reader still anchored where
    /// the pane was restored would keep that member, and the whole catalog,
    /// from moving past it, refusing every later adoption.
    fn reanchor(
        &mut self,
        _checkpoint_id: crate::guardian_protocol::GuardianCheckpointIdentityDigest,
        _capture_generation: u64,
    ) {
    }
}

/// Durable publisher for one exact live-parser checkpoint capability.
///
/// Implementations must retain ambiguous Stage/adoption/Ack identities and
/// reconcile them before accepting another capture. The non-cloneable capture
/// is consumed so callers cannot publish the same parser authority twice.
pub trait GuardianLiveCheckpointPublisher: Send + Sync {
    fn publish_checkpoint(
        &self,
        capture: LiveParserCheckpointAck,
    ) -> anyhow::Result<crate::guardian_checkpoint::PublishedGuardianCheckpoint>;
}

/// Render-relevant pane state captured as one coherent snapshot (ft-yccm0.2.2.1).
///
/// A pane that owns a terminal publishes these from the thread that mutates
/// it: after every applied output batch, resize, configuration assignment,
/// focus change and scrollback erase. [`Pane::render_facts`] then reads them
/// without the terminal mutex. Every field describes the terminal at `seqno`;
/// a reader may see at most the publication before the batch being applied,
/// so paint that also reads rows must accept one batch of skew (or compare
/// `seqno` with its row snapshot). A read that installs a new line layout
/// advances the terminal's sequence without publishing;
/// [`Pane::coherent_render_facts`] republishes when the terminal is free.
#[derive(Clone, Debug)]
pub struct PaneRenderFacts {
    /// Terminal sequence number at capture.
    pub seqno: SequenceNo,
    pub cursor: StableCursorPosition,
    /// DEC geometry of the cursor's physical row, from the same publication.
    pub cursor_line_mode: MirrorLineMode,
    /// Logical cursor width (1 or 2); a wide-cell spacer is always 1.
    pub cursor_cell_width: u8,
    pub dimensions: RenderableDimensions,
    /// Any mouse reporting mode is enabled (false while tmux owns the pane).
    pub mouse_grabbed: bool,
    pub alt_screen_active: bool,
    pub bracketed_paste: bool,
    /// Focus in/out reporting (DECSET 1004) is enabled.
    pub focus_tracking: bool,
    /// Shared between publications until the palette changes.
    pub palette: Arc<ColorPalette>,
    /// Changes whenever `palette` may differ from the previous publication;
    /// equal generations mean the same palette, so paint can skip re-reading.
    pub palette_generation: u64,
    /// The terminal-provided title (OSC 1/2), before pane-level resolution.
    pub title: Arc<str>,
}

/// A fresh palette generation for panes that cannot track palette changes:
/// it never repeats, so consumers always treat their palette as changed.
pub fn untracked_palette_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 63);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Terminal metadata used to format titles; never a coordinate or paint authority.
#[derive(Clone, Debug)]
pub struct PaneTitleMetadata {
    /// A cached capture was returned because the terminal is busy; retry later.
    pub is_stale: bool,
    pub title: String,
    pub user_vars: HashMap<String, String>,
    pub progress: Progress,
    pub has_unseen_output: bool,
}

/// Coherent observation of visible surface metadata, damage, and resident rows
/// captured under a single terminal acquisition.
#[derive(Clone, Debug, PartialEq)]
pub struct PaneSurfaceSnapshot {
    pub source_sequence: SequenceNo,
    pub line_layout_floor: Option<SequenceNo>,
    pub dimensions: RenderableDimensions,
    pub mouse_grabbed: bool,
    pub alt_screen_active: bool,
    pub tiered_scrollback_status: Option<PaneTieredScrollbackStatus>,
    pub cursor_position: StableCursorPosition,
    pub title: String,
    pub working_dir: Option<Url>,
    pub dirty_lines: RangeSet<StableRowIndex>,
    pub viewport_lines: (StableRowIndex, Vec<Line>),
    pub cursor_lines: (StableRowIndex, Vec<Line>),
}

// `async_trait` keeps this trait object-safe by generating boxed `Future`
// returns. The macro's own `#[must_use]` annotation duplicates the future's
// intrinsic must-use contract under newer Clippy, so scope the compatibility
// allowance to this one macro-generated trait surface; placing `#[expect]`
// outside the macro expansion is itself unfulfillable.
#[allow(
    clippy::double_must_use,
    reason = "async_trait duplicates the intrinsic must-use contract of its generated boxed future"
)]
#[async_trait(?Send)]
pub trait Pane: Downcast + Send + Sync {
    fn pane_id(&self) -> PaneId;

    /// Stable identity for durable pane artifacts and guardian attachment.
    /// Backends that cannot establish cross-incarnation authority return
    /// `None`; callers must never substitute the process-local numeric ID.
    fn durable_pane_id(&self) -> Option<[u8; 16]> {
        None
    }

    /// Returns the 0-based cursor position relative to the top left of
    /// the visible screen
    fn get_cursor_position(&self) -> StableCursorPosition;

    fn get_current_seqno(&self) -> SequenceNo;

    /// Exact render publication for consumers that fence independent row
    /// reads. Unlike the display-oriented `render_facts` default below,
    /// this never composes separate getters or invents unavailable modes.
    fn coherent_render_facts(&self) -> Option<Arc<PaneRenderFacts>> {
        None
    }

    /// Render facts for UI-thread readers (ft-yccm0.2.2.1).
    ///
    /// Panes that own a terminal override this with a lock-free publication,
    /// so the call never waits on the terminal mutex. The default composes
    /// the blocking accessors below; it is exactly as blocking as calling
    /// them directly, takes its title from `get_title`, and reports
    /// `bracketed_paste`/`focus_tracking` as false with an untracked palette
    /// generation.
    fn render_facts(&self) -> Arc<PaneRenderFacts> {
        let cursor = self.get_cursor_position();
        let (first, lines) = self.get_lines(cursor.y..cursor.y.saturating_add(1));
        let (cursor_line_mode, cursor_cell_width) = cursor
            .y
            .checked_sub(first)
            .and_then(|row| usize::try_from(row).ok())
            .and_then(|row| lines.get(row))
            .map(|line| {
                let row = RenderRowRef::Line(line);
                (row.line_mode(), row.cursor_cell_width(cursor.x))
            })
            .unwrap_or((MirrorLineMode::SingleWidth, 1));
        Arc::new(PaneRenderFacts {
            seqno: self.get_current_seqno(),
            cursor,
            cursor_line_mode,
            cursor_cell_width,
            dimensions: self.get_dimensions(),
            mouse_grabbed: self.is_mouse_grabbed(),
            alt_screen_active: self.is_alt_screen_active(),
            bracketed_paste: false,
            focus_tracking: false,
            palette: Arc::new(self.palette()),
            palette_generation: untracked_palette_generation(),
            title: Arc::from(self.get_title()),
        })
    }

    /// Local paint-cache publication, independent of terminal content authority.
    /// Observers retain their own fence; reading this must never consume damage.
    /// MAX is sticky and requires unconditional repaint rather than wrapping.
    fn get_render_cache_generation(&self) -> u64 {
        0
    }

    /// Returns misc metadata that is pane-specific
    fn get_metadata(&self) -> Value {
        Value::Null
    }

    /// Given a range of lines, return the subset of those lines that
    /// have changed since the supplied sequence no.
    fn get_changed_since(
        &self,
        lines: Range<StableRowIndex>,
        seqno: SequenceNo,
    ) -> RangeSet<StableRowIndex>;

    /// Capture the source sequence, derive a fail-closed query baseline, and
    /// scan changed rows as one backend observation. The split default is only
    /// repetition-safe for backends whose sequence domain remains monotonic and
    /// stable between the two calls. Shared or mutable backends must override
    /// this method atomically: a sequence-domain regression between the default
    /// calls can otherwise make the second query miss changed rows.
    fn get_changed_since_with_source_fence(
        &self,
        lines: Range<StableRowIndex>,
        last_observed_source_end: SequenceNo,
    ) -> (SequenceNo, RangeSet<StableRowIndex>) {
        let source_end = self.get_current_seqno();
        let baseline = changed_since_query_baseline(last_observed_source_end, source_end);
        let changed = self.get_changed_since(lines, baseline);
        (source_end, changed)
    }

    /// Returns a set of lines from the scrollback or visible portion of
    /// the display.  The lines are indexed using StableRowIndex, which
    /// can be invalidated if the scrollback is busy, or when switching
    /// to the alternate screen.
    /// To deal with this, this function will adjust the input so that
    /// a range that has been scrolled off the top will return the top
    /// n rows of the scrollback (where n is the size of the input range),
    /// or the bottom n rows of the scrollback when switching to the alt
    /// screen and the index would go off the bottom.
    /// Because of this, we also return the adjusted StableRowIndex for
    /// the first row in the range.
    fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>);

    /// Local terminal read plans perform storage IO only after leaving pane
    /// authority and terminal locks. Other pane implementations retain their
    /// existing transport-specific read path.
    fn capture_line_read(
        &self,
        _lines: Range<StableRowIndex>,
        _budget: &mut frankenterm_term::screen::LineReadCaptureBudget,
    ) -> Option<anyhow::Result<frankenterm_term::screen::ScreenLineRead>> {
        None
    }

    /// Execute publication while the exact active Screen is still validated.
    /// Contention is retryable; a stale source is a successful negative verdict.
    fn publish_line_reads(
        &self,
        _reads: &[frankenterm_term::screen::ScreenLineRead],
        _publish: &mut dyn FnMut(),
    ) -> Result<bool, frankenterm_term::screen::ColdReadMetadataBusy> {
        Ok(false)
    }

    /// Atomic, nonblocking observation of the last layout-changing sequence
    /// floor and current dimensions. Content-only sequence advances do not
    /// raise the floor. Callers bind their observed render sequence at or
    /// above it; publication separately rejects future sequences.
    /// Unsupported pane kinds must not fabricate a pair from separate reads.
    /// `Err` is transient lock contention; `Ok(None)` is unavailable authority.
    fn get_line_layout(
        &self,
    ) -> Result<
        Option<(SequenceNo, RenderableDimensions)>,
        frankenterm_term::screen::ColdReadMetadataBusy,
    > {
        Ok(None)
    }

    /// Capture points in the selected terminal sequence and geometry. Each
    /// backend derives its own layout authority; a proxy's local layout
    /// generation is not a terminal sequence and must not cross this boundary.
    /// A Pending result may install backend-owned state. The caller must pass
    /// that same state on retries and drop it when the operation is superseded;
    /// dropping it releases that request without cancelling independent work.
    fn capture_selection_anchor_capability(
        &self,
        _sequence: SequenceNo,
        _dimensions: RenderableDimensions,
        _points: [Option<frankenterm_term::screen::SelectionAnchorCoordinate>; 3],
        _state: &mut Option<PaneSelectionAnchor>,
    ) -> Result<PaneSelectionAnchorStatus, PaneSelectionAnchorError> {
        Err(PaneSelectionAnchorError::Unsupported)
    }

    fn selection_anchor_capability_snapshot(
        &self,
        _state: &PaneSelectionAnchor,
    ) -> Result<Option<PaneSelectionAnchorSnapshot>, PaneSelectionAnchorError> {
        Err(PaneSelectionAnchorError::Unsupported)
    }

    fn read_lines_at_layout_capability(
        &self,
        _sequence: SequenceNo,
        _dimensions: RenderableDimensions,
        _ranges: &[Range<StableRowIndex>],
        _state: &mut Option<PaneLayoutRead>,
    ) -> Result<Option<Vec<(StableRowIndex, Line)>>, PaneSelectionAnchorError> {
        Err(PaneSelectionAnchorError::Unsupported)
    }

    /// Publish only while the retained backend read witness remains current.
    fn publish_lines_at_layout_capability(
        &self,
        _state: &PaneLayoutRead,
        _publish: &mut dyn FnMut(),
    ) -> Result<bool, PaneSelectionAnchorError> {
        Err(PaneSelectionAnchorError::Unsupported)
    }

    /// An unfenced read of `ranges` from the pane's own source, for a proxy
    /// whose local rows are only those it fetched to draw (ft-vllc3). Its
    /// cache answers a row it never fetched with a blank placeholder, which a
    /// server must not hand out as the pane's text. A range reaching past
    /// the newest row reads the newest rows, as on a local pane. `Ok(None)`
    /// is pending: retry with the same state, which the backend installs.
    fn read_lines_forwarded_capability(
        &self,
        _ranges: &[Range<StableRowIndex>],
        _state: &mut Option<PaneLayoutRead>,
    ) -> Result<Option<Vec<(StableRowIndex, Line)>>, PaneSelectionAnchorError> {
        Err(PaneSelectionAnchorError::Unsupported)
    }

    fn publish_line_reads_at_layout(
        &self,
        _reads: &[frankenterm_term::screen::ScreenLineRead],
        _expected_seqno: SequenceNo,
        _expected_dimensions: RenderableDimensions,
        _publish: &mut dyn FnMut(),
    ) -> Result<bool, frankenterm_term::screen::ColdReadMetadataBusy> {
        Ok(false)
    }

    /// Observe terminal surface metadata, damage, and resident rows under one
    /// nonblocking terminal acquisition. External title/CWD fallback resolution
    /// may follow after releasing that guard.
    ///
    /// Backends that do not support atomic snapshot capture return `None` so
    /// callers use the independently fenced reads. Exhausted sequence domains
    /// may also use that path to preserve terminal rejection. `Some(Err(_))`
    /// means a complete observation is currently unavailable; never substitute
    /// a partial snapshot or read cold payloads while holding the terminal.
    fn capture_surface_snapshot(
        &self,
        _baseline: SequenceNo,
    ) -> Option<Result<PaneSurfaceSnapshot, frankenterm_term::screen::ColdReadMetadataBusy>> {
        None
    }

    fn with_lines_mut(&self, lines: Range<StableRowIndex>, with_lines: &mut dyn WithPaneLines);

    /// Provide one mutable line view after applying the configured implicit
    /// hyperlink rules.
    ///
    /// The default is correct for panes whose logical-line mutation persists:
    /// apply the rules over complete logical lines, then expose the requested
    /// physical range. Copy-backed panes should override this method so the
    /// hyperlink-bearing data and the callback view come from one authoritative
    /// snapshot rather than mutating and discarding one copy before fetching a
    /// second.
    fn with_lines_mut_and_apply_hyperlinks(
        &self,
        lines: Range<StableRowIndex>,
        rules: &[Rule],
        with_lines: &mut dyn WithPaneLines,
    ) {
        self.apply_hyperlinks(lines.clone(), rules);
        self.with_lines_mut(lines, with_lines);
    }

    fn for_each_logical_line_in_stable_range_mut(
        &self,
        lines: Range<StableRowIndex>,
        for_line: &mut dyn ForEachPaneLogicalLine,
    );

    fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine>;

    fn apply_hyperlinks(&self, lines: Range<StableRowIndex>, rules: &[Rule]) {
        struct ApplyHyperLinks<'a> {
            rules: &'a [Rule],
        }
        impl<'a> ForEachPaneLogicalLine for ApplyHyperLinks<'a> {
            fn with_logical_line_mut(
                &mut self,
                _: Range<StableRowIndex>,
                lines: &mut [&mut Line],
            ) -> bool {
                Line::apply_hyperlink_rules(self.rules, lines);

                true
            }
        }

        self.for_each_logical_line_in_stable_range_mut(lines, &mut ApplyHyperLinks { rules });
    }

    /// Returns render related dimensions
    fn get_dimensions(&self) -> RenderableDimensions;

    /// Returns live tiered scrollback telemetry for panes that maintain it.
    fn get_tiered_scrollback_status(&self) -> Option<PaneTieredScrollbackStatus> {
        None
    }

    /// The terminal writer queue's unwritten bytes and reply-drop counters
    /// (ft-yccm0.2.2.5), for panes that write to a local child.
    fn writer_backlog(&self) -> Option<frankenterm_term::WriterBacklog> {
        None
    }

    /// Move resident warm scrollback to the cold tier, returning the rows
    /// moved, or `None` for panes without tiered scrollback.
    fn evict_warm_scrollback(&self) -> Option<usize> {
        None
    }

    fn pane_constraints(&self) -> PaneConstraints {
        PaneConstraints::default()
    }

    fn collapse_priority(&self) -> CollapsePriority {
        CollapsePriority::default()
    }

    fn get_title(&self) -> String;
    /// Metadata for one synchronous title-formatting pass. Local panes capture
    /// these fields together and retain their last capture during reflow.
    fn get_title_metadata(&self) -> PaneTitleMetadata {
        PaneTitleMetadata {
            is_stale: false,
            title: self.get_title(),
            user_vars: self.copy_user_vars(),
            progress: self.get_progress(),
            has_unseen_output: self.has_unseen_output(),
        }
    }
    fn get_progress(&self) -> Progress {
        Progress::None
    }
    fn send_paste(&self, text: &str) -> anyhow::Result<()>;
    /// Take the record-aware guardian reader, if this pane owns one. The mux
    /// calls this before `reader`; a pane must expose at most one of the two
    /// reader authorities for a registration.
    fn guardian_live_output_reader(
        &self,
    ) -> anyhow::Result<Option<Box<dyn GuardianLiveOutputReader>>> {
        Ok(None)
    }
    /// Consume the model-bound restored prefix while the new reader gate is
    /// still held. Ordinary panes and virgin guardian readers have no prefix.
    fn take_guardian_restored_prefix(
        &self,
    ) -> anyhow::Result<Option<crate::guardian_checkpoint::GuardianRestoredParserPrefix>> {
        Ok(None)
    }
    /// Nonsecret original birth provenance. A restore must still reopen and
    /// authenticate private custody before it can request any lease effect.
    fn guardian_spawn_custody(
        &self,
    ) -> Option<crate::guardian_checkpoint::GuardianSpawnCaptureProvenanceV1> {
        None
    }
    fn publish_guardian_checkpoint(
        &self,
        _capture: LiveParserCheckpointAck,
    ) -> anyhow::Result<crate::guardian_checkpoint::PublishedGuardianCheckpoint> {
        anyhow::bail!("pane does not own a guardian checkpoint publisher")
    }
    fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>>;
    /// A blocking PTY reader whose descriptor can be polled, so the pane
    /// reader can gather output into larger batches with bounded waits
    /// (ft-yccm0.3.1.2). Panes without a native PTY return `None` and are
    /// read through `reader`.
    #[cfg(unix)]
    fn gather_reader(&self) -> anyhow::Result<Option<Box<dyn portable_pty::PollablePtyReader>>> {
        Ok(None)
    }
    fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write>;
    /// Sends input the user typed or composed (encoded keys, IME text,
    /// inserted glyphs) to the child. A local pane queues it on its
    /// terminal's writer, in order with pastes and query replies, and never
    /// waits for the child to read it (ft-yccm0.2.2.5); other panes write
    /// through `writer`.
    fn send_user_input(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let mut writer = self.writer();
        std::io::Write::write_all(&mut *writer, bytes)?;
        std::io::Write::flush(&mut *writer)?;
        Ok(())
    }
    fn resize(&self, size: TerminalSize) -> anyhow::Result<()>;
    /// A remote client owns the split layout and sends individual pane sizes.
    /// Asynchronous panes must reconcile their containing tab after applying
    /// this request; ordinary GUI-owned tab resizes already own that geometry.
    fn resize_from_remote(&self, size: TerminalSize) -> anyhow::Result<()> {
        self.resize(size)
    }
    /// A delegated or unsupported pane cannot turn a remote observation into
    /// a local compare-and-resize operation.
    fn resize_if_grid(
        &self,
        _size: TerminalSize,
        _expected: ExpectedPaneGrid,
    ) -> anyhow::Result<GridResizeAdmission> {
        Ok(GridResizeAdmission::Unavailable)
    }

    /// Called as a hint that the pane is being resized as part of
    /// a zoom-to-fill-all-the-tab-space operation.
    fn set_zoomed(&self, _zoomed: bool) {}
    fn key_down(&self, key: KeyCode, mods: KeyModifiers) -> anyhow::Result<()>;
    fn key_up(&self, key: KeyCode, mods: KeyModifiers) -> anyhow::Result<()>;
    fn perform_assignment(&self, _assignment: &KeyAssignment) -> PerformAssignmentResult {
        PerformAssignmentResult::Unhandled
    }
    fn mouse_event(&self, event: MouseEvent) -> anyhow::Result<()>;
    fn perform_actions(
        &self,
        actions: Vec<termwiz::escape::Action>,
    ) -> Result<(), PaneActionAdmissionError> {
        Err(PaneActionAdmissionError {
            actions,
            reason: PaneActionAdmissionRefusal::Unsupported,
        })
    }

    /// Apply parser-pending actions and capture the terminal model while the
    /// caller's typed external-parser ground witness remains live. Only the mux
    /// barrier can mint `authority`; backend defaults fail closed.
    fn capture_live_parser_checkpoint(
        &self,
        _authority: LiveParserCaptureAuthority,
        _pending_actions: &mut Vec<termwiz::escape::Action>,
        _ground: termwiz::escape::parser::RecoveryGroundBoundary<'_>,
        _limits: TerminalCheckpointLimits,
    ) -> Result<RecoveryTerminalCheckpointV3, LiveParserPaneCaptureError> {
        Err(LiveParserPaneCaptureError::Unsupported)
    }
    fn is_dead(&self) -> bool;
    /// Returns `true` when this pane holds a model-only or unadopted recovery
    /// checkpoint with no live PTY child process (retained in layout via
    /// `ExitBehavior::Hold`, refusing writes fail-closed with `BrokenPipe`).
    fn is_model_only_inert(&self) -> bool {
        false
    }
    fn kill(&self) {}
    fn palette(&self) -> ColorPalette;
    fn domain_id(&self) -> DomainId;

    fn get_keyboard_encoding(&self) -> KeyboardEncoding {
        KeyboardEncoding::Xterm
    }

    fn copy_user_vars(&self) -> HashMap<String, String> {
        HashMap::new()
    }

    /// Capture a map and its publication fence without rendering the pane.
    /// Stateful backends override this under their producer/model lock.
    fn capture_user_vars_snapshot(
        &self,
        _max_entries: usize,
        _max_text_bytes: usize,
    ) -> anyhow::Result<PaneUserVarsSnapshot> {
        anyhow::ensure!(
            self.copy_user_vars().is_empty(),
            "pane backend does not support ordered user-variable snapshots"
        );
        Ok(PaneUserVarsSnapshot {
            user_vars: HashMap::new(),
            predecessor: None,
            _completion: None,
        })
    }

    fn erase_scrollback(&self, _erase_mode: ScrollbackEraseMode) {}

    /// Called to advise on whether this tab has focus
    fn focus_changed(&self, _focused: bool) {}

    /// Called to advise remote mux that this is the active tab
    /// for the current identity
    fn advise_focus(&self) {}

    fn has_unseen_output(&self) -> bool {
        false
    }

    /// Certain panes are OK to be closed with impunity (no prompts)
    fn can_close_without_prompting(&self, _reason: CloseReason) -> bool {
        false
    }

    /// Performs a search bounded to the specified range.
    /// If the result is empty then there are no matches.
    /// Otherwise, if limit.is_none(), the result shall contain all possible
    /// matches.
    /// If limit.is_some(), then the maximum number of results that will be
    /// returned is limited to the specified number, and the
    /// SearchResult::start_y of the last item
    /// in the result can be used as the start of the next region to search.
    /// You can tell that you have reached the end of the results if the number
    /// of results is smaller than the limit you set.
    async fn search(
        &self,
        _pattern: Pattern,
        _range: Range<StableRowIndex>,
        _limit: Option<u32>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        Ok(vec![])
    }

    /// Return the searched text and, when known, all rows that determined
    /// the result, including soft-wrapped prefix/suffix and regex lookaround.
    /// Older transports cannot report this range. Callers reusing their
    /// coordinates must then fence the pane's sequence as a whole.
    async fn search_with_context(
        &self,
        pattern: Pattern,
        range: Range<StableRowIndex>,
        limit: Option<u32>,
    ) -> anyhow::Result<(Vec<SearchResult>, Option<Range<StableRowIndex>>)> {
        Ok((self.search(pattern, range, limit).await?, None))
    }

    /// Retrieve the set of semantic zones
    fn get_semantic_zones(&self) -> anyhow::Result<Vec<SemanticZone>> {
        Ok(vec![])
    }

    /// Retrieve text for a semantic zone using the pane's logical line model.
    fn get_text_from_semantic_zone(&self, zone: SemanticZone) -> anyhow::Result<String> {
        Ok(text_from_semantic_zone(self, zone))
    }

    /// Retrieve the latest OSC 133 command status for this pane, when retained.
    fn get_semantic_exit_code(&self) -> anyhow::Result<Option<i32>> {
        Ok(None)
    }

    /// Returns true if the terminal has grabbed the mouse and wants to
    /// give the embedded application a chance to process events.
    /// In practice this controls whether the gui will perform local
    /// handling of clicks.
    fn is_mouse_grabbed(&self) -> bool;
    fn is_alt_screen_active(&self) -> bool;

    /// Return the shared binding point for callbacks owned by this pane.
    ///
    /// Every pane identity must retain one stable
    /// [`crate::PaneRegistrationSlot`]. The mux reserves this slot before
    /// fallible preparation and commits it atomically with registry
    /// publication, so no implementation can silently opt out of exact
    /// generation authority. Returning a borrowed `Arc` also prevents an
    /// implementation from manufacturing a fresh slot for each call.
    fn mux_registration_slot(&self) -> &Arc<crate::PaneRegistrationSlot>;

    /// Observe a successfully published exact mux registration.
    ///
    /// The mux invokes this only after the slot and registry entry are committed
    /// and the `PaneAdded` lifecycle event is externally visible. Implementations
    /// may use it to nudge work that became pending before publication; the
    /// supplied handle remains the sole delayed authority.
    fn mux_registration_did_bind(&self, _registration: crate::PaneRegistrationHandle) {}
    fn set_clipboard(&self, _clipboard: &Arc<dyn Clipboard>) {}
    fn set_download_handler(&self, _handler: &Arc<dyn DownloadHandler>) {}
    fn set_config(&self, _config: Arc<dyn TerminalConfiguration>) {}
    fn get_config(&self) -> Option<Arc<dyn TerminalConfiguration>> {
        None
    }

    fn get_current_working_dir(&self, policy: CachePolicy) -> Option<Url>;
    fn get_foreground_process_name(&self, _policy: CachePolicy) -> Option<String> {
        None
    }
    fn get_foreground_process_info(
        &self,
        _policy: CachePolicy,
    ) -> Option<procinfo::LocalProcessInfo> {
        None
    }

    fn tty_name(&self) -> Option<String> {
        None
    }

    fn exit_behavior(&self) -> Option<ExitBehavior> {
        None
    }
}
impl_downcast!(Pane);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    FetchImmediate,
    AllowStale,
}

/// This trait is used to implement/provide a callback that is used together
/// with the Pane::with_lines_mut method.
/// Ideally we'd simply pass an FnMut with the same signature as the trait
/// method defined here, but doing so results in Pane not being object-safe.
pub trait WithPaneLines {
    /// The `first_row` parameter is set to the StableRowIndex of the resolved
    /// first row from the Pane::with_lines_mut method. It will usually be
    /// the start of the lines range, but in case that row is no longer in
    /// a valid range (scrolled out of scrollback), it may be revised.
    ///
    /// `lines` is a mutable slice of the mutable lines in the requested
    /// stable range.
    fn with_lines_mut(&mut self, first_row: StableRowIndex, lines: &mut [&mut Line]);
}

/// This trait is used to implement/provide a callback that is used together
/// with the Pane::for_each_logical_line_in_stable_range_mut method.
/// Ideally we'd simply pass an FnMut with the same signature as the trait
/// method defined here, but doing so results in Pane not being object-safe.
pub trait ForEachPaneLogicalLine {
    /// The `stable_range` parameter is set to the range of physical lines
    /// that comprise the current logical line.
    ///
    /// `lines` is a mutable slice of the mutable physical lines that comprise
    /// the current logical line.
    ///
    /// Return `true` to continue with the next logical line in the requested
    /// range, or `false` to cease iteration.
    fn with_logical_line_mut(
        &mut self,
        stable_range: Range<StableRowIndex>,
        lines: &mut [&mut Line],
    ) -> bool;
}

/// A helper that allows you to implement Pane::with_lines_mut in terms
/// of your existing Pane::get_lines method.
///
/// The mutability is really a lie: while `with_lines` is passed something
/// that is mutable, it is operating on a copy the lines that won't persist
/// beyond the call to Pane::with_lines_mut.
pub fn impl_with_lines_via_get_lines<P: Pane + ?Sized>(
    pane: &P,
    lines: Range<StableRowIndex>,
    with_lines: &mut dyn WithPaneLines,
) {
    let (first, mut lines) = pane.get_lines(lines);
    let mut line_refs = vec![];
    for line in lines.iter_mut() {
        line_refs.push(line);
    }
    with_lines.with_lines_mut(first, &mut line_refs);
}

/// A helper that allows you to implement Pane::for_each_logical_line_in_stable_range_mut
/// in terms of your existing Pane::get_logical_lines method.
///
/// The mutability is really a lie: while `with_lines` is passed something
/// that is mutable, it is operating on a copy the lines that won't persist
/// beyond the call to Pane::with_lines_mut.
pub fn impl_for_each_logical_line_via_get_logical_lines<P: Pane + ?Sized>(
    pane: &P,
    lines: Range<StableRowIndex>,
    for_line: &mut dyn ForEachPaneLogicalLine,
) {
    let mut logical = pane.get_logical_lines(lines);

    for line in &mut logical {
        // Capture the length up front: once we start populating
        // `line_refs` with `&mut`s into `line.physical_lines`, we
        // cannot re-borrow `line.physical_lines` immutably to read
        // `.len()` while those mutable refs are still live.
        let phys_count = line.physical_lines.len();
        let mut line_refs = vec![];
        for phys in line.physical_lines.iter_mut() {
            line_refs.push(phys);
        }
        let Some(range) = stable_row_span(line.first_row, phys_count) else {
            break;
        };
        let should_continue = for_line.with_logical_line_mut(range, &mut line_refs);
        if !should_continue {
            break;
        }
    }
}

/// A helper that allows you to implement Pane::get_logical_lines in terms of
/// your Pane::get_lines method.
pub fn impl_get_logical_lines_via_get_lines<P: Pane + ?Sized>(
    pane: &P,
    lines: Range<StableRowIndex>,
) -> Vec<LogicalLine> {
    let (mut first, mut phys) = pane.get_lines(lines);

    // Avoid pathological cases where we have eg: a really long logical line
    // (such as 1.5MB of json) that we previously wrapped.  We don't want to
    // un-wrap, scan, and re-wrap that thing.
    // This is an imperfect length constraint to partially manage the cost.
    // Preserve explicitly requested rows, but bound all additional context
    // together. Charging empty rows too bounds the number of sink calls.
    let mut context_len = phys
        .iter()
        .fold(0usize, |used, line| used.saturating_add(line.len().max(1)));

    // Look backwards to find the start of the first logical line
    let oldest = pane.get_dimensions().scrollback_top;
    let mut preceding = Vec::new();
    while first > oldest && context_len < MAX_LOGICAL_LINE_LEN {
        let Some(previous) = first.checked_sub(1) else {
            break;
        };
        let (prior, back) = pane.get_lines(previous..first);
        if prior != previous || back.len() != 1 {
            break;
        }
        if !back[0].last_cell_was_wrapped() {
            break;
        }
        if logical_len_exceeds_limit(context_len, back[0].len().max(1), MAX_LOGICAL_LINE_LEN) {
            break;
        }
        context_len += back[0].len().max(1);
        first = prior;
        preceding.extend(back);
    }
    if !preceding.is_empty() {
        // Backward discovery visits newest first. Reverse once rather than
        // shifting the entire requested span for every discovered row.
        preceding.reverse();
        preceding.append(&mut phys);
        phys = preceding;
    }

    // Look forwards to find the end of the last logical line
    while let Some(last) = phys.last() {
        if !last.last_cell_was_wrapped() {
            break;
        }
        if context_len >= MAX_LOGICAL_LINE_LEN {
            break;
        }

        let Some(next_row) = stable_row_offset(first, phys.len()) else {
            break;
        };
        let Some(next_row_end) = next_row.checked_add(1) else {
            break;
        };
        let (last_row, mut ahead) = pane.get_lines(next_row..next_row_end);
        if last_row != next_row {
            break;
        }
        if ahead.len() != 1
            || logical_len_exceeds_limit(context_len, ahead[0].len().max(1), MAX_LOGICAL_LINE_LEN)
        {
            break;
        }
        context_len += ahead[0].len().max(1);
        phys.append(&mut ahead);
    }

    // Now process this stuff into logical lines
    let mut lines = vec![];
    for (idx, line) in phys.into_iter().enumerate() {
        let Some(first_row) = stable_row_offset(first, idx) else {
            break;
        };
        match lines.last_mut() {
            None => {
                let logical = line.clone();
                lines.push(LogicalLine {
                    physical_lines: vec![line],
                    logical,
                    first_row,
                });
            }
            Some(prior)
                if prior.logical.last_cell_was_wrapped()
                    && !logical_len_exceeds_limit(
                        prior.logical.len(),
                        line.len(),
                        MAX_LOGICAL_LINE_LEN,
                    ) =>
            {
                let seqno = prior.logical.current_seqno().max(line.current_seqno());
                prior.logical.set_last_cell_was_wrapped(false, seqno);
                prior.logical.append_line(line.clone(), seqno);
                prior.physical_lines.push(line);
            }
            Some(_) => {
                let logical = line.clone();
                lines.push(LogicalLine {
                    physical_lines: vec![line],
                    logical,
                    first_row,
                });
            }
        }
    }
    lines
}

/// A helper that allows you to implement Pane::get_lines in terms
/// of your Pane::with_lines_mut method.
pub fn impl_get_lines_via_with_lines<P: Pane + ?Sized>(
    pane: &P,
    lines: Range<StableRowIndex>,
) -> (StableRowIndex, Vec<Line>) {
    struct LineCollector {
        first: StableRowIndex,
        lines: Vec<Line>,
    }

    let mut collector = LineCollector {
        first: 0,
        lines: vec![],
    };

    impl WithPaneLines for LineCollector {
        fn with_lines_mut(&mut self, first_row: StableRowIndex, lines: &mut [&mut Line]) {
            self.first = first_row;
            for line in lines.iter_mut() {
                self.lines.push(line.clone());
            }
        }
    }

    pane.with_lines_mut(lines, &mut collector);
    (collector.first, collector.lines)
}

#[cfg(test)]
mod test {
    use super::*;
    use k9::snapshot;
    use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
    use std::borrow::Cow;
    use termwiz::surface::SEQ_ZERO;

    fn acquire_line_read_test_permit() -> LineReadPermit {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(permit) = LineReadPermit::try_acquire() {
                return permit;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "line read test admission timed out"
            );
            std::thread::yield_now();
        }
    }

    fn occupy_line_read_pool(
        pool: &LineReadPool,
    ) -> std::collections::HashSet<std::thread::ThreadId> {
        let caller = std::thread::current().id();
        let (started, receiving) = std::sync::mpsc::channel();
        let mut releases = Vec::new();
        for _ in 0..MAX_LINE_READ_WORKERS {
            let started = started.clone();
            let (release, released) = std::sync::mpsc::channel();
            releases.push(release);
            pool.dispatch(Box::new(move || {
                started.send(std::thread::current().id()).unwrap();
                released
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }))
            .unwrap();
        }
        let mut threads = std::collections::HashSet::new();
        for _ in 0..MAX_LINE_READ_WORKERS {
            let thread = receiving
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_ne!(thread, caller);
            assert!(
                threads.insert(thread),
                "all four blocked tasks must run independently"
            );
        }
        for release in releases {
            release.send(()).unwrap();
        }
        threads
    }

    #[test]
    fn line_read_pool_reuses_four_independent_workers_after_task_panic() {
        let pool = LineReadPool::new().unwrap();
        let first = occupy_line_read_pool(&pool);
        let (panicking, observed) = std::sync::mpsc::channel();
        pool.dispatch(Box::new(move || {
            panicking.send(std::thread::current().id()).unwrap();
            panic!("injected line read task panic");
        }))
        .unwrap();
        let panicking_thread = observed
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let second = occupy_line_read_pool(&pool);
        assert_eq!(
            first, second,
            "successful dispatch must reuse the same four threads"
        );
        assert!(
            second.contains(&panicking_thread),
            "the panic must not retire its worker"
        );
    }

    #[test]
    fn line_read_pool_partial_start_failure_retires_started_receivers() {
        let (exited, observed) = std::sync::mpsc::channel();
        let mut starts = 0;
        let result = LineReadPool::with_spawn(|run| {
            starts += 1;
            if starts == 3 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "injected third worker refusal",
                ));
            }
            let exited = exited.clone();
            std::thread::Builder::new()
                .spawn(move || {
                    run();
                    exited.send(()).unwrap();
                })
                .map(|_| ())
        });
        assert!(matches!(result, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
        assert_eq!(starts, 3);
        for _ in 0..2 {
            observed
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("partial initialization must disconnect every started receiver");
        }
    }

    #[test]
    fn line_read_pool_dispatch_refuses_full_or_disconnected_queue_without_running_task() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let pool = LineReadPool { sender };
        pool.dispatch(Box::new(|| {})).unwrap();
        let invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let invoked_on_full = Arc::clone(&invoked);
        assert_eq!(
            pool.dispatch(Box::new(move || {
                invoked_on_full.store(true, std::sync::atomic::Ordering::Release);
            }))
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(receiver.recv().unwrap());
        drop(receiver);
        let invoked_on_disconnect = Arc::clone(&invoked);
        assert_eq!(
            pool.dispatch(Box::new(move || {
                invoked_on_disconnect.store(true, std::sync::atomic::Ordering::Release);
            }))
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert!(!invoked.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn line_read_worker_abandonment_and_start_failure_do_not_capture_rows() {
        struct CompletionDrop(std::sync::mpsc::Sender<std::thread::ThreadId>);
        impl Drop for CompletionDrop {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::current().id());
            }
        }
        let caller = std::thread::current().id();
        let (sender, receiver) = std::sync::mpsc::channel();
        let guard = CompletionDrop(sender);
        let invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completion_invoked = Arc::clone(&invoked);
        let worker = acquire_line_read_test_permit()
            .start(
                || true,
                move |_, _| {
                    completion_invoked.store(true, std::sync::atomic::Ordering::Release);
                    drop(guard);
                },
            )
            .unwrap();
        drop(worker);
        assert_ne!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            caller
        );
        assert!(!invoked.load(std::sync::atomic::Ordering::Acquire));

        let (sender, receiver) = std::sync::mpsc::channel();
        let guard = CompletionDrop(sender);
        let failed = acquire_line_read_test_permit().start_with_spawn(
            || false,
            move |_, _| {
                drop(guard);
                panic!("failed start cannot complete");
            },
            |run| {
                drop(run);
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "injected thread creation refusal",
                ))
            },
        );
        assert!(failed.is_err());
        assert_eq!(
            receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
            caller
        );
        // No plans can be supplied to a failed start: submit requires the
        // successfully constructed handle, rather than accepting rows first.
    }

    #[test]
    fn line_read_worker_cancellation_rejects_even_empty_submission_off_caller() {
        let caller = std::thread::current().id();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = acquire_line_read_test_permit()
            .start(
                || true,
                move |result, permit| {
                    let _ = sender.send((result.is_err(), std::thread::current().id()));
                    drop(permit);
                },
            )
            .unwrap();
        worker.submit(Vec::new());
        let (rejected, thread) = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(rejected);
        assert_ne!(thread, caller);
    }

    struct FakePane {
        lines: Mutex<Vec<Line>>,
        cursor: StableCursorPosition,
        size: Mutex<TerminalSize>,
        writes: Mutex<Vec<u8>>,
        base_row: StableRowIndex,
        empty_one_line_rows: Vec<StableRowIndex>,
        mux_registration: Arc<crate::PaneRegistrationSlot>,
    }

    impl FakePane {
        fn new(lines: Vec<Line>) -> Self {
            Self::new_with_empty_one_line_rows(lines, Vec::new())
        }

        fn new_with_empty_one_line_rows(
            lines: Vec<Line>,
            empty_one_line_rows: Vec<StableRowIndex>,
        ) -> Self {
            Self::new_with_base_row_and_empty_one_line_rows(lines, 0, empty_one_line_rows)
        }

        fn new_with_base_row(lines: Vec<Line>, base_row: StableRowIndex) -> Self {
            Self::new_with_base_row_and_empty_one_line_rows(lines, base_row, Vec::new())
        }

        fn new_with_base_row_and_empty_one_line_rows(
            lines: Vec<Line>,
            base_row: StableRowIndex,
            empty_one_line_rows: Vec<StableRowIndex>,
        ) -> Self {
            Self {
                lines: Mutex::new(lines),
                cursor: StableCursorPosition::default(),
                size: Mutex::new(TerminalSize::default()),
                writes: Mutex::new(Vec::new()),
                base_row,
                empty_one_line_rows,
                mux_registration: Arc::new(crate::PaneRegistrationSlot::default()),
            }
        }

        fn range_slice(&self, stable_range: Range<StableRowIndex>) -> Option<(usize, usize)> {
            let start_offset = stable_range.start.checked_sub(self.base_row)?;
            let end_offset = stable_range.end.checked_sub(self.base_row)?;
            if start_offset < 0 || end_offset < start_offset {
                return None;
            }

            let start = usize::try_from(start_offset).ok()?;
            let len = usize::try_from(end_offset - start_offset).ok()?;
            Some((start, len))
        }
    }

    impl Pane for FakePane {
        fn pane_id(&self) -> PaneId {
            0
        }

        fn mux_registration_slot(&self) -> &Arc<crate::PaneRegistrationSlot> {
            &self.mux_registration
        }

        fn get_cursor_position(&self) -> StableCursorPosition {
            self.cursor
        }

        fn get_current_seqno(&self) -> SequenceNo {
            SEQ_ZERO
        }

        fn get_changed_since(
            &self,
            _: Range<StableRowIndex>,
            _: SequenceNo,
        ) -> RangeSet<StableRowIndex> {
            RangeSet::new()
        }

        fn with_lines_mut(
            &self,
            stable_range: Range<StableRowIndex>,
            with_lines: &mut dyn WithPaneLines,
        ) {
            let mut line_refs = vec![];
            let mut lines = self.lines.lock();
            if let Some((start, len)) = self.range_slice(stable_range.clone()) {
                for line in lines.iter_mut().skip(start).take(len) {
                    line_refs.push(line);
                }
            }
            with_lines.with_lines_mut(stable_range.start, &mut line_refs);
        }

        fn for_each_logical_line_in_stable_range_mut(
            &self,
            lines: Range<StableRowIndex>,
            for_line: &mut dyn ForEachPaneLogicalLine,
        ) {
            crate::pane::impl_for_each_logical_line_via_get_logical_lines(self, lines, for_line)
        }

        fn get_logical_lines(&self, lines: Range<StableRowIndex>) -> Vec<LogicalLine> {
            crate::pane::impl_get_logical_lines_via_get_lines(self, lines)
        }

        fn get_lines(&self, lines: Range<StableRowIndex>) -> (StableRowIndex, Vec<Line>) {
            let first = lines.start;
            if lines.end == lines.start.saturating_add(1)
                && self.empty_one_line_rows.contains(&lines.start)
            {
                return (first, Vec::new());
            }
            let Some((start, len)) = self.range_slice(lines) else {
                return (first, Vec::new());
            };
            (
                first,
                self.lines
                    .lock()
                    .iter()
                    .skip(start)
                    .take(len)
                    .cloned()
                    .collect(),
            )
        }
        fn get_dimensions(&self) -> RenderableDimensions {
            let size = *self.size.lock();
            RenderableDimensions {
                cols: size.cols,
                viewport_rows: size.rows,
                scrollback_rows: size.rows,
                physical_top: 0,
                scrollback_top: 0,
                dpi: size.dpi,
                pixel_width: size.pixel_width,
                pixel_height: size.pixel_height,
                reverse_video: false,
            }
        }

        fn get_title(&self) -> String {
            "fake-pane".to_string()
        }
        fn send_paste(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn reader(&self) -> anyhow::Result<Option<Box<dyn std::io::Read + Send>>> {
            Ok(None)
        }
        fn writer(&self) -> MappedMutexGuard<'_, dyn std::io::Write> {
            MutexGuard::map(self.writes.lock(), |writes| {
                let writer: &mut dyn std::io::Write = writes;
                writer
            })
        }
        fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
            *self.size.lock() = size;
            Ok(())
        }

        fn mouse_event(&self, _: MouseEvent) -> anyhow::Result<()> {
            Ok(())
        }
        fn is_dead(&self) -> bool {
            false
        }
        fn palette(&self) -> ColorPalette {
            ColorPalette::default()
        }
        fn domain_id(&self) -> DomainId {
            1
        }

        fn is_mouse_grabbed(&self) -> bool {
            false
        }
        fn is_alt_screen_active(&self) -> bool {
            false
        }
        fn get_current_working_dir(&self, _policy: CachePolicy) -> Option<Url> {
            None
        }
        fn key_down(&self, _: KeyCode, _: KeyModifiers) -> anyhow::Result<()> {
            Ok(())
        }
        fn key_up(&self, _: KeyCode, _: KeyModifiers) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn physical_lines_from_text(text: &str, width: usize) -> Vec<Line> {
        let mut physical_lines = vec![];
        for logical in text.split('\n') {
            let chunks = logical
                .chars()
                .collect::<Vec<char>>()
                .chunks(width)
                .map(|c| c.into_iter().collect::<String>())
                .collect::<Vec<String>>();
            let n_chunks = chunks.len();
            for (idx, chunk) in chunks.into_iter().enumerate() {
                let mut line = Line::from_text(&chunk, &Default::default(), 1, None);
                if idx < n_chunks - 1 {
                    line.set_last_cell_was_wrapped(true, 1);
                }
                physical_lines.push(line);
            }
        }
        physical_lines
    }

    fn summarize_logical_lines(lines: &[LogicalLine]) -> Vec<(StableRowIndex, Cow<'_, str>)> {
        lines
            .iter()
            .map(|l| (l.first_row, l.logical.as_str()))
            .collect::<Vec<_>>()
    }

    fn line(text: &str, wrapped: bool) -> Line {
        let mut l = Line::from_text(text, &Default::default(), SEQ_ZERO, None);
        l.set_last_cell_was_wrapped(wrapped, SEQ_ZERO);
        l
    }

    #[test]
    fn fake_pane_default_methods_do_not_panic() {
        let pane = FakePane::new(Vec::new());

        assert_eq!(pane.pane_id(), 0);
        assert_eq!(pane.get_cursor_position(), StableCursorPosition::default());
        assert_eq!(pane.get_current_seqno(), SEQ_ZERO);
        assert!(pane.get_changed_since(0..10, SEQ_ZERO).is_empty());
        assert_eq!(pane.get_title(), "fake-pane");
        assert!(pane.send_paste("discarded").is_ok());
        assert!(pane
            .key_down(KeyCode::Char('x'), KeyModifiers::NONE)
            .is_ok());
        assert!(pane.key_up(KeyCode::Char('x'), KeyModifiers::NONE).is_ok());
        assert!(pane.reader().unwrap().is_none());
        assert!(!pane.is_dead());
        assert_eq!(pane.domain_id(), 1);
        assert_eq!(pane.palette(), ColorPalette::default());

        let resized = TerminalSize {
            rows: 7,
            cols: 13,
            pixel_width: 130,
            pixel_height: 70,
            dpi: 144,
        };
        pane.resize(resized).unwrap();
        let dimensions = pane.get_dimensions();
        assert_eq!(dimensions.cols, resized.cols);
        assert_eq!(dimensions.viewport_rows, resized.rows);
        assert_eq!(dimensions.scrollback_rows, resized.rows);
        assert_eq!(dimensions.pixel_width, resized.pixel_width);
        assert_eq!(dimensions.pixel_height, resized.pixel_height);
        assert_eq!(dimensions.dpi, resized.dpi);

        {
            let mut writer = pane.writer();
            writer.write_all(b"captured").unwrap();
            writer.flush().unwrap();
        }
        assert_eq!(&*pane.writes.lock(), b"captured");
    }

    #[test]
    fn default_render_facts_keep_cursor_row_mode_and_exact_start_width() {
        for mode in [
            MirrorLineMode::SingleWidth,
            MirrorLineMode::DoubleWidth,
            MirrorLineMode::DoubleHeightTop,
            MirrorLineMode::DoubleHeightBottom,
        ] {
            let mut source = line("你x", false);
            match mode {
                MirrorLineMode::SingleWidth => {}
                MirrorLineMode::DoubleWidth => source.set_double_width(1),
                MirrorLineMode::DoubleHeightTop => source.set_double_height_top(1),
                MirrorLineMode::DoubleHeightBottom => source.set_double_height_bottom(1),
            }
            let mut pane = FakePane::new_with_base_row(vec![source], 17);
            pane.cursor.y = 17;
            for (col, width) in [(0, 2), (1, 1), (2, 1), (usize::MAX, 1)] {
                pane.cursor.x = col;
                let facts = pane.render_facts();
                assert_eq!(facts.cursor, pane.cursor);
                assert_eq!(facts.cursor_line_mode, mode);
                assert_eq!(facts.cursor_cell_width, width);
            }
            pane.empty_one_line_rows.push(17);
            let missing = pane.render_facts();
            assert_eq!(missing.cursor_line_mode, MirrorLineMode::SingleWidth);
            assert_eq!(missing.cursor_cell_width, 1);
        }
    }

    #[test]
    fn logical_len_limit_check_treats_overflow_as_exceeded() {
        assert!(!logical_len_exceeds_limit(10, 5, 20));
        assert!(logical_len_exceeds_limit(10, 11, 20));
        assert!(logical_len_exceeds_limit(usize::MAX, 1, usize::MAX));
    }

    #[test]
    fn logical_lines() {
        let text = "Hello there this is a long line.\nlogical line two\nanother long line here\nlogical line four\nlogical line five\ncap it off with another long line";
        let width = 20;
        let physical_lines = physical_lines_from_text(text, width);

        fn text_from_lines(lines: &[Line]) -> Vec<Cow<'_, str>> {
            lines.iter().map(|l| l.as_str()).collect::<Vec<_>>()
        }

        let line_text = text_from_lines(&physical_lines);
        snapshot!(
            line_text,
            r#"
[
    "Hello there this is ",
    "a long line.",
    "logical line two",
    "another long line he",
    "re",
    "logical line four",
    "logical line five",
    "cap it off with anot",
    "her long line",
]
"#
        );

        let pane = FakePane::new(physical_lines);

        let logical = pane.get_logical_lines(0..30);
        snapshot!(
            summarize_logical_lines(&logical),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
    (
        3,
        "another long line here",
    ),
    (
        5,
        "logical line four",
    ),
    (
        6,
        "logical line five",
    ),
    (
        7,
        "cap it off with another long line",
    ),
]
"#
        );

        // Now try with offset bounds
        let offset = pane.get_logical_lines(1..3);
        snapshot!(
            summarize_logical_lines(&offset),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
]
"#
        );

        let offset = pane.get_logical_lines(1..4);
        snapshot!(
            summarize_logical_lines(&offset),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
    (
        3,
        "another long line here",
    ),
]
"#
        );

        let offset = pane.get_logical_lines(1..5);
        snapshot!(
            summarize_logical_lines(&offset),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
    (
        3,
        "another long line here",
    ),
]
"#
        );

        let offset = pane.get_logical_lines(1..6);
        snapshot!(
            summarize_logical_lines(&offset),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
    (
        3,
        "another long line here",
    ),
    (
        5,
        "logical line four",
    ),
]
"#
        );

        let offset = pane.get_logical_lines(1..7);
        snapshot!(
            summarize_logical_lines(&offset),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
    (
        3,
        "another long line here",
    ),
    (
        5,
        "logical line four",
    ),
    (
        6,
        "logical line five",
    ),
]
"#
        );

        let offset = pane.get_logical_lines(1..8);
        snapshot!(
            summarize_logical_lines(&offset),
            r#"
[
    (
        0,
        "Hello there this is a long line.",
    ),
    (
        2,
        "logical line two",
    ),
    (
        3,
        "another long line here",
    ),
    (
        5,
        "logical line four",
    ),
    (
        6,
        "logical line five",
    ),
    (
        7,
        "cap it off with another long line",
    ),
]
"#
        );

        let line = &offset[0];
        let coords = (0..line.logical.len())
            .map(|idx| line.logical_x_to_physical_coord(idx))
            .collect::<Vec<_>>();
        snapshot!(
            coords,
            "
[
    (
        0,
        0,
    ),
    (
        0,
        1,
    ),
    (
        0,
        2,
    ),
    (
        0,
        3,
    ),
    (
        0,
        4,
    ),
    (
        0,
        5,
    ),
    (
        0,
        6,
    ),
    (
        0,
        7,
    ),
    (
        0,
        8,
    ),
    (
        0,
        9,
    ),
    (
        0,
        10,
    ),
    (
        0,
        11,
    ),
    (
        0,
        12,
    ),
    (
        0,
        13,
    ),
    (
        0,
        14,
    ),
    (
        0,
        15,
    ),
    (
        0,
        16,
    ),
    (
        0,
        17,
    ),
    (
        0,
        18,
    ),
    (
        0,
        19,
    ),
    (
        1,
        0,
    ),
    (
        1,
        1,
    ),
    (
        1,
        2,
    ),
    (
        1,
        3,
    ),
    (
        1,
        4,
    ),
    (
        1,
        5,
    ),
    (
        1,
        6,
    ),
    (
        1,
        7,
    ),
    (
        1,
        8,
    ),
    (
        1,
        9,
    ),
    (
        1,
        10,
    ),
    (
        1,
        11,
    ),
]
"
        );
    }

    #[test]
    fn get_logical_lines_preserves_backward_and_forward_context_order() {
        let pane = FakePane::new(vec![
            line("alpha ", true),
            line("beta ", true),
            line("gamma ", true),
            line("delta", false),
            line("separate", false),
        ]);
        let lines = pane.get_logical_lines(2..3);
        assert_eq!(
            summarize_logical_lines(&lines),
            vec![(0, Cow::Borrowed("alpha beta gamma delta"))]
        );
        assert_eq!(
            lines[0]
                .physical_lines
                .iter()
                .map(|line| line.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha ", "beta ", "gamma ", "delta"]
        );
    }

    #[test]
    fn get_logical_lines_breaks_on_empty_backward_lookup() {
        let pane = FakePane::new_with_empty_one_line_rows(
            vec![
                line("prefix", false),
                line("visible", false),
                line("tail", false),
            ],
            vec![0],
        );

        let lines = pane.get_logical_lines(1..2);

        assert_eq!(
            summarize_logical_lines(&lines),
            vec![(1, Cow::Borrowed("visible"))]
        );
    }

    #[test]
    fn get_logical_lines_breaks_on_empty_forward_lookup() {
        let pane = FakePane::new_with_empty_one_line_rows(
            vec![
                line("wrapped", true),
                line("missing", false),
                line("tail", false),
            ],
            vec![1],
        );

        let lines = pane.get_logical_lines(0..1);

        assert_eq!(
            summarize_logical_lines(&lines),
            vec![(0, Cow::Borrowed("wrapped"))]
        );
    }

    #[test]
    fn logical_context_budget_is_shared_by_both_directions() {
        let pane = FakePane::new(
            (0..MAX_LOGICAL_LINE_LEN * 3)
                .map(|_| line("x", true))
                .collect(),
        );
        for requested in [0..1, 400..401, 0..MAX_LOGICAL_LINE_LEN as StableRowIndex] {
            let lines = pane.get_logical_lines(requested);
            assert_eq!(
                lines
                    .iter()
                    .map(|line| line.physical_lines.len())
                    .sum::<usize>(),
                MAX_LOGICAL_LINE_LEN
            );
            assert!(lines
                .iter()
                .all(|line| line.logical.len() <= MAX_LOGICAL_LINE_LEN));
        }
        // Explicitly requested content is not silently truncated by the
        // surrounding-context budget.
        let lines = pane.get_logical_lines(0..(MAX_LOGICAL_LINE_LEN + 1) as StableRowIndex);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.physical_lines.len())
                .sum::<usize>(),
            MAX_LOGICAL_LINE_LEN + 1
        );
    }

    #[test]
    fn get_logical_lines_stops_forward_scan_at_stable_row_limit() {
        let start = StableRowIndex::MAX - 1;
        let pane = FakePane::new_with_base_row(vec![line("boundary", true)], start);

        let lines = pane.get_logical_lines(start..StableRowIndex::MAX);

        assert_eq!(
            summarize_logical_lines(&lines),
            vec![(start, Cow::Borrowed("boundary"))]
        );
    }

    #[test]
    fn semantic_zone_row_range_handles_reversed_and_max_boundaries() {
        let zone = SemanticZone {
            start_y: 4,
            start_x: 0,
            end_y: 6,
            end_x: 0,
            semantic_type: Default::default(),
        };
        assert_eq!(semantic_zone_row_range(&zone), Some(4..7));

        let reversed = SemanticZone {
            start_y: 6,
            start_x: 0,
            end_y: 4,
            end_x: 0,
            semantic_type: Default::default(),
        };
        assert_eq!(semantic_zone_row_range(&reversed), None);

        let max_end = SemanticZone {
            start_y: StableRowIndex::MAX - 1,
            start_x: 0,
            end_y: StableRowIndex::MAX,
            end_x: 0,
            semantic_type: Default::default(),
        };
        assert_eq!(
            semantic_zone_row_range(&max_end),
            Some(StableRowIndex::MAX - 1..StableRowIndex::MAX)
        );

        let max_only = SemanticZone {
            start_y: StableRowIndex::MAX,
            start_x: 0,
            end_y: StableRowIndex::MAX,
            end_x: 0,
            semantic_type: Default::default(),
        };
        assert_eq!(semantic_zone_row_range(&max_only), None);
    }

    #[test]
    fn semantic_zone_text_skips_empty_logical_lines_without_extra_newlines() {
        let first = line("first", false);
        let second = line("second", false);
        let first_logical = LogicalLine {
            physical_lines: vec![first.clone()],
            logical: first,
            first_row: 0,
        };
        let empty_logical = LogicalLine {
            physical_lines: vec![],
            logical: Line::new(SEQ_ZERO),
            first_row: 1,
        };
        let second_logical = LogicalLine {
            physical_lines: vec![second.clone()],
            logical: second,
            first_row: 2,
        };
        let zone = SemanticZone {
            start_y: 0,
            start_x: 0,
            end_y: 2,
            end_x: usize::MAX,
            semantic_type: Default::default(),
        };

        let text =
            text_from_semantic_zone_lines(&[first_logical, empty_logical, second_logical], &zone);

        assert_eq!(text, "first\nsecond");
    }

    #[test]
    fn semantic_zone_text_handles_max_end_y_without_overflow() {
        let start = StableRowIndex::MAX - 1;
        let pane = FakePane::new_with_base_row(vec![line("boundary", false)], start);
        let max_end_zone = SemanticZone {
            start_y: start,
            start_x: 0,
            end_y: StableRowIndex::MAX,
            end_x: usize::MAX,
            semantic_type: Default::default(),
        };

        assert_eq!(text_from_semantic_zone(&pane, max_end_zone), "boundary");

        let max_only_zone = SemanticZone {
            start_y: StableRowIndex::MAX,
            start_x: 0,
            end_y: StableRowIndex::MAX,
            end_x: usize::MAX,
            semantic_type: Default::default(),
        };

        assert_eq!(text_from_semantic_zone(&pane, max_only_zone), "");
    }

    fn is_double_click_word(s: &str) -> bool {
        match s.chars().count() {
            1 => !" \t\n{[}]()\"'`".contains(s),
            0 => false,
            _ => true,
        }
    }

    #[test]
    fn double_click() {
        let attr = Default::default();
        let logical = LogicalLine {
            physical_lines: vec![
                Line::from_text("hello", &attr, SEQ_ZERO, None),
                Line::from_text("yo", &attr, SEQ_ZERO, None),
            ],
            logical: Line::from_text("helloyo", &attr, SEQ_ZERO, None),
            first_row: 0,
        };

        assert_eq!(logical.xy_to_logical_x(2, -1), 0);
        assert_eq!(logical.xy_to_logical_x(20, 1), 25);

        let start_idx = logical.xy_to_logical_x(2, 1);

        use termwiz::surface::line::DoubleClickRange;

        assert_eq!(start_idx, 7);
        match logical
            .logical
            .compute_double_click_range(start_idx, is_double_click_word)
        {
            DoubleClickRange::Range(click_range) => {
                assert_eq!(click_range, 7..7);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn logical_x_to_physical_coord_handles_empty_physical_lines() {
        let logical = LogicalLine {
            physical_lines: vec![],
            logical: Line::new(SEQ_ZERO),
            first_row: 7,
        };

        assert_eq!(logical.logical_x_to_physical_coord(3), (7, 3));
    }

    #[test]
    fn logical_line_coordinate_conversion_saturates_extreme_offsets() {
        let attr = Default::default();
        let logical = LogicalLine {
            physical_lines: vec![
                Line::from_text("hello", &attr, SEQ_ZERO, None),
                Line::from_text("0123456789", &attr, SEQ_ZERO, None),
            ],
            logical: Line::from_text("hello0123456789", &attr, SEQ_ZERO, None),
            first_row: 0,
        };

        assert_eq!(logical.xy_to_logical_x(usize::MAX, 1), usize::MAX);
        assert_eq!(
            logical.logical_x_to_physical_coord(usize::MAX),
            (1, usize::MAX - 5)
        );

        let max_row_logical = LogicalLine {
            physical_lines: vec![Line::from_text("0123456789", &attr, SEQ_ZERO, None)],
            logical: Line::from_text("0123456789", &attr, SEQ_ZERO, None),
            first_row: StableRowIndex::MAX,
        };
        assert_eq!(
            max_row_logical.logical_x_to_physical_coord(usize::MAX),
            (StableRowIndex::MAX, usize::MAX)
        );
    }

    // ── PaneConstraints ──────────────────────────────────────

    #[test]
    fn pane_constraints_default() {
        let c = PaneConstraints::default();
        assert_eq!(c.min_width, 5);
        assert_eq!(c.min_height, 3);
        assert!(c.max_width.is_none());
        assert!(c.max_height.is_none());
        assert!(c.preferred_width.is_none());
        assert!(c.preferred_height.is_none());
        assert!(!c.fixed);
    }

    #[test]
    fn pane_constraints_equality() {
        let a = PaneConstraints::default();
        let b = PaneConstraints::default();
        assert_eq!(a, b);

        let c = PaneConstraints {
            min_width: 10,
            ..Default::default()
        };
        assert_ne!(a, c);
    }

    #[test]
    fn pane_constraints_clone_copy() {
        let a = PaneConstraints {
            min_width: 20,
            min_height: 10,
            max_width: Some(200),
            max_height: Some(100),
            preferred_width: Some(80),
            preferred_height: Some(24),
            fixed: true,
        };
        let b = a; // Copy
        let c = a.clone(); // Clone
        assert_eq!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    fn pane_constraints_debug() {
        let c = PaneConstraints::default();
        let dbg = format!("{:?}", c);
        assert!(dbg.contains("PaneConstraints"));
        assert!(dbg.contains("min_width"));
    }

    // ── CollapsePriority ─────────────────────────────────────

    #[test]
    fn collapse_priority_default_is_normal() {
        assert_eq!(CollapsePriority::default(), CollapsePriority::Normal);
    }

    #[test]
    fn collapse_priority_equality() {
        assert_eq!(CollapsePriority::Never, CollapsePriority::Never);
        assert_eq!(CollapsePriority::Low, CollapsePriority::Low);
        assert_eq!(CollapsePriority::Normal, CollapsePriority::Normal);
        assert_eq!(CollapsePriority::High, CollapsePriority::High);
        assert_ne!(CollapsePriority::Never, CollapsePriority::High);
        assert_ne!(CollapsePriority::Low, CollapsePriority::Normal);
    }

    #[test]
    fn collapse_priority_clone_copy() {
        let p = CollapsePriority::High;
        let p2 = p; // Copy
        let p3 = p.clone(); // Clone
        assert_eq!(p, p2);
        assert_eq!(p, p3);
    }

    // ── PerformAssignmentResult ──────────────────────────────

    #[test]
    fn perform_assignment_result_equality() {
        assert_eq!(
            PerformAssignmentResult::Unhandled,
            PerformAssignmentResult::Unhandled
        );
        assert_eq!(
            PerformAssignmentResult::Handled,
            PerformAssignmentResult::Handled
        );
        assert_eq!(
            PerformAssignmentResult::BlockAssignmentAndRouteToKeyDown,
            PerformAssignmentResult::BlockAssignmentAndRouteToKeyDown
        );
        assert_ne!(
            PerformAssignmentResult::Unhandled,
            PerformAssignmentResult::Handled
        );
    }

    #[test]
    fn perform_assignment_result_clone_copy() {
        let r = PerformAssignmentResult::Handled;
        let r2 = r; // Copy
        let r3 = r.clone(); // Clone
        assert_eq!(r, r2);
        assert_eq!(r, r3);
    }

    // ── SearchResult ─────────────────────────────────────────

    #[test]
    fn search_result_equality() {
        let a = SearchResult {
            start_y: 0,
            start_x: 5,
            end_y: 0,
            end_x: 10,
            match_id: 1,
        };
        let b = a.clone();
        assert_eq!(a, b);
    }

    #[test]
    fn search_result_ordering() {
        let a = SearchResult {
            start_y: 0,
            start_x: 0,
            end_y: 0,
            end_x: 5,
            match_id: 1,
        };
        let b = SearchResult {
            start_y: 1,
            start_x: 0,
            end_y: 1,
            end_x: 5,
            match_id: 2,
        };
        assert!(a < b);

        let c = SearchResult {
            start_y: 0,
            start_x: 3,
            end_y: 0,
            end_x: 8,
            match_id: 3,
        };
        assert!(a < c);
    }

    // ── Pattern ──────────────────────────────────────────────

    #[test]
    fn pattern_default_is_empty_case_sensitive() {
        let p = Pattern::default();
        assert_eq!(p, Pattern::CaseSensitiveString("".to_string()));
    }

    #[test]
    fn pattern_deref_returns_inner_string() {
        let p = Pattern::CaseSensitiveString("hello".to_string());
        assert_eq!(&*p, "hello");

        let p = Pattern::CaseInSensitiveString("world".to_string());
        assert_eq!(&*p, "world");

        let p = Pattern::Regex("foo.*bar".to_string());
        assert_eq!(&*p, "foo.*bar");
    }

    #[test]
    fn pattern_deref_mut() {
        let mut p = Pattern::CaseSensitiveString("hello".to_string());
        p.push_str(" world");
        assert_eq!(&*p, "hello world");
    }

    #[test]
    fn pattern_equality() {
        let a = Pattern::CaseSensitiveString("test".to_string());
        let b = Pattern::CaseSensitiveString("test".to_string());
        assert_eq!(a, b);

        let c = Pattern::CaseInSensitiveString("test".to_string());
        assert_ne!(a, c);
    }

    // ── PatternType ──────────────────────────────────────────

    #[test]
    fn pattern_type_from_pattern() {
        let p = Pattern::CaseSensitiveString("x".to_string());
        assert_eq!(PatternType::from(&p), PatternType::CaseSensitiveString);

        let p = Pattern::CaseInSensitiveString("x".to_string());
        assert_eq!(PatternType::from(&p), PatternType::CaseInSensitiveString);

        let p = Pattern::Regex("x".to_string());
        assert_eq!(PatternType::from(&p), PatternType::Regex);
    }

    #[test]
    fn pattern_type_equality() {
        assert_eq!(PatternType::Regex, PatternType::Regex);
        assert_ne!(
            PatternType::CaseSensitiveString,
            PatternType::CaseInSensitiveString
        );
    }

    // ── CloseReason ──────────────────────────────────────────

    #[test]
    fn close_reason_equality() {
        assert_eq!(CloseReason::Window, CloseReason::Window);
        assert_eq!(CloseReason::Tab, CloseReason::Tab);
        assert_eq!(CloseReason::Pane, CloseReason::Pane);
        assert_ne!(CloseReason::Window, CloseReason::Tab);
        assert_ne!(CloseReason::Tab, CloseReason::Pane);
    }

    #[test]
    fn close_reason_clone_copy() {
        let r = CloseReason::Window;
        let r2 = r; // Copy
        let r3 = r.clone(); // Clone
        assert_eq!(r, r2);
        assert_eq!(r, r3);
    }
}
