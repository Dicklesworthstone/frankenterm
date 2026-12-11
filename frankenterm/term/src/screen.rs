#![allow(clippy::range_plus_one)]
use super::*;
use crate::config::{BidiMode, GridEngine, ScrollbackSnapshotGeneration, ScrollbackSpillError};
#[cfg(feature = "use_serde")]
use crate::config::{
    ScrollbackActivationError, ScrollbackAncestry, ScrollbackPrefix, ScrollbackSnapshotFidelity,
    ScrollbackSnapshotLimits,
};
use crate::pagegrid::cell::Glyph;
use crate::pagegrid::native;
pub use crate::pagegrid::native::LineSize;
use crate::pagegrid::rows::{PageRows, Rows};
use crate::pagegrid::Page;
#[cfg(feature = "use_serde")]
use frankenterm_surface::line::LineWrapGeometry;
use frankenterm_surface::line::{
    LineWrapLayout, LineWrapScorecard as MonospaceLineWrapScorecard, LineWrapWidthPrefixScratch,
    MonospaceKpCostModel, MonospaceWrapMode,
};
use frankenterm_surface::SequenceNo;
use log::{debug, warn};
#[cfg(feature = "use_serde")]
use std::collections::BTreeMap;
use std::collections::{hash_map::DefaultHasher, HashMap, VecDeque};
use std::convert::TryFrom;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use termwiz::input::KeyboardEncoding;

/// Parser maintenance distinguishes a cooperative yield from a full sink.
/// Only a full sink or the final admitted slice requires a durability flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredScrollbackTrim {
    Settled { moved: bool },
    Yielded,
    AdmissionBlocked { moved: bool },
}

impl DeferredScrollbackTrim {
    pub(crate) fn moved(self) -> bool {
        !matches!(
            self,
            Self::Settled { moved: false } | Self::AdmissionBlocked { moved: false }
        )
    }
}

#[cfg(test)]
std::thread_local! {
    static REFLOW_SOURCE_SIGNATURE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_FULL_LAYOUT_SIGNATURE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_LAYOUT_LINE_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_CURSOR_PREFIX_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_ROW_PREFIX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_CACHED_RESERVED_CAPACITY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_RETAINED_SOURCE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REFLOW_RETAINED_REPLAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COLD_GEOMETRY_COUNT_REUSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn logical_len_exceeds_limit(current: usize, additional: usize, limit: usize) -> bool {
    match current.checked_add(additional) {
        Some(total) => total > limit,
        None => true,
    }
}

fn reuse_unlinked_scan_state_for_reflow() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("FT_DISABLE_REFLOW_SCAN_STATE_REUSE").as_deref()
            != Some(std::ffi::OsStr::new("1"))
    })
}

struct ReflowComputePool {
    pool: rayon::ThreadPool,
    // One admitted reflow at a time bounds the queued batch count. Contending
    // callers retain the synchronous scalar path instead of waiting here.
    admission: std::sync::Mutex<()>,
}

fn reflow_compute_pool() -> Option<&'static ReflowComputePool> {
    static POOL: LazyLock<Option<ReflowComputePool>> = LazyLock::new(|| {
        let available = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1))
            .unwrap_or(0);
        // Use the bounded compute capacity by default, leaving one reported
        // CPU for interactive work. The process-start override supports
        // same-binary scalar and worker-count comparisons.
        let requested = std::env::var("FT_REFLOW_COMPUTE_WORKERS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(available);
        let workers = requested.min(available).min(8);
        if workers < 2 {
            return None;
        }
        match rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|idx| format!("ft-reflow-{idx}"))
            .build()
        {
            Ok(pool) => Some(ReflowComputePool {
                pool,
                admission: std::sync::Mutex::new(()),
            }),
            Err(err) => {
                warn!("reflow compute pool unavailable; using scalar reflow: {err}");
                None
            }
        }
    });
    POOL.as_ref()
}

/// Allocation identity for one screen coordinate generation. A cloned Screen
/// is a distinct model, never another owner of the original authority.
#[derive(Debug, Default)]
struct ScreenCoordinateIdentity(Arc<()>);

impl Clone for ScreenCoordinateIdentity {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Screen-local coordinate authority only. This does not certify a retained
/// store interval, pane registration, active-screen selection, or permission
/// to publish a cold-read result. Those require independent validation.
/// Configuration invalidation covers installation through Screen; interior
/// mutation of a configuration capability requires its own revision fence.
#[derive(Debug, Clone)]
pub struct ScreenCoordinateWitness {
    identity: Arc<()>,
    rows: usize,
    cols: usize,
    dpi: u32,
}

/// Structural layout authority is independent of the contents occupying each
/// row. Scrolling a region moves those contents without resizing or rewrapping
/// the screen, while coordinate witnesses must still reject that movement.
#[derive(Debug, Default)]
struct ScreenLayoutIdentity(Arc<()>);

impl Clone for ScreenLayoutIdentity {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Screen-local layout generation. This permits resident reads across normal
/// scrolling; it does not certify row contents, retention, selection positions,
/// pane registration, or a cold-storage interval.
#[derive(Debug, Clone)]
pub struct ScreenLayoutWitness {
    identity: Arc<()>,
    rows: usize,
    cols: usize,
    dpi: u32,
}

/// A cell coordinate, or the boundary immediately before column zero.
/// These are terminal coordinates, never pixels or retained selected text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionAnchorCoordinate {
    pub column: Option<usize>,
    pub row: StableRowIndex,
}

/// Opaque ownership of one finite selection in a live Screen. A preparation
/// clone cannot resolve or update this token, even if its contents are equal.
#[derive(Debug, Clone)]
pub struct ScreenSelectionAnchor(Arc<()>);

/// Non-owning identity for work that may outlive the caller's selection.
#[derive(Debug, Clone)]
pub struct ScreenSelectionAnchorWeak(Weak<()>);

impl ScreenSelectionAnchor {
    pub fn downgrade(&self) -> ScreenSelectionAnchorWeak {
        ScreenSelectionAnchorWeak(Arc::downgrade(&self.0))
    }
}

impl ScreenSelectionAnchorWeak {
    pub fn upgrade(&self) -> Option<ScreenSelectionAnchor> {
        self.0.upgrade().map(ScreenSelectionAnchor)
    }
}

impl PartialEq for ScreenSelectionAnchorWeak {
    fn eq(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ScreenSelectionAnchorWeak {}

impl PartialEq for ScreenSelectionAnchor {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ScreenSelectionAnchor {}

#[derive(Debug)]
struct SelectionAnchorEntry {
    owner: Weak<()>,
    source_sequence: SequenceNo,
    witness: ScreenCoordinateWitness,
    points: [Option<SelectionAnchorCoordinate>; 3],
    normalized_start: Option<usize>,
    #[cfg(feature = "use_serde")]
    cold_points: [Option<ColdSelectionPointAnchor>; 3],
}

/// Access is serialized by the existing terminal lock. Entries are weak and
/// bounded, so abandoned GUI selections neither retain text nor grow a queue.
#[derive(Debug, Default)]
struct SelectionAnchorRegistry(Vec<SelectionAnchorEntry>);

impl Clone for SelectionAnchorRegistry {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Owned read work, captured without storage IO. Only the sink and COW row
/// snapshots cross the worker boundary; no Screen or pane lock escapes.
#[cfg(feature = "use_serde")]
pub struct LineReadCaptureBudget {
    bytes_left: usize,
    work_left: usize,
}

#[cfg(feature = "use_serde")]
impl Default for LineReadCaptureBudget {
    fn default() -> Self {
        Self {
            bytes_left: ScreenLineRead::MAX_PAYLOAD_BYTES,
            work_left: 65_536,
        }
    }
}

#[cfg(feature = "use_serde")]
#[derive(Clone)]
pub struct LineReadFailureWitness {
    screen: ScreenCoordinateWitness,
    layout_seqno: SequenceNo,
    cold: Option<(
        Arc<dyn crate::config::ScrollbackSpillSink>,
        crate::config::ScrollbackInterval,
    )>,
    index_budget_exhausted: Arc<std::sync::atomic::AtomicBool>,
    attempted_index: bool,
    fragments: Option<Arc<ColdRowFragments>>,
}

#[cfg(feature = "use_serde")]
impl LineReadFailureWitness {
    pub fn retry_without_index(&self) -> bool {
        self.attempted_index
            && self
                .index_budget_exhausted
                .load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn matches(&self, screen: &Screen) -> bool {
        if self.retry_without_index() {
            return false;
        }
        if !screen.matches_coordinate_witness(&self.screen)
            || screen.cold_visual_seqno != self.layout_seqno
            || !screen.same_cold_fragments(&self.fragments)
        {
            return false;
        }
        let Some((before_sink, before)) = &self.cold else {
            return false;
        };
        let Some(now_sink) = screen.config.scrollback_spill_sink() else {
            return false;
        };
        if !Arc::ptr_eq(before_sink, &now_sink) {
            return false;
        }
        match (before.rows(), now_sink.try_capture_scrollback_interval()) {
            (Some(rows), crate::config::ScrollbackIntervalCapture::Ready(now)) => {
                now.rows().as_ref() == Some(&rows) && now.retains(before, rows)
            }
            _ => false,
        }
    }
}

#[cfg(feature = "use_serde")]
#[derive(Debug)]
pub struct ColdReadGeometryUnavailable;

#[cfg(feature = "use_serde")]
impl std::fmt::Display for ColdReadGeometryUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cold history requires a coherent layout index at this width")
    }
}

#[cfg(feature = "use_serde")]
impl std::error::Error for ColdReadGeometryUnavailable {}

/// A transient metadata lock conflict, rather than missing or invalid source
/// authority. Only an off-thread owner may wait and retry this refusal.
/// Nonblocking tier usage also returns this error without serialization enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColdReadMetadataBusy;

impl std::fmt::Display for ColdReadMetadataBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cold history metadata is busy")
    }
}

impl std::error::Error for ColdReadMetadataBusy {}

/// How the cold source moved since the previous observation.
#[cfg(feature = "use_serde")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColdSourceChange {
    Unchanged,
    /// Only the oldest rows left; every retained row is still retained.
    OldestEvicted,
    Changed,
}

/// The captured source interval was invalidated before historical IO began.
/// This does not classify an IO, authentication, or decoding failure as transient.
#[cfg(feature = "use_serde")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColdReadSourceChanged;

#[cfg(feature = "use_serde")]
impl std::fmt::Display for ColdReadSourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cold history source changed before reading")
    }
}

#[cfg(feature = "use_serde")]
impl std::error::Error for ColdReadSourceChanged {}

#[cfg(feature = "use_serde")]
fn validate_cold_source_before_read(
    sink: &dyn crate::config::ScrollbackSpillSink,
    captured: &crate::config::ScrollbackInterval,
    rows: Range<StableRowIndex>,
) -> anyhow::Result<()> {
    use crate::config::ScrollbackIntervalCapture;
    let captured_rows = captured
        .rows()
        .ok_or_else(|| anyhow::anyhow!("cold read captured source unavailable"))?;
    anyhow::ensure!(
        rows.start < rows.end && captured_rows.start <= rows.start && rows.end <= captured_rows.end,
        "cold read range exceeds captured source"
    );
    match sink.try_capture_scrollback_interval() {
        ScrollbackIntervalCapture::Ready(current) => {
            anyhow::ensure!(current.retains(captured, rows), ColdReadSourceChanged);
            Ok(())
        }
        ScrollbackIntervalCapture::Busy => Err(ColdReadMetadataBusy.into()),
        ScrollbackIntervalCapture::Unavailable => anyhow::bail!("cold read source unavailable"),
    }
}

#[cfg(feature = "use_serde")]
pub struct ScreenLineRead {
    witness: ScreenCoordinateWitness,
    layout_seqno: SequenceNo,
    first: StableRowIndex,
    end: StableRowIndex,
    resident_first: StableRowIndex,
    resident: Vec<Line>,
    cold: Option<(
        Arc<dyn crate::config::ScrollbackSpillSink>,
        crate::config::ScrollbackInterval,
    )>,
    hydrated: Vec<Line>,
    // Effective source lengths, captured on the hydration worker before
    // joining/reflow. No selected text is retained by selection tokens.
    selection_source_lengths: Vec<(StableRowIndex, usize)>,
    payload_bytes: usize,
    complete: bool,
    cold_context: Option<Range<StableRowIndex>>,
    rendered: Option<Vec<Line>>,
    hot_top: StableRowIndex,
    /// The first visible row when captured: rows above it were history.
    visible_top: StableRowIndex,
    known_resident_history_start: Option<StableRowIndex>,
    wrap_policy: ResizeWrapPolicy,
    layout: Option<Arc<ColdVisualLayout>>,
    logical_view: Option<(StableRowIndex, Vec<Line>)>,
    index_budget_exhausted: Arc<std::sync::atomic::AtomicBool>,
    attempted_index: bool,
    fragments: Option<Arc<ColdRowFragments>>,
    geometry: Option<ColdGeometrySnapshot>,
    wait_for_shared_geometry: bool,
    requested_physical_rows_only: bool,
}

/// A logical position in an immutable, complete backing-store group. Visual
/// row numbers and wrapping width are deliberately absent from its identity.
#[cfg(feature = "use_serde")]
#[derive(Clone)]
pub struct ColdViewportAnchor {
    sink: std::sync::Weak<dyn crate::config::ScrollbackSpillSink>,
    interval: crate::config::ScrollbackInterval,
    source: Range<StableRowIndex>,
    cells: usize,
    fragments: Option<std::sync::Weak<ColdRowFragments>>,
}

#[cfg(feature = "use_serde")]
impl ColdViewportAnchor {
    fn matches_fragments(&self, current: &Option<Arc<ColdRowFragments>>) -> bool {
        match &self.fragments {
            Some(before) => current
                .as_ref()
                .is_some_and(|current| before.as_ptr() == Arc::as_ptr(current)),
            None => current
                .as_ref()
                .is_none_or(|current| current.rows.range(self.source.clone()).next().is_none()),
        }
    }
}

/// One selection endpoint in an immutable cold source row. This
/// retains source identity and cell offsets, never decoded lines. Endpoint
/// affinity distinguishes an inclusive cell from the boundary before it.
#[cfg(feature = "use_serde")]
#[derive(Clone)]
pub struct ColdSelectionPointAnchor {
    group: ColdViewportAnchor,
    before: bool,
}

#[cfg(feature = "use_serde")]
impl std::fmt::Debug for ColdSelectionPointAnchor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ColdSelectionPointAnchor")
            .field("source", &self.group.source)
            .field("cells", &self.group.cells)
            .field("before", &self.before)
            .finish_non_exhaustive()
    }
}

/// Worker-owned coordinate preparation, never a receipt for readable text.
/// Admitted geometry can establish the complete cold mapping without loading
/// the arbitrary row used to capture its source. Displaced metadata remains
/// here until the worker releases the terminal and registration guards.
#[cfg(feature = "use_serde")]
pub struct PreparedColdLayout {
    source: ScreenLineRead,
    retired_layout: Option<Arc<ColdVisualLayout>>,
    installed: bool,
}

/// Width information belongs to immutable admitted source rows, independently
/// of the current viewport coordinates. Payload remains in the spill sink.
/// The geometry is held inline, not behind its own `Arc`: pages are what
/// snapshots share, and a per-row allocation (and its later free) cost every
/// row that scrolls into the store on the parse thread (ft-yccm0.2.1.8).
#[cfg(feature = "use_serde")]
#[derive(Debug, Clone)]
struct ColdGeometryRow {
    geometry: LineWrapGeometry,
    wrapped: bool,
}

#[cfg(feature = "use_serde")]
#[derive(Debug, Clone)]
struct ColdGeometryIndex {
    sink: Arc<dyn crate::config::ScrollbackSpillSink>,
    interval: crate::config::ScrollbackInterval,
    source: Range<StableRowIndex>,
    pages: VecDeque<Arc<ColdGeometryPage>>,
    head_skip: usize,
    geometry_bytes: usize,
    calculation: Arc<std::sync::Mutex<Option<ColdGeometryReuse>>>,
}

#[cfg(feature = "use_serde")]
#[derive(Debug)]
struct ColdGeometryPage {
    rows: Vec<ColdGeometryRow>,
    geometry_bytes: usize,
}

#[cfg(feature = "use_serde")]
#[derive(Debug)]
struct ColdGeometrySnapshot {
    source: Range<StableRowIndex>,
    pages: Vec<Arc<ColdGeometryPage>>,
    head_skip: usize,
    row_count: usize,
    calculation: Arc<std::sync::Mutex<Option<ColdGeometryReuse>>>,
}

/// Calculation sharing is not publication authority. No completed index or
/// historical payload is kept alive by this entry; every consumer must still
/// validate its captured source before installing the result.
#[cfg(feature = "use_serde")]
#[derive(Debug)]
struct ColdGeometryReuse {
    source: Range<StableRowIndex>,
    fragments: Option<Weak<ColdRowFragments>>,
    policy: ResizeWrapPolicy,
    layout: Weak<ColdVisualLayout>,
    metadata_bytes: usize,
}

#[cfg(feature = "use_serde")]
impl ColdGeometrySnapshot {
    fn rows(&self) -> impl Iterator<Item = &ColdGeometryRow> {
        self.pages
            .iter()
            .flat_map(|page| page.rows.iter())
            .skip(self.head_skip)
            .take(self.row_count)
    }
}

#[cfg(feature = "use_serde")]
impl ColdGeometryIndex {
    const PAGE_ROWS: usize = 256;

    fn append(&mut self, row: StableRowIndex, line: &Line) -> Option<()> {
        // Captured workers must never share calculation state with mutated
        // geometry, including a clone whose source later returns to old bounds.
        // The common no-reader append reuses the small allocation in place.
        if let Some(calculation) = Arc::get_mut(&mut self.calculation) {
            *calculation
                .get_mut()
                .unwrap_or_else(|error| error.into_inner()) = None;
        } else {
            self.calculation = Arc::default();
        }
        let retained = self.interval.rows()?;
        let end = row.checked_add(1)?;
        if row != self.source.end || retained.end != end || retained.start > row {
            return None;
        }
        // A newly rebuilt index may cover only a suffix of retained history.
        // Keep that incomplete-source boundary until retention catches up.
        let retained_start = retained.start.max(self.source.start);
        self.head_skip = self
            .head_skip
            .checked_add(usize::try_from(retained_start.checked_sub(self.source.start)?).ok()?)?;
        while let Some(front) = self.pages.front() {
            if self.head_skip < front.rows.len() {
                break;
            }
            self.head_skip -= front.rows.len();
            self.geometry_bytes = self.geometry_bytes.checked_sub(front.geometry_bytes)?;
            self.pages.pop_front();
        }
        self.source.start = retained_start;
        if usize::try_from(row.checked_sub(self.source.start)?).ok()?
            >= ScreenLineRead::MAX_INDEX_SOURCE_ROWS
        {
            return None;
        }
        let new_page = self
            .pages
            .back()
            .is_none_or(|page| page.rows.len() == Self::PAGE_ROWS);
        let capacity = if new_page && self.pages.len() == self.pages.capacity() {
            self.pages.capacity().max(1).checked_mul(2)?
        } else {
            self.pages.capacity()
        };
        let peak_capacity = if capacity > self.pages.capacity() {
            capacity.checked_add(self.pages.capacity())?
        } else {
            capacity
        };
        // Charge full page capacity, including a retained partial head. A
        // snapshot shares sealed pages; appending only copies a bounded tail.
        let page_bytes = std::mem::size_of::<ColdGeometryPage>()
            + 2 * std::mem::size_of::<usize>()
            + Self::PAGE_ROWS * std::mem::size_of::<ColdGeometryRow>();
        let overhead = peak_capacity
            .checked_mul(std::mem::size_of::<Arc<ColdGeometryPage>>())?
            .checked_add((self.pages.len() + 1).checked_mul(page_bytes)?)?
            .checked_add(std::mem::size_of::<Self>())?
            .checked_add(std::mem::size_of::<
                std::sync::Mutex<Option<ColdGeometryReuse>>,
            >())?
            // Weak references release payloads but retain their Arc allocation
            // headers, including space for the already-dropped value.
            .checked_add(std::mem::size_of::<ColdVisualLayout>())?
            .checked_add(std::mem::size_of::<ColdRowFragments>())?
            .checked_add(4 * std::mem::size_of::<usize>())?
            .checked_add(2 * std::mem::size_of::<usize>())?
            .checked_add(2 * std::mem::size_of::<usize>())?;
        let available = ScreenLineRead::MAX_INDEX_METADATA_BYTES
            .checked_sub(overhead)?
            .checked_sub(self.geometry_bytes)?;
        let geometry = LineWrapGeometry::capture(line, available)?;
        // Pending rows can still use clustered storage; durable rows have
        // passed through cell serialization. Admission must certify the same
        // widths in either representation, even for a one-row logical group.
        if !geometry.supports_join() {
            return None;
        }
        // The row's slot in its page, inline struct included, is charged
        // with the page; the row adds only its width buffer.
        let bytes = geometry
            .retained_bytes()
            .checked_sub(std::mem::size_of::<LineWrapGeometry>())?;
        if bytes > available {
            return None;
        }
        if capacity > self.pages.capacity() {
            self.pages
                .try_reserve_exact(capacity - self.pages.len())
                .ok()?;
            if self.pages.capacity() > capacity {
                return None;
            }
        }
        if new_page || Arc::get_mut(self.pages.back_mut()?).is_none() {
            let mut rows = Vec::new();
            rows.try_reserve_exact(Self::PAGE_ROWS).ok()?;
            if rows.capacity() > Self::PAGE_ROWS {
                return None;
            }
            let geometry_bytes = if new_page {
                0
            } else {
                let tail = self.pages.back()?;
                rows.extend(tail.rows.iter().cloned());
                tail.geometry_bytes
            };
            let page = Arc::new(ColdGeometryPage {
                rows,
                geometry_bytes,
            });
            if new_page {
                self.pages.push_back(page);
            } else {
                *self.pages.back_mut()? = page;
            }
        }
        let tail = Arc::get_mut(self.pages.back_mut()?)?;
        self.geometry_bytes = self.geometry_bytes.checked_add(bytes)?;
        tail.geometry_bytes = tail.geometry_bytes.checked_add(bytes)?;
        tail.rows.push(ColdGeometryRow {
            geometry,
            wrapped: line.last_cell_was_wrapped(),
        });
        self.source.end = end;
        Some(())
    }
}

/// Visual coordinates never replace authenticated backing-store row keys.
/// Canonical entries describe complete reflowed logical groups. StoredPhysical
/// entries preserve admitted physical rows, including a clipped first group or
/// a last group that continues across the resident frontier.
/// Only compact metadata is retained by Screen; decoded cells remain worker
/// owned and are retired by the read consumer.
#[cfg(feature = "use_serde")]
#[derive(Debug)]
struct ColdVisualLayout {
    kind: ColdVisualLayoutKind,
    source: Range<StableRowIndex>,
    visual: Range<StableRowIndex>,
    resident_frontier: StableRowIndex,
    groups: Vec<(Range<StableRowIndex>, Range<StableRowIndex>)>,
    witness: ScreenCoordinateWitness,
    interval: crate::config::ScrollbackInterval,
}

#[cfg(feature = "use_serde")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColdVisualLayoutKind {
    Canonical,
    StoredPhysical { open_tail: bool },
}

#[cfg(feature = "use_serde")]
impl ColdVisualLayout {
    fn viewport_anchor_group(&self, anchor: &ColdViewportAnchor) -> Option<Range<StableRowIndex>> {
        let index = self
            .groups
            .partition_point(|(source, _)| source.end <= anchor.source.start);
        let (source, visual) = self.groups.get(index)?;
        (source == &anchor.source).then(|| visual.clone())
    }

    fn stored_physical(&self) -> bool {
        matches!(self.kind, ColdVisualLayoutKind::StoredPhysical { .. })
    }

    fn extends(&self, before: &Self) -> bool {
        self.source.start == before.source.start
            && self.visual.start == before.visual.start
            && self.source.end >= before.source.end
            && self.stored_physical() == before.stored_physical()
            && (self.stored_physical() || self.groups.starts_with(&before.groups))
    }
}

/// Append metadata captured before Screen relinquishes the exact physical row.
/// No decoded cells or per-spill copy of the complete index is retained here.
#[cfg(feature = "use_serde")]
#[derive(Debug, Clone)]
struct StoredPhysicalLayout {
    sink: Arc<dyn crate::config::ScrollbackSpillSink>,
    interval: crate::config::ScrollbackInterval,
    witness: ScreenCoordinateWitness,
    source: Range<StableRowIndex>,
    groups: VecDeque<Range<StableRowIndex>>,
    open_tail: bool,
}

#[cfg(feature = "use_serde")]
impl StoredPhysicalLayout {
    // Bound both the builder allocation and its frozen range-pair snapshot.
    const MAX_GROUPS: usize = (ScreenLineRead::MAX_INDEX_METADATA_BYTES
        - std::mem::size_of::<Self>()
        - std::mem::size_of::<ColdVisualLayout>()
        - 2 * std::mem::size_of::<usize>())
        / (3 * std::mem::size_of::<Range<StableRowIndex>>());

    fn append(&mut self, row: StableRowIndex, line: &Line) -> bool {
        let Some(end) = row.checked_add(1) else {
            return false;
        };
        let Some(retained) = self.interval.rows() else {
            return false;
        };
        while self
            .groups
            .front()
            .is_some_and(|group| group.end <= retained.start)
        {
            self.groups.pop_front();
        }
        if let Some(first) = self.groups.front_mut() {
            first.start = first.start.max(retained.start);
        }
        if self.open_tail && !self.groups.is_empty() {
            self.groups.back_mut().unwrap().end = end;
        } else {
            if self.groups.len() >= Self::MAX_GROUPS {
                return false;
            }
            if self.groups.len() == self.groups.capacity() {
                let capacity = self
                    .groups
                    .capacity()
                    .max(32)
                    .saturating_mul(2)
                    .min(Self::MAX_GROUPS);
                if self
                    .groups
                    .try_reserve_exact(capacity - self.groups.len())
                    .is_err()
                    || self.groups.capacity() > Self::MAX_GROUPS
                {
                    return false;
                }
            }
            self.groups.push_back(row..end);
        }
        self.source.start = self.source.start.max(retained.start);
        self.source.end = end;
        self.open_tail = line.last_cell_was_wrapped();
        true
    }
}

#[cfg(feature = "use_serde")]
#[derive(Debug, Clone)]
pub(crate) struct ColdRowFragments {
    pub(crate) sink: Arc<dyn crate::config::ScrollbackSpillSink>,
    pub(crate) interval: crate::config::ScrollbackInterval,
    pub(crate) rows: Arc<BTreeMap<StableRowIndex, Line>>,
    pub(crate) aligned_frontier: StableRowIndex,
    pub(crate) aligned_source_start: StableRowIndex,
    pub(crate) cols: usize,
    pub(crate) dpi: u32,
    pub(crate) policy: ResizeWrapPolicy,
}

#[cfg(feature = "use_serde")]
impl ColdRowFragments {
    fn alignment_retained(&self, interval: &crate::config::ScrollbackInterval) -> bool {
        interval.rows().is_some_and(|rows| {
            rows.start <= self.aligned_source_start && rows.end >= self.aligned_frontier
        })
    }
    fn aligned_at(
        &self,
        frontier: StableRowIndex,
        cols: usize,
        dpi: u32,
        policy: ResizeWrapPolicy,
    ) -> bool {
        self.aligned_frontier == frontier
            && self.cols == cols
            && self.dpi == dpi
            && self.policy == policy
    }
}

/// Off-lock preparation for a complete logical group crossing the cold/hot
/// frontier. Stored keys and the resident row count never change. Displaced
/// allocations remain in this owner until its worker retires it.
#[cfg(feature = "use_serde")]
#[derive(Debug)]
pub struct ColdSeamReflow {
    witness: ScreenCoordinateWitness,
    sink: Arc<dyn crate::config::ScrollbackSpillSink>,
    interval: crate::config::ScrollbackInterval,
    frontier: StableRowIndex,
    resident: Vec<Line>,
    previous: Option<Arc<ColdRowFragments>>,
    policy: ResizeWrapPolicy,
    replacement: Option<(Arc<ColdRowFragments>, Vec<Line>)>,
    selection_source_lengths: Vec<usize>,
    source: Option<Range<StableRowIndex>>,
    retired_layout: Option<Arc<ColdVisualLayout>>,
    pub(crate) cursor: Option<ColdSeamCursor>,
}

#[cfg(feature = "use_serde")]
#[derive(Debug)]
pub(crate) struct ColdSeamCursor {
    pub before: CursorPosition,
    /// A wrap was pending at the cursor (ft-3e1yj).
    pub pending_wrap: bool,
    /// The insertion point's column in `physical_row`: the cursor's, or with
    /// a wrap pending, just past the row's last cell.
    pub insertion_x: usize,
    pub physical_row: usize,
    pub after: Option<(usize, usize, bool)>,
}

#[cfg(feature = "use_serde")]
#[derive(Debug)]
pub struct ColdReadPayloadLimit;

#[cfg(feature = "use_serde")]
impl std::fmt::Display for ColdReadPayloadLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cold read payload limit")
    }
}

#[cfg(feature = "use_serde")]
impl std::error::Error for ColdReadPayloadLimit {}

#[cfg(feature = "use_serde")]
struct ColdReadCharge {
    used: usize,
    limit: usize,
    index_failure: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Image allocations already charged to this read, each held until the
    /// read ends: a row dropped mid-read (the index pass keeps none) would
    /// otherwise free its image, and a later image at the same address
    /// would pass as charged.
    images: HashMap<usize, Arc<frankenterm_cell::image::ImageData>>,
}

#[cfg(feature = "use_serde")]
impl ColdReadCharge {
    fn line_with_fragment(
        &mut self,
        fragments: Option<&ColdRowFragments>,
        row: StableRowIndex,
        original: Line,
    ) -> anyhow::Result<Line> {
        self.serialize_line(&original)?;
        match fragments.and_then(|fragments| fragments.rows.get(&row)) {
            Some(replacement) => {
                self.serialize_line(replacement)?;
                Ok(replacement.clone())
            }
            None => Ok(original),
        }
    }

    /// Charge one line: its serialized form, plus each image allocation it
    /// holds once per read. Serializing an image cell writes its whole image,
    /// so a durable image row (every cell of a 0.5 MB picture names it)
    /// charged ~100 MB a row and every read that touched one failed with
    /// `ColdReadPayloadLimit`. The image bytes a read holds are its distinct
    /// allocations; the rows are charged without them, plus each cell's own
    /// placement.
    fn serialize_line(&mut self, line: &Line) -> anyhow::Result<()> {
        if !line.has_image_attachments() {
            return self.serialize_plain_line(line);
        }
        let limit = |error: std::io::Error| anyhow::Error::new(error).context(ColdReadPayloadLimit);
        let mut stripped = line.clone();
        for cell in stripped.cells_mut_for_attr_changes_only() {
            let Some(images) = cell.attrs().images() else {
                continue;
            };
            for image in images {
                self.charge(std::mem::size_of::<frankenterm_cell::image::ImageCell>())
                    .map_err(limit)?;
                let data = image.image_data();
                let key = Arc::as_ptr(data) as usize;
                if !self.images.contains_key(&key) {
                    self.charge(data.len()).map_err(limit)?;
                    self.images.insert(key, Arc::clone(data));
                }
            }
            cell.attrs_mut().clear_images();
        }
        self.serialize_plain_line(&stripped)
    }

    fn charge(&mut self, bytes: usize) -> std::io::Result<()> {
        self.used = self
            .used
            .checked_add(bytes)
            .filter(|n| *n <= self.limit)
            .ok_or_else(|| {
                if let Some(failed) = &self.index_failure {
                    failed.store(true, std::sync::atomic::Ordering::Release);
                }
                std::io::Error::other(ColdReadPayloadLimit)
            })?;
        Ok(())
    }

    fn serialize_plain_line(&mut self, line: &Line) -> anyhow::Result<()> {
        serde_json::to_writer(self, line).map_err(|error| {
            // This writer performs no IO: its only IO error is its byte cap.
            // Preserve a typed context explicitly; serde_json and io::Error
            // may forward source() past the custom writer error itself.
            if error.is_io() {
                anyhow::Error::new(error).context(ColdReadPayloadLimit)
            } else {
                error.into()
            }
        })
    }
}

#[cfg(feature = "use_serde")]
impl std::io::Write for ColdReadCharge {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.charge(bytes.len())?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "use_serde")]
fn cold_row_with_fragment(
    fragments: Option<&ColdRowFragments>,
    row: StableRowIndex,
    original: Line,
) -> Line {
    fragments
        .and_then(|fragments| fragments.rows.get(&row))
        .cloned()
        .unwrap_or(original)
}

#[cfg(feature = "use_serde")]
impl ColdSeamReflow {
    pub fn is_ready(&self) -> bool {
        self.replacement.is_some()
    }

    pub fn hydrate(mut self, cancelled: impl Fn() -> bool) -> anyhow::Result<Self> {
        anyhow::ensure!(self.replacement.is_none(), "cold seam already prepared");
        let profile_start =
            log::log_enabled!(target: "frankenterm_term::screen::reflow_profile", log::Level::Debug)
                .then(Instant::now);
        let retained = self
            .interval
            .rows()
            .ok_or_else(|| anyhow::anyhow!("cold seam unavailable"))?;
        let mut charge = ColdReadCharge {
            used: 0,
            limit: ScreenLineRead::MAX_PAYLOAD_BYTES,
            index_failure: None,
            images: Default::default(),
        };
        // A completed seam already owns every replacement row and its exact
        // logical-group boundary. If that complete source is still retained at
        // the same frontier, rereading the immutable spill rows only to replace
        // them again performs unnecessary storage/decode work on every resize.
        // A changed frontier, lineage, or incomplete fragment set uses the
        // ordinary storage path. Publication still revalidates the live source
        // interval, coordinate witness, resident rows and fragment identity.
        let fragment_start = self.previous.as_ref().and_then(|previous| {
            let start = previous.aligned_source_start;
            let count = self.frontier.checked_sub(start)?;
            let count = usize::try_from(count).ok()?;
            if count == 0
                || count >= ScreenLineRead::MAX_ROWS
                || previous.aligned_frontier != self.frontier
                || !Arc::ptr_eq(&previous.sink, &self.sink)
                || !self
                    .interval
                    .retains(&previous.interval, start..self.frontier)
            {
                return None;
            }
            let complete = previous.rows.range(start..self.frontier).try_fold(
                0usize,
                |offset, (&key, line)| {
                    (key == start + offset as StableRowIndex && line.last_cell_was_wrapped())
                        .then_some(offset + 1)
                },
            );
            (complete == Some(count)).then_some(start)
        });
        let mut rows = VecDeque::new();
        let mut first = self.frontier;
        while first > fragment_start.unwrap_or(retained.start) {
            anyhow::ensure!(!cancelled(), "cold seam cancelled");
            anyhow::ensure!(
                rows.len() + self.resident.len() < ScreenLineRead::MAX_ROWS,
                "cold seam row limit"
            );
            let key = first - 1;
            let line = if fragment_start.is_some() {
                let fragment = self
                    .previous
                    .as_ref()
                    .and_then(|previous| previous.rows.get(&key))
                    .ok_or_else(|| anyhow::anyhow!("cold seam fragment unavailable"))?;
                charge.serialize_line(fragment)?;
                fragment.clone()
            } else {
                let mut batch = self.sink.load_scrollback_lines(key..first);
                anyhow::ensure!(batch.len() == 1, "cold seam source unavailable");
                let original = batch
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("cold seam source unavailable"))?;
                charge.line_with_fragment(self.previous.as_deref(), key, original)?
            };
            if !line.last_cell_was_wrapped() {
                if rows.is_empty() {
                    return Ok(self);
                }
                break;
            }
            rows.push_front(line);
            first = key;
        }
        if rows.is_empty() {
            return Ok(self);
        }
        let cursor_offset = if let Some(cursor) = &self.cursor {
            anyhow::ensure!(
                cursor.physical_row < self.resident.len(),
                "cold seam cursor outside source"
            );
            let prefix = rows
                .iter()
                .chain(&self.resident[..cursor.physical_row])
                .try_fold(0usize, |sum, line| sum.checked_add(line.len()))
                .ok_or_else(|| anyhow::anyhow!("cold seam cursor offset overflow"))?;
            Some(
                prefix
                    .checked_add(cursor.insertion_x)
                    .ok_or_else(|| anyhow::anyhow!("cold seam cursor offset overflow"))?,
            )
        } else {
            None
        };
        let load_elapsed = profile_start.map(|start| start.elapsed());
        let mut logical: Option<Line> = None;
        let mut cells = 0usize;
        for source in rows.iter().chain(&self.resident) {
            anyhow::ensure!(!cancelled(), "cold seam cancelled");
            anyhow::ensure!(
                !source.has_image_attachments(),
                "cold seam mutable image source"
            );
            cells = cells
                .checked_add(source.len())
                .ok_or_else(|| anyhow::anyhow!("cold seam cell overflow"))?;
            anyhow::ensure!(
                cells <= ScreenLineRead::MAX_PAYLOAD_BYTES / std::mem::size_of::<Cell>(),
                "cold seam cell limit"
            );
            charge.serialize_line(source)?;
            let mut line = source.clone();
            let seqno = line.current_seqno();
            line.set_last_cell_was_wrapped(false, seqno);
            if let Some(logical) = &mut logical {
                logical.append_line(line, logical.current_seqno().max(seqno));
            } else {
                logical = Some(line);
            }
        }
        let logical = logical.ok_or_else(|| anyhow::anyhow!("cold seam empty context"))?;
        let join_elapsed = profile_start.map(|start| start.elapsed());
        let seqno = logical.current_seqno();
        let (mut wrapped, _) = Screen::wrap_single_logical_line_for_resize(
            logical,
            self.witness.cols,
            seqno,
            self.policy,
            &mut LineWrapWidthPrefixScratch::default(),
        );
        anyhow::ensure!(
            wrapped.len() >= self.resident.len() && wrapped.len() <= ScreenLineRead::MAX_ROWS,
            "cold seam resident geometry unavailable"
        );
        if let Some(mut remaining) = cursor_offset {
            let resident_start = wrapped.len() - self.resident.len();
            let mut mapped = None;
            for (row, line) in wrapped.iter().enumerate() {
                if remaining < line.len() || row + 1 == wrapped.len() {
                    // An insertion point just past a full final row is the
                    // terminal's delayed-wrap state, not an out-of-range
                    // cursor or permission to overwrite its final grapheme.
                    let pending_wrap = remaining == self.witness.cols
                        && remaining == line.len()
                        && row + 1 == wrapped.len();
                    let column = if pending_wrap {
                        line.visible_cells()
                            .last()
                            .map(|cell| cell.cell_index())
                            .unwrap_or(remaining)
                    } else {
                        remaining
                    };
                    mapped = row
                        .checked_sub(resident_start)
                        .map(|row| (column, row, pending_wrap));
                    break;
                }
                remaining -= line.len();
            }
            anyhow::ensure!(
                mapped.is_some_and(|(column, _, _)| column < self.witness.cols),
                "cold seam cursor cannot remain resident: mapped={mapped:?} cols={} offset={cursor_offset:?} rows={} resident={}",
                self.witness.cols, wrapped.len(), self.resident.len()
            );
            if let Some(cursor) = &mut self.cursor {
                cursor.after = mapped;
            }
        }
        for line in &mut wrapped {
            let _ = line.cells_mut_for_attr_changes_only();
            charge.serialize_line(line)?;
        }
        let replacement_resident = wrapped.split_off(wrapped.len() - self.resident.len());
        anyhow::ensure!(
            !wrapped.is_empty(),
            "cold seam requires zero-cell continuation support"
        );
        let mut prefix = wrapped.first().cloned().unwrap_or_else(|| Line::new(seqno));
        prefix.set_last_cell_was_wrapped(false, seqno);
        for line in wrapped.iter().skip(1) {
            let mut line = line.clone();
            line.set_last_cell_was_wrapped(false, seqno);
            prefix.append_line(line, seqno);
        }
        // Every cold consumer derives the prefix rows from the published cold
        // text alone (an incomplete-prefix wrap), so that wrap IS the prefix
        // geometry. The paragraph-global DP planner can break the prefix
        // differently while it also sees the resident suffix (the prefix's
        // last row is then a middle row, not the slack-exempt final row), and
        // since bounded DP covers long paragraphs (2c417db7b) that is common.
        // Refusing left the seam unsettled and failed the whole cold resize
        // preparation (ft-4w698). Instead the seam is a forced break: the
        // cold prefix keeps its own geometry, the resident rows keep the full
        // plan's tail, which starts at the same text offset, and every
        // consumer still sees one geometry. Empty prefixes occupy zero rows.
        if !wrapped.is_empty() {
            let independent = Screen::wrap_cold_logical_line(
                prefix.clone(),
                self.witness.cols,
                seqno,
                self.policy,
                true,
                ScreenLineRead::MAX_ROWS,
            )
            .ok_or_else(|| anyhow::anyhow!("cold seam prefix row limit"))?;
            if independent != wrapped {
                log::debug!(
                    target: "frankenterm_term::screen::reflow_profile",
                    "cold_seam_prefix_break frontier={} cols={} paragraph_prefix_rows={} cold_prefix_rows={}",
                    self.frontier,
                    self.witness.cols,
                    wrapped.len(),
                    independent.len(),
                );
            }
        }
        let wrap_elapsed = profile_start.map(|start| start.elapsed());
        let mut replacements = BTreeMap::new();
        if let Some(previous) = &self.previous {
            for (key, line) in previous.rows.range(retained.clone()) {
                anyhow::ensure!(!cancelled(), "cold seam cancelled");
                charge.serialize_line(line)?;
                replacements.insert(*key, line.clone());
            }
        }
        for (index, original) in rows.iter().enumerate() {
            let take = if index + 1 == rows.len() {
                prefix.len()
            } else {
                original.len().min(prefix.len())
            };
            // Empty Lines cannot retain WRAPPED without fabricating a space.
            anyhow::ensure!(
                take > 0,
                "cold seam requires zero-cell continuation support"
            );
            let remainder = prefix.split_off(take, seqno);
            prefix.set_last_cell_was_wrapped(true, seqno);
            let _ = prefix.cells_mut_for_attr_changes_only();
            charge.serialize_line(&prefix)?;
            replacements.insert(first + index as StableRowIndex, prefix);
            prefix = remainder;
        }
        anyhow::ensure!(
            replacements.len() <= ScreenLineRead::MAX_ROWS,
            "cold seam fragment row limit"
        );
        anyhow::ensure!(!cancelled(), "cold seam cancelled");
        self.source = Some(first..self.frontier);
        charge.used = rows
            .len()
            .checked_mul(std::mem::size_of::<usize>())
            .and_then(|bytes| charge.used.checked_add(bytes))
            .filter(|used| *used <= charge.limit)
            .ok_or(ColdReadPayloadLimit)?;
        self.selection_source_lengths = rows.iter().map(Line::len).collect();
        self.replacement = Some((
            Arc::new(ColdRowFragments {
                sink: Arc::clone(&self.sink),
                interval: self.interval.clone(),
                rows: Arc::new(replacements),
                aligned_frontier: self.frontier,
                aligned_source_start: first,
                cols: self.witness.cols,
                dpi: self.witness.dpi,
                policy: self.policy,
            }),
            replacement_resident,
        ));
        if let (Some(start), Some(load), Some(join), Some(wrap)) =
            (profile_start, load_elapsed, join_elapsed, wrap_elapsed)
        {
            let total = start.elapsed();
            log::debug!(
                target: "frankenterm_term::screen::reflow_profile",
                "cold_seam_stages frontier={} cols={} source_rows={} resident_rows={} reused_fragments={} load_us={} join_us={} wrap_us={} fragments_us={} total_us={}",
                self.frontier,
                self.witness.cols,
                rows.len(),
                self.resident.len(),
                fragment_start.is_some(),
                load.as_micros(),
                join.saturating_sub(load).as_micros(),
                wrap.saturating_sub(join).as_micros(),
                total.saturating_sub(wrap).as_micros(),
                total.as_micros(),
            );
        }
        Ok(self)
    }
}

/// One exact previous paragraph, scoped to one width/policy and one captured
/// read. Equal compact widths avoid rehashing every width as a usize and
/// locking/cloning the process-wide wrap-plan cache for repeated geometry.
/// Text and attributes are deliberately absent; all join certificates, trim
/// boundaries and physical lengths participate in LineWrapGeometry equality.
#[cfg(feature = "use_serde")]
struct ColdGeometryRowCounts {
    previous: Option<(LineWrapGeometry, usize)>,
    cols: usize,
    cost_model: MonospaceKpCostModel,
    plans: usize,
    reuses: usize,
}

#[cfg(feature = "use_serde")]
impl ColdGeometryRowCounts {
    fn new(cols: usize, cost_model: MonospaceKpCostModel) -> Self {
        Self {
            previous: None,
            cols,
            cost_model,
            plans: 0,
            reuses: 0,
        }
    }

    fn retained_bytes(&self) -> usize {
        self.previous
            .as_ref()
            .map_or(0, |(g, _)| g.retained_bytes())
    }

    /// Charge the optional previous paragraph beside the next allocation's
    /// peak. Evict before allocation when necessary; reuse must never turn an
    /// otherwise admitted baseline operation into a budget refusal.
    fn reserve(&mut self, budget: usize, peak: Option<usize>) -> usize {
        if peak
            .and_then(|bytes| bytes.checked_add(self.retained_bytes()))
            .is_none_or(|bytes| bytes > budget)
        {
            self.previous = None;
        }
        budget.saturating_sub(self.retained_bytes())
    }

    fn count(
        &mut self,
        logical: LineWrapGeometry,
        scratch: &mut LineWrapWidthPrefixScratch,
        budget: usize,
    ) -> Option<usize> {
        let planning_budget = budget.checked_sub(logical.retained_bytes())?;
        // Keep the baseline planner admission even on a reuse. The previous
        // paragraph is retired before any planning allocation, and the newly
        // completed paragraph moves into its place without another clone.
        if logical.planning_bytes_upper_bound(self.cols, self.cost_model, scratch)?
            > planning_budget
        {
            return None;
        }
        let reused = self
            .previous
            .as_ref()
            .filter(|(before, _)| *before == logical)
            .map(|(_, count)| *count);
        self.previous = None;
        let count = if let Some(count) = reused {
            self.reuses += 1;
            #[cfg(test)]
            COLD_GEOMETRY_COUNT_REUSES.with(|n| n.set(n.get() + 1));
            count
        } else {
            self.plans += 1;
            logical.row_count(self.cols, self.cost_model, scratch)
        };
        self.previous = Some((logical, count));
        Some(count)
    }
}

#[cfg(feature = "use_serde")]
impl ScreenLineRead {
    pub const MAX_ROWS: usize = 16_384;
    pub const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
    const MAX_INDEX_SOURCE_ROWS: usize = 1_000_000;
    const MAX_INDEX_METADATA_BYTES: usize = 16 * 1024 * 1024;
    const MAX_INDEX_SOURCE_BYTES: usize = 512 * 1024 * 1024;
    const MAX_INDEX_CELL_VISITS: usize = 64 * 1024 * 1024;

    /// Plan coordinates from admitted widths without opening historical text.
    /// An uncertified join or exhausted metadata budget keeps the payload
    /// planner available; it never publishes a partial geometry index.
    fn geometry_cold_layout(
        &self,
        limit: usize,
        cancelled: &impl Fn() -> bool,
    ) -> anyhow::Result<Option<(Arc<ColdVisualLayout>, usize)>> {
        let Some(snapshot) = &self.geometry else {
            return Ok(None);
        };
        // Owned hydration/preparation workers may wait without terminal/GUI
        // locks. The legacy synchronous consumer explicitly disables waiting
        // and retains its independent calculation if another owner is busy.
        let mut calculation = loop {
            anyhow::ensure!(!cancelled(), "cold geometry index cancelled");
            match snapshot.calculation.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if !self.wait_for_shared_geometry {
                        return self.compute_geometry_cold_layout(limit, cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        if let (Some(previous), Some((_, interval))) = (calculation.as_ref(), &self.cold) {
            let same_fragments = match (&previous.fragments, &self.fragments) {
                (None, None) => true,
                (Some(before), Some(now)) => before.ptr_eq(&Arc::downgrade(now)),
                _ => false,
            };
            if previous.source == snapshot.source
                && previous.policy == self.wrap_policy
                && same_fragments
                && previous.metadata_bytes < limit.min(Self::MAX_INDEX_METADATA_BYTES)
            {
                if let Some(layout) = previous.layout.upgrade() {
                    if Arc::ptr_eq(&layout.witness.identity, &self.witness.identity)
                        && layout.witness.rows == self.witness.rows
                        && layout.witness.cols == self.witness.cols
                        && layout.witness.dpi == self.witness.dpi
                        && layout.resident_frontier == self.hot_top
                        && interval.retains(&layout.interval, snapshot.source.clone())
                    {
                        anyhow::ensure!(
                            layout.source.end == self.hot_top || self.end <= layout.source.end,
                            ColdReadGeometryUnavailable
                        );
                        anyhow::ensure!(!cancelled(), "cold geometry index cancelled");
                        log::debug!(target: "frankenterm_term::screen::reflow_profile",
                            "cold_geometry_shared cols={} source_rows={} groups={}",
                            self.witness.cols, snapshot.row_count, layout.groups.len());
                        return Ok(Some((layout, previous.metadata_bytes)));
                    }
                }
            }
        }
        let result = self.compute_geometry_cold_layout(limit, cancelled)?;
        if let Some((layout, metadata_bytes)) = &result {
            *calculation = Some(ColdGeometryReuse {
                source: snapshot.source.clone(),
                fragments: self.fragments.as_ref().map(Arc::downgrade),
                policy: self.wrap_policy,
                layout: Arc::downgrade(layout),
                metadata_bytes: *metadata_bytes,
            });
        }
        Ok(result)
    }

    fn compute_geometry_cold_layout(
        &self,
        limit: usize,
        cancelled: &impl Fn() -> bool,
    ) -> anyhow::Result<Option<(Arc<ColdVisualLayout>, usize)>> {
        let profile_start =
            log::log_enabled!(target: "frankenterm_term::screen::reflow_profile", log::Level::Debug)
                .then(Instant::now);
        let Some(snapshot) = &self.geometry else {
            return Ok(None);
        };
        let Some((_, interval)) = &self.cold else {
            return Ok(None);
        };
        let header_bytes =
            std::mem::size_of::<ColdVisualLayout>() + 2 * std::mem::size_of::<usize>();
        let entry_bytes = std::mem::size_of::<(Range<StableRowIndex>, Range<StableRowIndex>)>();
        let Some(maximum_bytes) = snapshot
            .row_count
            .checked_mul(entry_bytes)
            .and_then(|bytes| bytes.checked_add(header_bytes))
        else {
            return Ok(None);
        };
        if maximum_bytes >= limit.min(Self::MAX_INDEX_METADATA_BYTES) {
            return Ok(None);
        }
        let mut groups = Vec::new();
        if groups.try_reserve_exact(snapshot.row_count).is_err() {
            return Ok(None);
        }
        let metadata_bytes = header_bytes + groups.capacity() * entry_bytes;
        if metadata_bytes >= limit.min(Self::MAX_INDEX_METADATA_BYTES) {
            return Ok(None);
        }
        let Some(group_budget) = limit.checked_sub(metadata_bytes) else {
            return Ok(None);
        };
        let aligned_seam = self.fragments.as_ref().is_some_and(|fragments| {
            fragments.alignment_retained(interval)
                && fragments.aligned_at(
                    self.hot_top,
                    self.witness.cols,
                    self.witness.dpi,
                    self.wrap_policy,
                )
        });
        let mut group: Option<LineWrapGeometry> = None;
        let mut group_start = snapshot.source.start;
        let mut source_end = self.hot_top;
        let mut visual_rows: StableRowIndex = 0;
        let mut cell_visits = 0usize;
        let mut scratch = LineWrapWidthPrefixScratch::default();
        let mut counts =
            ColdGeometryRowCounts::new(self.witness.cols, self.wrap_policy.kp_cost_model);
        for (offset, captured) in snapshot.rows().enumerate() {
            anyhow::ensure!(!cancelled(), "cold geometry index cancelled");
            let scratch_bytes = scratch
                .capacity()
                .checked_mul(std::mem::size_of::<u128>())
                .ok_or_else(|| anyhow::anyhow!("cold geometry scratch overflow"))?;
            let Some(geometry_budget) = group_budget.checked_sub(scratch_bytes) else {
                return Ok(None);
            };
            let row = snapshot.source.start + StableRowIndex::try_from(offset)?;
            let replacement = self
                .fragments
                .as_ref()
                .and_then(|fragments| fragments.rows.get(&row));
            // Append may retain both the old and replacement width buffers.
            // This conservative peak is only for optional-cache eviction; the
            // original capture/append admission below remains authoritative.
            let peak = if replacement.is_some() {
                None // replacement capture has its own temporary text budget
            } else if let Some(logical) = &group {
                logical
                    .retained_bytes()
                    .checked_mul(2)
                    .and_then(|bytes| bytes.checked_add(captured.geometry.retained_bytes()))
            } else {
                Some(captured.geometry.retained_bytes())
            };
            let geometry_budget = counts.reserve(geometry_budget, peak);
            let replacement_geometry;
            let (geometry, wrapped) = if let Some(line) = replacement {
                let available = geometry_budget
                    .saturating_sub(group.as_ref().map_or(0, LineWrapGeometry::retained_bytes));
                let Some(rebuilt) = LineWrapGeometry::capture(line, available) else {
                    return Ok(None);
                };
                if !rebuilt.supports_join() {
                    return Ok(None);
                }
                replacement_geometry = rebuilt;
                (&replacement_geometry, line.last_cell_was_wrapped())
            } else {
                (&captured.geometry, captured.wrapped)
            };
            cell_visits = match cell_visits.checked_add(geometry.physical_len().max(1)) {
                Some(visits) if visits <= Self::MAX_INDEX_CELL_VISITS => visits,
                _ => return Ok(None),
            };
            if let Some(logical) = &mut group {
                let available = geometry_budget.saturating_sub(if replacement.is_some() {
                    geometry.retained_bytes()
                } else {
                    0
                });
                if !logical.append(geometry, available) {
                    return Ok(None);
                }
            } else {
                let required = geometry
                    .retained_bytes()
                    .checked_mul(if replacement.is_some() { 2 } else { 1 });
                if required.is_none_or(|bytes| bytes > geometry_budget) {
                    return Ok(None);
                }
                group = Some(geometry.clone());
            }
            let end = row
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("cold geometry source overflow"))?;
            if end.saturating_sub(group_start) as usize > Self::MAX_ROWS {
                return Ok(None);
            }
            if wrapped && !(end == self.hot_top && aligned_seam) {
                continue;
            }
            let mut logical = group.take().expect("current row created its logical group");
            // Match the text-bearing planner without loading cold cells.
            // Spaces preserve insertion offsets even in all-space paragraphs
            // and incomplete prefixes continuing in resident rows.
            logical.preserve_trailing_spaces();
            let count =
                if wrapped && end == self.hot_top && aligned_seam && logical.physical_len() == 0 {
                    0
                } else {
                    let transient_bytes = if replacement.is_some() {
                        geometry.retained_bytes()
                    } else {
                        0
                    };
                    let Some(planning_budget) = group_budget.checked_sub(transient_bytes) else {
                        return Ok(None);
                    };
                    let Some(count) = counts.count(logical, &mut scratch, planning_budget) else {
                        return Ok(None);
                    };
                    count
                };
            if count > Self::MAX_ROWS {
                return Ok(None);
            }
            let next_visual = visual_rows
                .checked_add(StableRowIndex::try_from(count)?)
                .ok_or_else(|| anyhow::anyhow!("cold geometry visual overflow"))?;
            groups.push((group_start..end, visual_rows..next_visual));
            visual_rows = next_visual;
            group_start = end;
        }
        if group.is_some() {
            source_end = group_start;
            anyhow::ensure!(self.end <= source_end, ColdReadGeometryUnavailable);
        }
        let visual_first = source_end
            .checked_sub(visual_rows)
            .ok_or_else(|| anyhow::anyhow!("cold geometry origin overflow"))?;
        for (_, visual) in &mut groups {
            anyhow::ensure!(!cancelled(), "cold geometry index cancelled");
            visual.start = visual
                .start
                .checked_add(visual_first)
                .ok_or_else(|| anyhow::anyhow!("cold geometry coordinate overflow"))?;
            visual.end = visual
                .end
                .checked_add(visual_first)
                .ok_or_else(|| anyhow::anyhow!("cold geometry coordinate overflow"))?;
        }
        anyhow::ensure!(!cancelled(), "cold geometry index cancelled");
        debug!(
            "cold_geometry_counts plans={} reuses={}",
            counts.plans, counts.reuses
        );
        if let Some(start) = profile_start {
            log::debug!(
                target: "frankenterm_term::screen::reflow_profile",
                "cold_geometry_stages cols={} source_rows={} groups={} plans={} reuses={} total_us={}",
                self.witness.cols,
                snapshot.row_count,
                groups.len(),
                counts.plans,
                counts.reuses,
                start.elapsed().as_micros(),
            );
        }
        Ok(Some((
            Arc::new(ColdVisualLayout {
                kind: ColdVisualLayoutKind::Canonical,
                source: snapshot.source.start..source_end,
                visual: visual_first..source_end,
                resident_frontier: self.hot_top,
                groups,
                witness: self.witness.clone(),
                interval: interval.clone(),
            }),
            metadata_bytes,
        )))
    }

    /// Scan a large prefix without retaining its decoded rows. A completed
    /// logical group is wrapped, reduced to coordinate metadata, and retired
    /// before the next group. Viewport cells are hydrated separately after
    /// the final visual origin is known.
    fn streamed_cold_layout(
        &self,
        limit: usize,
        cancelled: &impl Fn() -> bool,
    ) -> anyhow::Result<(Arc<ColdVisualLayout>, usize)> {
        let (sink, interval) = self
            .cold
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("cold index source unavailable"))?;
        let retained = interval
            .rows()
            .ok_or_else(|| anyhow::anyhow!("cold index source unavailable"))?;
        let exhausted = || {
            self.index_budget_exhausted
                .store(true, std::sync::atomic::Ordering::Release)
        };
        if self.hot_top.saturating_sub(retained.start) as usize > Self::MAX_INDEX_SOURCE_ROWS {
            exhausted();
            anyhow::bail!("cold index source row work limit");
        }
        let aligned_seam = self.fragments.as_ref().is_some_and(|fragments| {
            fragments.alignment_retained(interval)
                && fragments.aligned_at(
                    self.hot_top,
                    self.witness.cols,
                    self.witness.dpi,
                    self.wrap_policy,
                )
        });
        let metadata_limit = limit.min(Self::MAX_INDEX_METADATA_BYTES);
        let header_bytes =
            std::mem::size_of::<ColdVisualLayout>() + 2 * std::mem::size_of::<usize>();
        let entry_bytes = std::mem::size_of::<(Range<StableRowIndex>, Range<StableRowIndex>)>();
        let maximum_entries = metadata_limit.saturating_sub(header_bytes) / entry_bytes;
        let mut groups = Vec::new();
        let mut row = retained.start;
        let mut group_start = row;
        let mut logical: Option<Line> = None;
        let mut group_rows = 0usize;
        let mut group_cells = 0usize;
        let mut source_bytes = 0usize;
        let mut cell_visits = 0usize;
        let mut visual_rows: StableRowIndex = 0;
        let mut source_end = self.hot_top;
        let mut charge = ColdReadCharge {
            used: 0,
            limit,
            index_failure: Some(Arc::clone(&self.index_budget_exhausted)),
            images: Default::default(),
        };
        while row < self.hot_top {
            anyhow::ensure!(!cancelled(), "cold index cancelled");
            let end = self.hot_top.min(row.saturating_add(32));
            validate_cold_source_before_read(sink.as_ref(), interval, row..end)?;
            let batch = sink.load_scrollback_lines(row..end);
            anyhow::ensure!(
                !batch.is_empty() && batch.len() <= (end - row) as usize,
                "cold index missing rows"
            );
            for original in batch {
                anyhow::ensure!(!cancelled(), "cold index cancelled");
                let before_bytes = charge.used;
                let mut line =
                    charge.line_with_fragment(self.fragments.as_deref(), row, original)?;
                source_bytes = source_bytes
                    .checked_add(charge.used - before_bytes)
                    .ok_or_else(|| anyhow::anyhow!("cold index source byte overflow"))?;
                group_cells = group_cells
                    .checked_add(line.len())
                    .ok_or_else(|| anyhow::anyhow!("cold index group cell overflow"))?;
                cell_visits = cell_visits
                    .checked_add(line.len().max(1))
                    .ok_or_else(|| anyhow::anyhow!("cold index cell work overflow"))?;
                group_rows += 1;
                if source_bytes > Self::MAX_INDEX_SOURCE_BYTES
                    || cell_visits > Self::MAX_INDEX_CELL_VISITS
                    || group_rows > Self::MAX_ROWS
                    || group_cells > charge.limit / std::mem::size_of::<Cell>()
                {
                    exhausted();
                    anyhow::bail!("cold index group or job work limit");
                }
                let wrapped = line.last_cell_was_wrapped();
                let seqno = line.current_seqno();
                line.set_last_cell_was_wrapped(false, seqno);
                if let Some(logical) = &mut logical {
                    logical.append_line(line, logical.current_seqno().max(seqno));
                } else {
                    logical = Some(line);
                }
                row += 1;
                if wrapped && !(row == self.hot_top && aligned_seam) {
                    continue;
                }
                let logical = logical
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("cold index empty group"))?;
                let seqno = logical.current_seqno();
                let wrapped = Screen::wrap_cold_logical_line(
                    logical,
                    self.witness.cols,
                    seqno,
                    self.wrap_policy,
                    wrapped && row == self.hot_top && aligned_seam,
                    Self::MAX_ROWS,
                )
                .ok_or_else(|| {
                    exhausted();
                    anyhow::anyhow!("cold index group output row limit")
                })?;
                let next_visual = visual_rows
                    .checked_add(StableRowIndex::try_from(wrapped.len())?)
                    .ok_or_else(|| anyhow::anyhow!("cold index visual coordinate overflow"))?;
                drop(wrapped);
                if groups.len() == groups.capacity() {
                    let next_capacity = groups
                        .capacity()
                        .saturating_mul(2)
                        .max(64)
                        .min(maximum_entries);
                    if next_capacity <= groups.len() {
                        exhausted();
                        anyhow::bail!("cold index metadata limit");
                    }
                    groups.try_reserve_exact(next_capacity - groups.len())?;
                }
                groups.push((group_start..row, visual_rows..next_visual));
                visual_rows = next_visual;
                group_start = row;
                group_rows = 0;
                group_cells = 0;
                charge.used = 0;
                charge.limit = limit
                    .checked_sub(header_bytes + groups.capacity() * entry_bytes)
                    .ok_or_else(|| anyhow::anyhow!("cold index metadata limit"))?;
            }
        }
        if logical.is_some() {
            source_end = group_start;
            anyhow::ensure!(self.end <= source_end, ColdReadGeometryUnavailable);
        }
        let visual_first = source_end
            .checked_sub(visual_rows)
            .ok_or_else(|| anyhow::anyhow!("cold index visual origin overflow"))?;
        for (_, visual) in &mut groups {
            anyhow::ensure!(!cancelled(), "cold index cancelled");
            visual.start = visual
                .start
                .checked_add(visual_first)
                .ok_or_else(|| anyhow::anyhow!("cold index visual coordinate overflow"))?;
            visual.end = visual
                .end
                .checked_add(visual_first)
                .ok_or_else(|| anyhow::anyhow!("cold index visual coordinate overflow"))?;
        }
        let metadata_bytes = groups
            .capacity()
            .checked_mul(entry_bytes)
            .and_then(|bytes| bytes.checked_add(header_bytes))
            .ok_or_else(|| anyhow::anyhow!("cold index metadata overflow"))?;
        if metadata_bytes > metadata_limit {
            exhausted();
            anyhow::bail!("cold index metadata limit");
        }
        anyhow::ensure!(!cancelled(), "cold index cancelled");
        Ok((
            Arc::new(ColdVisualLayout {
                kind: ColdVisualLayoutKind::Canonical,
                source: retained.start..source_end,
                visual: visual_first..source_end,
                resident_frontier: self.hot_top,
                groups,
                witness: self.witness.clone(),
                interval: interval.clone(),
            }),
            metadata_bytes,
        ))
    }

    pub fn first_row(&self) -> StableRowIndex {
        self.first
    }
    /// The captured metadata proved that no readable row precedes this one.
    /// Unknown spill metadata and rebased cold geometry cannot grant this proof.
    pub fn starts_at_known_history_start(&self) -> bool {
        self.known_resident_history_start == Some(self.first)
    }
    pub fn failure_witness(&self) -> LineReadFailureWitness {
        LineReadFailureWitness {
            screen: self.witness.clone(),
            layout_seqno: self.layout_seqno,
            cold: self.cold.clone(),
            index_budget_exhausted: Arc::clone(&self.index_budget_exhausted),
            attempted_index: self.attempted_index,
            fragments: self.fragments.clone(),
        }
    }
    pub fn row_count(&self) -> usize {
        self.rendered
            .as_ref()
            .map_or(self.hydrated.len() + self.resident.len(), Vec::len)
    }
    pub fn requested_row_count(&self) -> usize {
        self.end.saturating_sub(self.first) as usize
    }
    /// Every row of this read is resident: no cold rows and no cold layout to
    /// hydrate, so hydration and publication need nothing but the terminal.
    pub fn is_resident_only(&self) -> bool {
        self.first >= self.resident_first && self.layout.is_none()
    }
    pub fn payload_bytes(&self) -> usize {
        self.payload_bytes
    }

    /// Copying explicit rows needs no surrounding logical paragraph when the
    /// stored rows already have the captured geometry. Reflowed layouts still
    /// hydrate their complete source groups. Anchor and logical-line readers
    /// retain the default complete-context behavior.
    pub fn with_requested_physical_rows_only(mut self) -> Self {
        self.requested_physical_rows_only = true;
        self
    }

    /// A cache may serve a subset of the complete logical context hydrated by
    /// its worker. Borrowed cells stay owned by this read's retirement guard.
    pub fn cached_lines(
        &self,
        requested: Range<StableRowIndex>,
    ) -> Option<(StableRowIndex, &[Line])> {
        let (first, lines) = self.logical_view.as_ref()?;
        let end = first.checked_add(StableRowIndex::try_from(lines.len()).ok()?)?;
        if requested.start < *first || requested.end > end || requested.end < requested.start {
            return None;
        }
        Some((
            requested.start,
            &lines[(requested.start - first) as usize..(requested.end - first) as usize],
        ))
    }

    /// Clone a cached viewport only after every row is structurally admitted.
    /// The caller already holds the publication/source fence. No temporary
    /// reference vector or partially cloned prefix is allocated on refusal.
    pub fn try_clone_viewport_for_snapshot(
        &self,
        requested: Range<StableRowIndex>,
        bytes_left: &mut usize,
        work_left: &mut usize,
    ) -> Option<(StableRowIndex, Vec<Line>)> {
        let (first, head, tail) = if let Some((first, lines)) = self.cached_lines(requested) {
            (first, lines, &[][..])
        } else if let Some(lines) = self.rendered.as_ref() {
            (self.first, lines.as_slice(), &[][..])
        } else {
            (
                self.first,
                self.hydrated.as_slice(),
                self.resident.as_slice(),
            )
        };
        Line::try_clone_batch_for_snapshot(head, tail, bytes_left, work_left)
            .map(|rows| (first, rows))
    }

    /// Run only off the UI thread and outside terminal/registration locks.
    /// The bounded writer counts full serialized attributes and image payloads,
    /// not just row pointers. Shared source allocations are not new allocations
    /// and remain subject to the source store's own admission limits.
    pub fn hydrate(self, cancelled: impl Fn() -> bool) -> anyhow::Result<Self> {
        self.hydrate_with_payload_limit(Self::MAX_PAYLOAD_BYTES, cancelled)
    }

    /// Prepare only layout authority when admitted widths are sufficient.
    /// The existing bounded payload path remains the fallback for unavailable
    /// geometry. This does not make an unhydrated ScreenLineRead publishable.
    pub fn prepare_cold_layout(
        mut self,
        cancelled: impl Fn() -> bool,
    ) -> anyhow::Result<PreparedColdLayout> {
        anyhow::ensure!(!self.complete, "line read already hydrated");
        anyhow::ensure!(!cancelled(), "cold layout preparation cancelled");
        if self.layout.is_none()
            && self.attempted_index
            && self.first < self.resident_first
            && self.geometry.is_some()
        {
            if let Some((layout, metadata_bytes)) =
                self.geometry_cold_layout(Self::MAX_PAYLOAD_BYTES, &cancelled)?
            {
                debug!(
                    "cold_geometry_layout outcome=ready groups={} metadata_bytes={} purpose=layout_only",
                    layout.groups.len(),
                    metadata_bytes
                );
                // Coordinates depend on the complete indexed source, even
                // though the capture requested only one otherwise unused row.
                self.cold_context = Some(layout.source.clone());
                self.layout = Some(layout);
                self.geometry = None;
                self.payload_bytes = metadata_bytes;
                return Ok(PreparedColdLayout {
                    source: self,
                    retired_layout: None,
                    installed: false,
                });
            }
        }
        Ok(PreparedColdLayout {
            source: self.hydrate(cancelled)?,
            retired_layout: None,
            installed: false,
        })
    }

    pub fn hydrate_with_payload_limit(
        mut self,
        limit: usize,
        cancelled: impl Fn() -> bool,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(!self.complete, "line read already hydrated");
        anyhow::ensure!(limit <= Self::MAX_PAYLOAD_BYTES, "line read payload limit");
        if self.layout.is_none()
            && self.attempted_index
            && self.first < self.resident_first
            && (self.geometry.is_some()
                || self
                    .cold
                    .as_ref()
                    .and_then(|(_, interval)| interval.rows())
                    .is_some_and(|rows| {
                        self.hot_top.saturating_sub(rows.start) as usize > Self::MAX_ROWS
                    }))
        {
            let (layout, metadata_bytes) = match self.geometry_cold_layout(limit, &cancelled)? {
                Some(layout) => {
                    debug!(
                        "cold_geometry_layout outcome=ready groups={} metadata_bytes={}",
                        layout.0.groups.len(),
                        layout.1
                    );
                    layout
                }
                None => {
                    debug!("cold_geometry_layout outcome=unavailable");
                    self.streamed_cold_layout(limit, &cancelled)?
                }
            };
            let requested_rows = self.end.saturating_sub(self.first);
            self.first = self.first.max(layout.visual.start);
            if self.resident.is_empty() {
                // The first request can predate knowledge of the new visual
                // origin. Preserve its row count inside indexed cold history;
                // no terminal access or uncaptured resident rows are needed.
                self.end = self
                    .first
                    .checked_add(requested_rows)
                    .ok_or_else(|| anyhow::anyhow!("cold read range overflow"))?
                    .min(layout.visual.end);
                self.resident_first = self.end;
                anyhow::ensure!(self.first <= self.end, ColdReadGeometryUnavailable);
            } else {
                // A mixed capture already owns an exact resident endpoint.
                // Extending it would invent rows outside that snapshot.
                self.end = self.end.max(self.first);
            }
            self.geometry = None;
            self.layout = Some(layout);
            let mut ready = self.hydrate_with_payload_limit(limit - metadata_bytes, cancelled)?;
            ready.payload_bytes += metadata_bytes;
            return Ok(ready);
        }
        let mut charge = ColdReadCharge {
            used: 0,
            limit,
            index_failure: None,
            images: Default::default(),
        };
        let fragment_alignment_retained = self.fragments.as_ref().is_some_and(|fragments| {
            self.cold
                .as_ref()
                .is_some_and(|(_, interval)| fragments.alignment_retained(interval))
        });
        let aligned_seam = fragment_alignment_retained
            && self.fragments.as_ref().is_some_and(|fragments| {
                fragments.aligned_at(
                    self.hot_top,
                    self.witness.cols,
                    self.witness.dpi,
                    self.wrap_policy,
                )
            });
        fn materialize_physical_row(
            line: &mut Line,
            charge: &mut ColdReadCharge,
            cancelled: &impl Fn() -> bool,
        ) -> anyhow::Result<()> {
            anyhow::ensure!(!cancelled(), "cold read cancelled");
            let before = charge.used;
            let cells = line
                .len()
                .checked_mul(std::mem::size_of::<Cell>())
                .and_then(|bytes| bytes.checked_add(std::mem::size_of::<Line>()))
                .and_then(|bytes| before.checked_add(bytes))
                .filter(|bytes| *bytes <= charge.limit)
                .ok_or(ColdReadPayloadLimit)?;
            // Materialize on the worker, after bounding cell-array growth.
            // This is the final raw-row representation: its complete fields
            // are charged once, including all attributes and image payloads.
            let _ = line.cells_mut_for_attr_changes_only();
            charge.serialize_line(line)?;
            charge.used = charge.used.max(cells);
            anyhow::ensure!(!cancelled(), "cold read cancelled");
            Ok(())
        }
        fn context_batch(
            sink: &dyn crate::config::ScrollbackSpillSink,
            interval: &crate::config::ScrollbackInterval,
            mut range: Range<StableRowIndex>,
            charge: &mut ColdReadCharge,
            cancelled: &impl Fn() -> bool,
            fragments: Option<&ColdRowFragments>,
            stored_physical: bool,
        ) -> anyhow::Result<Vec<Line>> {
            let mut result = Vec::new();
            while range.start < range.end {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                validate_cold_source_before_read(sink, interval, range.clone())?;
                let batch = sink.load_scrollback_lines(range.clone());
                anyhow::ensure!(
                    !batch.is_empty() && batch.len() <= (range.end - range.start) as usize,
                    "cold logical context unavailable"
                );
                for mut line in batch {
                    anyhow::ensure!(!cancelled(), "cold read cancelled");
                    if stored_physical {
                        anyhow::ensure!(fragments.is_none(), ColdReadGeometryUnavailable);
                        materialize_physical_row(&mut line, charge, cancelled)?;
                        result.push(line);
                        range.start += 1;
                        continue;
                    }
                    let line = charge.line_with_fragment(fragments, range.start, line)?;
                    result.push(line);
                    range.start += 1;
                }
            }
            Ok(result)
        }
        if let Some(layout) = self.layout.as_ref().map(Arc::clone) {
            anyhow::ensure!(
                self.resident_first <= layout.visual.end,
                ColdReadGeometryUnavailable
            );
            let (sink, interval) = self
                .cold
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("cold read unavailable"))?;
            let mut visible = Vec::new();
            let mut context_first = None;
            let mut expanded_cells = 0usize;
            let first_group = layout
                .groups
                .partition_point(|(_, visual)| visual.end <= self.first);
            let end_group = layout
                .groups
                .partition_point(|(_, visual)| visual.start < self.resident_first);
            let groups = &layout.groups[first_group..end_group.max(first_group)];
            let rows_only = layout.stored_physical() && self.requested_physical_rows_only;
            let source_end = groups.last().map_or(0, |(source, _)| {
                if rows_only {
                    source.end.min(self.resident_first)
                } else {
                    source.end
                }
            });
            let mut next_source_row = groups.first().map_or(0, |(source, _)| {
                if rows_only {
                    source.start.max(self.first)
                } else {
                    source.start
                }
            });
            let context_source_start = next_source_row;
            if layout.stored_physical() {
                anyhow::ensure!(self.fragments.is_none(), ColdReadGeometryUnavailable);
                let metadata_bytes = std::mem::size_of::<ColdVisualLayout>()
                    + 2 * std::mem::size_of::<usize>()
                    + layout.groups.capacity()
                        * std::mem::size_of::<(Range<StableRowIndex>, Range<StableRowIndex>)>();
                anyhow::ensure!(metadata_bytes <= limit, "cold physical index payload limit");
                charge.used = metadata_bytes;
                anyhow::ensure!(
                    source_end.saturating_sub(next_source_row) as usize
                        <= Self::MAX_ROWS.saturating_sub(self.resident.len()),
                    "cold logical context row limit"
                );
            }
            let mut prefetched = Vec::new().into_iter();
            for (source, visual) in groups {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                if layout.stored_physical() {
                    anyhow::ensure!(source == visual, "cold physical index coordinates changed");
                }
                let source = if rows_only {
                    source.start.max(self.first)..source.end.min(self.resident_first)
                } else {
                    source.clone()
                };
                let visual = if rows_only {
                    source.clone()
                } else {
                    visual.clone()
                };
                anyhow::ensure!(
                    source.start == next_source_row && source.start < source.end,
                    "cold visual index source discontinuity"
                );
                let mut source_row = source.start;
                let mut logical: Option<Line> = None;
                let mut tail_wrapped = false;
                while source_row < source.end {
                    anyhow::ensure!(!cancelled(), "cold read cancelled");
                    if prefetched.len() == 0 {
                        // Neighboring logical groups share one bounded storage
                        // read. Charge every prefetched row, including fragment
                        // replacements, before retaining it across a group.
                        // Never read beyond the selected logical context.
                        prefetched = context_batch(
                            sink.as_ref(),
                            interval,
                            source_row..source_end.min(source_row.saturating_add(32)),
                            &mut charge,
                            &cancelled,
                            self.fragments.as_deref(),
                            layout.stored_physical(),
                        )?
                        .into_iter();
                    }
                    let mut line = prefetched
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("cold logical context unavailable"))?;
                    anyhow::ensure!(
                        self.selection_source_lengths.len() < Self::MAX_ROWS,
                        "cold source coordinate row limit"
                    );
                    charge.used = charge
                        .used
                        .checked_add(std::mem::size_of::<(StableRowIndex, usize)>())
                        .filter(|used| *used <= charge.limit)
                        .ok_or(ColdReadPayloadLimit)?;
                    self.selection_source_lengths.push((source_row, line.len()));
                    if layout.stored_physical() {
                        // The admission receipt binds these exact physical
                        // rows to the unchanged coordinate generation. Joining
                        // and wrapping again could change even same-width rows.
                        visible.push(line);
                        source_row += 1;
                        continue;
                    }
                    tail_wrapped = line.last_cell_was_wrapped();
                    let seqno = line.current_seqno();
                    line.set_last_cell_was_wrapped(false, seqno);
                    if let Some(logical) = &mut logical {
                        let seqno = logical.current_seqno().max(seqno);
                        logical.append_line(line, seqno);
                    } else {
                        logical = Some(line);
                    }
                    source_row += 1;
                }
                next_source_row = source_row;
                if layout.stored_physical() {
                    anyhow::ensure!(source == visual, "cold physical index coordinates changed");
                    context_first.get_or_insert(visual.start);
                    continue;
                }
                let logical =
                    logical.ok_or_else(|| anyhow::anyhow!("cold logical group unavailable"))?;
                expanded_cells = expanded_cells
                    .checked_add(logical.len())
                    .ok_or_else(|| anyhow::anyhow!("cold reflow expanded cell overflow"))?;
                anyhow::ensure!(
                    expanded_cells <= limit / std::mem::size_of::<Cell>(),
                    "cold reflow expanded cell limit"
                );
                let seqno = logical.current_seqno();
                let wrapped = Screen::wrap_cold_logical_line(
                    logical,
                    self.witness.cols,
                    seqno,
                    self.wrap_policy,
                    tail_wrapped
                        && fragment_alignment_retained
                        && self.fragments.as_ref().is_some_and(|fragments| {
                            fragments.aligned_at(
                                source.end,
                                self.witness.cols,
                                self.witness.dpi,
                                self.wrap_policy,
                            )
                        }),
                    (visual.end - visual.start) as usize,
                )
                .ok_or_else(|| anyhow::anyhow!("cold visual index source changed"))?;
                anyhow::ensure!(
                    wrapped.len() == (visual.end - visual.start) as usize,
                    "cold visual index source changed"
                );
                context_first.get_or_insert(visual.start);
                visible.extend(wrapped);
            }
            if layout.stored_physical() {
                // Prefetched physical rows already own their final charged
                // cells. Charging them again rejects an ordinary 2,000-row
                // reply even when its complete payload fits the hard limit.
                for source in &self.resident {
                    let mut line = source.clone();
                    materialize_physical_row(&mut line, &mut charge, &cancelled)?;
                    visible.push(line);
                }
            } else {
                visible.extend(self.resident.iter().cloned());
                for line in &mut visible {
                    anyhow::ensure!(!cancelled(), "cold read cancelled");
                    let _ = line.cells_mut_for_attr_changes_only();
                    charge.serialize_line(line)?;
                }
            }
            let context_first = context_first.unwrap_or(self.resident_first);
            let selected: Vec<_> = visible
                .iter()
                .skip((self.first - context_first) as usize)
                .take(self.requested_row_count())
                .cloned()
                .collect();
            anyhow::ensure!(
                selected.len() == self.requested_row_count(),
                "cold visual index incomplete viewport"
            );
            self.cold_context = Some(if layout.stored_physical() {
                context_source_start..source_end
            } else {
                layout.source.clone()
            });
            self.logical_view = Some((context_first, visible));
            self.rendered = Some(selected);
            self.payload_bytes = charge.used;
            self.complete = true;
            return Ok(self);
        }
        // Index the entire admitted cold prefix so a row-count change in an
        // earlier logical group cannot silently shift only this viewport.
        // All reads and reflow happen on the worker under one payload budget.
        let cold_source = if self.first < self.resident_first && self.attempted_index {
            let retained = self
                .cold
                .as_ref()
                .and_then(|(_, interval)| interval.rows())
                .ok_or_else(|| anyhow::anyhow!("cold read unavailable"))?;
            let source = retained.start..self.hot_top;
            (source.end.saturating_sub(source.start) as usize
                <= Self::MAX_ROWS.saturating_sub(self.resident.len()))
            .then_some(source)
        } else {
            None
        };
        if cold_source.is_some() {
            charge.index_failure = Some(Arc::clone(&self.index_budget_exhausted));
        }
        let mut row = cold_source
            .as_ref()
            .map_or(self.first, |source| source.start);
        let cold_end = cold_source
            .as_ref()
            .map_or(self.resident_first, |source| source.end);
        while row < cold_end {
            anyhow::ensure!(!cancelled(), "cold read cancelled");
            let (sink, interval) = self
                .cold
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("cold read unavailable"))?;
            let end = cold_end.min(row.saturating_add(32));
            validate_cold_source_before_read(sink.as_ref(), interval, row..end)?;
            let batch = sink.load_scrollback_lines(row..end);
            anyhow::ensure!(
                !batch.is_empty() && batch.len() <= (end - row) as usize,
                "cold read missing rows"
            );
            for line in batch {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                let line = charge.line_with_fragment(self.fragments.as_deref(), row, line)?;
                self.hydrated.push(line);
                row += 1;
            }
        }
        for line in &self.resident {
            anyhow::ensure!(!cancelled(), "cold read cancelled");
            charge.serialize_line(line)?;
        }
        if !self.hydrated.is_empty() {
            let (sink, interval) = self
                .cold
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("cold context unavailable"))?;
            let retained = interval
                .rows()
                .ok_or_else(|| anyhow::anyhow!("cold context unavailable"))?;
            let mut context: VecDeque<Line> = self.hydrated.iter().cloned().collect();
            let mut context_first = cold_source
                .as_ref()
                .map_or(self.first, |source| source.start);
            let mut checked_first = context_first;
            let mut predecessor_batch_rows = 1;
            // The predecessor is part of the witness even when it terminates
            // a different logical line: its wrap bit justified this boundary.
            while context_first > retained.start {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                anyhow::ensure!(
                    context.len() + self.resident.len() < Self::MAX_ROWS,
                    "cold logical context row limit"
                );
                let count = (Self::MAX_ROWS - context.len() - self.resident.len())
                    .min(predecessor_batch_rows) as StableRowIndex;
                let from = retained.start.max(context_first.saturating_sub(count));
                let batch = context_batch(
                    sink.as_ref(),
                    interval,
                    from..context_first,
                    &mut charge,
                    &cancelled,
                    self.fragments.as_deref(),
                    false,
                )?;
                let mut found_start = false;
                for line in batch.into_iter().rev() {
                    let previous = context_first - 1;
                    checked_first = previous;
                    if !line.last_cell_was_wrapped() {
                        found_start = true;
                        break;
                    }
                    context.push_front(line);
                    context_first = previous;
                }
                if found_start {
                    break;
                }
                predecessor_batch_rows = (predecessor_batch_rows * 2).min(32);
            }
            let mut context_end = cold_source
                .as_ref()
                .map_or(self.resident_first, |source| source.end);
            let mut successor_batch_rows = 1;
            while context.back().is_some_and(Line::last_cell_was_wrapped)
                && context_end < self.hot_top
            {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                anyhow::ensure!(
                    context.len() + self.resident.len() < Self::MAX_ROWS,
                    "cold logical context row limit"
                );
                anyhow::ensure!(
                    context_end < retained.end,
                    "cold logical successor unavailable"
                );
                let count = (Self::MAX_ROWS - context.len() - self.resident.len())
                    .min(successor_batch_rows) as StableRowIndex;
                let to = self
                    .hot_top
                    .min(retained.end)
                    .min(context_end.saturating_add(count));
                let batch = context_batch(
                    sink.as_ref(),
                    interval,
                    context_end..to,
                    &mut charge,
                    &cancelled,
                    self.fragments.as_deref(),
                    false,
                )?;
                for line in batch {
                    let wrapped = line.last_cell_was_wrapped();
                    context.push_back(line);
                    context_end += 1;
                    if !wrapped {
                        break;
                    }
                }
                successor_batch_rows = (successor_batch_rows * 2).min(32);
            }
            self.cold_context = Some(checked_first..context_end);
            let cold_len = context.len();
            charge.used = context
                .len()
                .checked_mul(std::mem::size_of::<(StableRowIndex, usize)>())
                .and_then(|bytes| charge.used.checked_add(bytes))
                .filter(|used| *used <= charge.limit)
                .ok_or(ColdReadPayloadLimit)?;
            self.selection_source_lengths = context
                .iter()
                .enumerate()
                .map(|(offset, line)| (context_first + offset as StableRowIndex, line.len()))
                .collect();
            context.extend(self.resident.iter().cloned());
            let source: Vec<Line> = context.into_iter().collect();
            let mut output = Vec::with_capacity(source.len());
            let mut groups = Vec::new();
            let mut expanded_cells = 0usize;
            let mut index_source_end = self.hot_top;
            let mut start = 0;
            while start < source.len() {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                if start >= cold_len {
                    output.extend(source[start..].iter().cloned());
                    break;
                }
                let mut end = start + 1;
                while source[end - 1].last_cell_was_wrapped()
                    && end < source.len()
                    && !(aligned_seam && end == cold_len)
                {
                    end += 1;
                }
                if cold_source.is_some()
                    && ((source[end - 1].last_cell_was_wrapped()
                        && !(aligned_seam && end == cold_len))
                        || end > cold_len)
                {
                    // An unfinished trailing logical group must not make all
                    // earlier cold history unreadable. Keep its source/visual
                    // coordinates reserved until the seam transaction can
                    // move its resident cells and anchors atomically.
                    index_source_end = context_first + start as StableRowIndex;
                    anyhow::ensure!(self.end <= index_source_end, ColdReadGeometryUnavailable);
                    break;
                }
                anyhow::ensure!(
                    !source[end - 1].last_cell_was_wrapped() || (aligned_seam && end == cold_len),
                    ColdReadGeometryUnavailable
                );
                anyhow::ensure!(end <= cold_len, ColdReadGeometryUnavailable);
                let mut logical = source[start].clone();
                logical.set_last_cell_was_wrapped(false, logical.current_seqno());
                for line in &source[start + 1..end] {
                    let seqno = logical.current_seqno().max(line.current_seqno());
                    let mut line = line.clone();
                    line.set_last_cell_was_wrapped(false, seqno);
                    logical.append_line(line, seqno);
                }
                let seqno = logical.current_seqno();
                logical.set_last_cell_was_wrapped(false, seqno);
                expanded_cells = expanded_cells
                    .checked_add(logical.len())
                    .ok_or_else(|| anyhow::anyhow!("cold reflow expanded cell overflow"))?;
                if cold_source.is_some() && expanded_cells > limit / std::mem::size_of::<Cell>() {
                    self.index_budget_exhausted
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                anyhow::ensure!(
                    expanded_cells <= limit / std::mem::size_of::<Cell>(),
                    "cold reflow expanded cell limit"
                );
                let wrapped = Screen::wrap_cold_logical_line(
                    logical,
                    self.witness.cols,
                    seqno,
                    self.wrap_policy,
                    source[end - 1].last_cell_was_wrapped() && aligned_seam && end == cold_len,
                    if cold_source.is_some() {
                        Self::MAX_ROWS.saturating_sub(output.len())
                    } else {
                        end - start
                    },
                )
                .ok_or_else(|| {
                    if cold_source.is_some() {
                        self.index_budget_exhausted
                            .store(true, std::sync::atomic::Ordering::Release);
                        anyhow::anyhow!("cold visual index output row limit")
                    } else {
                        anyhow::anyhow!(ColdReadGeometryUnavailable)
                    }
                })?;
                if cold_source.is_none() {
                    anyhow::ensure!(wrapped.len() == end - start, ColdReadGeometryUnavailable);
                }
                if cold_source.is_some()
                    && output
                        .len()
                        .checked_add(wrapped.len())
                        .is_none_or(|n| n > Self::MAX_ROWS)
                {
                    self.index_budget_exhausted
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                anyhow::ensure!(
                    output
                        .len()
                        .checked_add(wrapped.len())
                        .is_some_and(|n| n <= Self::MAX_ROWS),
                    "cold visual index output row limit"
                );
                groups.push((
                    (context_first + start as StableRowIndex)
                        ..(context_first + end as StableRowIndex),
                    output.len()..output.len() + wrapped.len(),
                ));
                output.extend(wrapped);
                start = end;
            }
            let visual_count = output.len() - self.resident.len();
            let visual_first = if cold_source.is_some() {
                index_source_end
                    .checked_sub(StableRowIndex::try_from(visual_count)?)
                    .ok_or_else(|| anyhow::anyhow!("cold visual coordinate overflow"))?
            } else {
                context_first
            };
            self.layout = cold_source.as_ref().map(|_| {
                Arc::new(ColdVisualLayout {
                    kind: ColdVisualLayoutKind::Canonical,
                    source: context_first..index_source_end,
                    visual: visual_first..index_source_end,
                    resident_frontier: self.hot_top,
                    groups: groups
                        .into_iter()
                        .map(|(source, visual)| {
                            (
                                source,
                                (visual_first + visual.start as StableRowIndex)
                                    ..(visual_first + visual.end as StableRowIndex),
                            )
                        })
                        .collect(),
                    witness: self.witness.clone(),
                    interval: interval.clone(),
                })
            });
            let requested_rows = self.end.saturating_sub(self.first);
            self.first = self.first.max(visual_first);
            if cold_source.is_some() && self.resident.is_empty() {
                // Match streamed/geometry indexing: an oldest-row request
                // predates the new visual origin. Preserve its count within
                // the indexed cold prefix instead of clamping it to empty.
                self.end = self
                    .first
                    .checked_add(requested_rows)
                    .ok_or_else(|| anyhow::anyhow!("cold read range overflow"))?
                    .min(index_source_end);
                self.resident_first = self.end;
                anyhow::ensure!(self.first <= self.end, ColdReadGeometryUnavailable);
            } else {
                // Mixed captures must keep their exact resident endpoint.
                self.end = self.end.max(self.first);
            }
            let skip = (self.first - visual_first) as usize;
            for line in &mut output {
                anyhow::ensure!(!cancelled(), "cold read cancelled");
                let _ = line.cells_mut_for_attr_changes_only();
                charge.serialize_line(line)?;
            }
            let visible: Vec<Line> = output
                .iter()
                .skip(skip)
                .take(self.requested_row_count())
                .cloned()
                .collect();
            anyhow::ensure!(
                visible.len() == self.requested_row_count(),
                "cold reflow incomplete viewport"
            );
            self.logical_view = Some((visual_first, output));
            self.rendered = Some(visible);
        }
        anyhow::ensure!(!cancelled(), "cold read cancelled");
        self.payload_bytes = charge.used;
        self.complete = true;
        Ok(self)
    }

    pub fn lines(&self) -> impl Iterator<Item = &Line> {
        let (first, rest) = match &self.rendered {
            Some(lines) => (lines.as_slice(), &[][..]),
            None => (self.hydrated.as_slice(), self.resident.as_slice()),
        };
        first.iter().chain(rest)
    }

    /// Call only after validating this read against the current Screen under
    /// terminal ownership. The sum visits bounded row metadata, never cells.
    pub fn capture_viewport_anchor(&self, row: StableRowIndex) -> Option<ColdViewportAnchor> {
        if !self.complete {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let index = layout
            .groups
            .partition_point(|(_, visual)| visual.end <= row);
        let (source, visual) = layout.groups.get(index)?;
        if !visual.contains(&row)
            || (source.end == layout.source.end
                && matches!(
                    layout.kind,
                    ColdVisualLayoutKind::StoredPhysical { open_tail: true }
                ))
        {
            return None;
        }
        let (_, lines) = self.cached_lines(visual.clone())?;
        if lines.len() > Self::MAX_ROWS || lines.last()?.last_cell_was_wrapped() {
            return None;
        }
        let offset = usize::try_from(row.checked_sub(visual.start)?).ok()?;
        let cells = lines[..offset]
            .iter()
            .try_fold(0usize, |sum, line| sum.checked_add(line.len()))?;
        let (sink, interval) = self.cold.as_ref()?;
        Some(ColdViewportAnchor {
            sink: Arc::downgrade(sink),
            interval: interval.clone(),
            source: source.clone(),
            cells,
            // Identity must not keep decoded fragment payload alive on the
            // GUI thread. Changes elsewhere at the seam cannot move this
            // immutable closed group.
            fragments: self
                .fragments
                .as_ref()
                .filter(|fragments| fragments.rows.range(source.clone()).next().is_some())
                .map(Arc::downgrade),
        })
    }

    /// Resolve against this read's new wrapping, preserving the original cell
    /// offset even when it now falls inside a visual row. Publication must
    /// still validate the read's coordinate and content witnesses.
    pub fn resolve_viewport_anchor(&self, anchor: &ColdViewportAnchor) -> Option<StableRowIndex> {
        let (sink, interval) = self.cold.as_ref()?;
        if !self.complete
            || !std::ptr::addr_eq(Arc::as_ptr(sink), anchor.sink.as_ptr())
            || !interval.retains(&anchor.interval, anchor.source.clone())
            || !anchor.matches_fragments(&self.fragments)
        {
            return None;
        }
        let visual = self.layout.as_ref()?.viewport_anchor_group(anchor)?;
        let (_, lines) = self.cached_lines(visual.clone())?;
        if lines.len() > Self::MAX_ROWS {
            return None;
        }
        let mut remaining = anchor.cells;
        for (offset, line) in lines.iter().enumerate() {
            if remaining < line.len() || (remaining == line.len() && offset + 1 == lines.len()) {
                return visual
                    .start
                    .checked_add(StableRowIndex::try_from(offset).ok()?);
            }
            remaining = remaining.checked_sub(line.len())?;
        }
        None
    }

    /// Capture after the terminal owner validates this read. `is_end` means
    /// the normalized inclusive range end, not necessarily drag array slot 2.
    /// Origins and normalized starts pass false. A BeforeZero end excludes
    /// the first cell, whereas a BeforeZero start includes it.
    #[cfg(feature = "use_serde")]
    pub fn capture_cold_selection_point(
        &self,
        point: SelectionAnchorCoordinate,
        is_end: bool,
    ) -> Option<ColdSelectionPointAnchor> {
        if !self.complete {
            return None;
        }
        let layout = self.layout.as_ref()?;
        let (source, visual) = layout
            .groups
            .iter()
            .find(|(_, visual)| visual.contains(&point.row))?;
        let (_, visual_lines) = self.cached_lines(visual.clone())?;
        let visual_offset = usize::try_from(point.row.checked_sub(visual.start)?).ok()?;
        let mut cells = visual_lines
            .get(..visual_offset)?
            .iter()
            .try_fold(0usize, |sum, line| sum.checked_add(line.len()))?;
        let (_, lines) = self.cached_lines(point.row..point.row.checked_add(1)?)?;
        let line = lines.first()?;
        let column = point.column.unwrap_or(0);
        if column == usize::MAX || (line.last_cell_was_wrapped() && column >= line.len()) {
            return None;
        }
        cells = cells.checked_add(column)?;
        let first = self
            .selection_source_lengths
            .partition_point(|(row, _)| *row < source.start);
        let end = self
            .selection_source_lengths
            .partition_point(|(row, _)| *row < source.end);
        let source_lengths = self.selection_source_lengths.get(first..end)?;
        if source_lengths.len() != usize::try_from(source.end.checked_sub(source.start)?).ok()? {
            return None;
        }
        let mut selected = None;
        for (index, &(row, len)) in source_lengths.iter().enumerate() {
            if cells < len || index + 1 == source_lengths.len() {
                selected = Some(row);
                break;
            }
            cells = cells.checked_sub(len)?;
        }
        let row = selected?;
        let (sink, interval) = self.cold.as_ref()?;
        let source = row..row.checked_add(1)?;
        let group = ColdViewportAnchor {
            sink: Arc::downgrade(sink),
            interval: interval.clone(),
            fragments: self
                .fragments
                .as_ref()
                .filter(|fragments| fragments.rows.range(source.clone()).next().is_some())
                .map(Arc::downgrade),
            source,
            cells,
        };
        Some(ColdSelectionPointAnchor {
            group,
            before: point.column.is_none() && is_end,
        })
    }

    /// Project through the actual chosen visual row lengths. Division by the
    /// terminal width is incorrect for wide graphemes and underfull wrap rows.
    /// The caller must validate this hydrated read against the live Screen in
    /// the same terminal critical section that publishes all selection points.
    #[cfg(feature = "use_serde")]
    pub fn resolve_cold_selection_point(
        &self,
        anchor: &ColdSelectionPointAnchor,
    ) -> Option<SelectionAnchorCoordinate> {
        let group = &anchor.group;
        let (sink, interval) = self.cold.as_ref()?;
        if !self.complete
            || !std::ptr::addr_eq(Arc::as_ptr(sink), group.sink.as_ptr())
            || !interval.retains(&group.interval, group.source.clone())
            || !group.matches_fragments(&self.fragments)
        {
            return None;
        }
        let (source, visual) = self
            .layout
            .as_ref()?
            .groups
            .iter()
            .find(|(source, _)| source.contains(&group.source.start))?;
        let (_, lines) = self.cached_lines(visual.clone())?;
        if lines.len() > Self::MAX_ROWS {
            return None;
        }
        let mut remaining = group.cells;
        let mut expected = source.start;
        for &(row, len) in &self.selection_source_lengths {
            if row < source.start || row >= group.source.start {
                continue;
            }
            if row != expected {
                return None;
            }
            remaining = remaining.checked_add(len)?;
            expected = expected.checked_add(1)?;
        }
        if expected != group.source.start {
            return None;
        }
        for (offset, line) in lines.iter().enumerate() {
            // Like resident selection mapping, virtual columns beyond the
            // logical text remain on its final hard-ended visual row.
            if remaining < line.len() || offset + 1 == lines.len() {
                return Some(SelectionAnchorCoordinate {
                    row: visual
                        .start
                        .checked_add(StableRowIndex::try_from(offset).ok()?)?,
                    column: if anchor.before {
                        remaining.checked_sub(1)
                    } else {
                        Some(remaining)
                    },
                });
            }
            remaining = remaining.checked_sub(line.len())?;
        }
        None
    }
}

/// A cell the performer's grapheme merge may extend, as
/// [`Screen::with_merge_candidate`] lends it (ft-yccm0.3.3.4).
pub struct MergeCandidate<'a> {
    pub idx: usize,
    pub width: usize,
    pub text: &'a str,
    attrs: CandidateAttrs<'a>,
}

enum CandidateAttrs<'a> {
    Line(&'a CellAttributes),
    Page(&'a Page, u32),
}

impl MergeCandidate<'_> {
    /// The cell's attributes, built only once a merge goes ahead.
    pub fn attrs(&self) -> CellAttributes {
        match self.attrs {
            CandidateAttrs::Line(attrs) => attrs.clone(),
            CandidateAttrs::Page(page, row) => page.cell_attributes(row, self.idx),
        }
    }
}

/// Holds the model of a screen. This can either be the primary screen,
/// including scrollback text, or the alternate screen without scrollback.
#[derive(Debug, Clone)]
pub struct Screen {
    coordinate_identity: ScreenCoordinateIdentity,
    layout_identity: ScreenLayoutIdentity,
    selection_anchors: SelectionAnchorRegistry,
    #[cfg(feature = "use_serde")]
    cold_visual_layout: Option<Arc<ColdVisualLayout>>,
    #[cfg(feature = "use_serde")]
    stored_physical_layout: Option<StoredPhysicalLayout>,
    #[cfg(feature = "use_serde")]
    cold_geometry_index: Option<ColdGeometryIndex>,
    #[cfg(feature = "use_serde")]
    pub(crate) cold_row_fragments: Option<Arc<ColdRowFragments>>,
    #[cfg(feature = "use_serde")]
    cold_visual_seqno: SequenceNo,
    #[cfg(feature = "use_serde")]
    cold_source_observation: Option<(
        Arc<dyn crate::config::ScrollbackSpillSink>,
        crate::config::ScrollbackInterval,
    )>,
    #[cfg(feature = "use_serde")]
    cold_index_budget_exhausted: Arc<std::sync::atomic::AtomicBool>,
    /// Holds the line data that comprises the screen contents.
    /// This is allocated with capacity for the entire scrollback.
    /// The last N lines are the visible lines, with those prior being
    /// the lines that have scrolled off the top of the screen.
    /// Index 0 is the topmost line of the screen/scrollback (depending
    /// on the current window size) and will be the first line to be
    /// popped off the front of the screen when a new line is added that
    /// would otherwise have exceeded the line capacity.
    /// With `FT_GRID_ENGINE=page` the rows live in PageGrid pages
    /// (ft-yccm0.3.3.4); see [`Rows`].
    lines: Rows,

    /// Whenever we scroll a line off the top of the scrollback, we
    /// increment this.  We use this offset to translate between
    /// PhysRowIndex and StableRowIndex.
    stable_row_index_offset: usize,

    /// config so we can access Maximum number of lines of scrollback
    config: Arc<dyn TerminalConfiguration>,
    /// The scrollback size and tier settings of `config`, refreshed per parse
    /// batch so scrolling reads no configuration per row.
    scrollback_policy: ScrollbackPolicy,
    scrollback_tiering: ScrollbackTieringState,
    /// Authenticated cold-store identity and original half-open prefix boundary
    /// retained while a checkpoint is restored and raw output is replayed off
    /// topology. The cold store is untouched until checked activation
    /// repartitions the history, so until then every retained row is resident.
    recovery_scrollback: Option<RecoveryScrollbackBoundary>,

    /// Whether scrollback is allowed; this is another way of saying
    /// that we're the primary rather than the alternate screen.
    allow_scrollback: bool,

    pub(crate) keyboard_stack: Vec<KeyboardEncoding>,

    /// Physical, visible height of the screen (not including scrollback)
    pub physical_rows: usize,
    /// Physical, visible width of the screen
    pub physical_cols: usize,
    pub dpi: u32,

    pub(crate) saved_cursor: Option<SavedCursor>,
    rewrap_cache: Option<Arc<LogicalLineWrapCache>>,
    rewrap_line_cache: HashMap<WrapLineCacheKey, CachedWrappedLine>,
    rewrap_line_cache_order: VecDeque<WrapLineCacheKey>,
    rewrap_scratch_slots: Vec<Option<RewrapScratch>>,
    rewrap_row_prefix_scratch: Vec<usize>,
    rewrap_width_prefix_scratch: LineWrapWidthPrefixScratch,
    cold_scrollback_worker: ColdScrollbackReflowWorker,
    last_viewport_first_reflow_us: u64,
    resize_wrap_policy: ResizeWrapPolicy,
    last_resize_wrap_scorecard: Option<ResizeWrapScorecard>,
    last_resize_wrap_gate_payload: Option<String>,
    cursor_consistency_telemetry: CursorConsistencyTelemetry,
    last_good_frame: Option<LastGoodFrame>,
    last_good_frame_lifecycle: LastGoodFrameLifecycle,
    #[cfg(test)]
    rewrap_line_cache_hits: usize,
    #[cfg(test)]
    forced_rollback_cause: Option<LastGoodFrameRollbackCause>,
}

#[derive(Clone, Copy, Debug)]
struct RecoveryScrollbackBoundary {
    #[cfg_attr(not(feature = "use_serde"), allow(dead_code))]
    expected_generation: Option<ScrollbackSnapshotGeneration>,
    original_cold_prefix_newest_exclusive: StableRowIndex,
    /// Activation may supersede a cold store that advanced past
    /// `expected_generation` (see
    /// `ScrollbackSpillSink::replace_scrollback_prefix_superseding`).
    #[cfg_attr(not(feature = "use_serde"), allow(dead_code))]
    supersede_cold_successors: bool,
    /// The model erased scrollback after its checkpoint. The writer that
    /// produced the same output committed that clear live, so the store sits
    /// in a content epoch this model cannot name.
    #[cfg_attr(not(feature = "use_serde"), allow(dead_code))]
    cleared_since_checkpoint: bool,
}

/// Semantic screen fields retained by the guardian checkpoint codec.
///
/// Caches, workers, telemetry, and configuration capabilities are rebuilt by
/// `Screen::new` during restore and are intentionally absent here.
#[cfg(feature = "use_serde")]
pub(crate) struct ScreenCheckpointParts {
    pub lines: Vec<Line>,
    pub stable_row_index_offset: usize,
    pub cold_snapshot_generation: Option<ScrollbackSnapshotGeneration>,
    pub cold_prefix_line_count: usize,
    pub allow_scrollback: bool,
    pub keyboard_stack: Vec<KeyboardEncoding>,
    pub physical_rows: usize,
    pub physical_cols: usize,
    pub dpi: u32,
    pub saved_cursor: Option<SavedCursor>,
}

#[cfg(feature = "use_serde")]
#[derive(Clone, Debug)]
pub(crate) struct StagedColdSource {
    pub(crate) sink: Arc<dyn crate::config::ScrollbackSpillSink>,
    pub(crate) before_interval: crate::config::ScrollbackInterval,
    pub(crate) expected_newest_exclusive: StableRowIndex,
    pub(crate) max_cold_bytes: u64,
    fragments: Option<Arc<ColdRowFragments>>,
}

#[cfg(feature = "use_serde")]
#[derive(Clone, Debug)]
pub(crate) struct StagedScreenCheckpoint {
    pub(crate) resident_lines: Vec<Line>,
    pub(crate) resident_oldest: usize,
    pub(crate) cold_snapshot_generation: Option<ScrollbackSnapshotGeneration>,
    pub(crate) cold_prefix_line_count: usize,
    pub(crate) allow_scrollback: bool,
    pub(crate) keyboard_stack: Vec<KeyboardEncoding>,
    pub(crate) physical_rows: usize,
    pub(crate) physical_cols: usize,
    pub(crate) dpi: u32,
    pub(crate) saved_cursor: Option<SavedCursor>,
    pub(crate) cold_source: Option<StagedColdSource>,
}

#[cfg(feature = "use_serde")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScreenCheckpointLimits {
    pub max_total_lines: usize,
    pub max_total_cell_records: usize,
    pub max_total_cells: usize,
    pub max_total_cell_text_bytes: usize,
    pub max_total_hyperlink_bytes: usize,
    pub max_total_hyperlink_params: usize,
    pub max_string_bytes: usize,
    pub max_hyperlink_params_per_link: usize,
    pub max_cold_scrollback_bytes: usize,
    pub max_keyboard_stack_depth: usize,
    pub max_rows: usize,
    pub max_cols: usize,
    pub max_visible_grid_cells: usize,
    pub max_retained_capture_bytes: usize,
    /// Whether a line may show images: the capture holds graphics state.
    pub allow_images: bool,
    /// Whether a cell may be protected: the capture holds protection.
    pub allow_protection: bool,
    pub estimated_bytes_per_line: usize,
    pub estimated_bytes_per_cell: usize,
}

#[cfg(feature = "use_serde")]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct ScreenCheckpointUsage {
    pub lines: usize,
    pub cell_records: usize,
    pub cells: usize,
    pub cell_text_bytes: usize,
    pub hyperlink_bytes: usize,
    pub hyperlink_params: usize,
    pub retained_capture_bytes: usize,
    /// A validated cell or pen is protected (DECSCA, SPA).
    pub protected_attributes: bool,
}

#[cfg(feature = "use_serde")]
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ScreenCheckpointCaptureError {
    ResourceLimit {
        resource: &'static str,
        observed: usize,
        maximum: usize,
    },
    ArithmeticOverflow(&'static str),
    ResourceAllocation(&'static str),
    InvalidLineGeometry,
    UnsupportedGraphicsState,
    UnsupportedCharacterProtection,
    ColdScrollbackMetadataInconsistent,
    ColdScrollbackSnapshot(ScrollbackSpillError),
    ColdScrollbackNotRecoveryGrade,
}

#[cfg_attr(feature = "use_serde", derive(Deserialize, Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TieredScrollbackStatus {
    pub tiering_enabled: bool,
    pub configured_scrollback_rows: usize,
    pub configured_hot_lines: usize,
    pub configured_warm_max_bytes: usize,
    pub visible_rows: usize,
    pub in_memory_scrollback_rows: usize,
    pub warm_resident_lines: usize,
    pub warm_resident_bytes: usize,
    pub warm_spill_lines_total: u64,
    pub warm_spill_bytes_total: u64,
    pub cold_spill_lines_total: u64,
    pub cold_spill_bytes_total: u64,
    pub cold_sink_retained_lines: usize,
    pub cold_sink_retained_bytes: usize,
    pub cold_worker_peak_backlog_depth: usize,
    pub cold_worker_completion_throughput_lines_per_sec: u64,
    pub cold_worker_completed_lines_total: u64,
    pub cold_worker_completed_batches_total: u64,
    pub cold_worker_cancellation_count: u64,
}

const MAX_WRAP_CACHE_ENTRIES: usize = 6;
const MAX_WRAP_LINE_CACHE_ENTRIES: usize = 16_384;
const FT_OSYAF_PERSISTENT_REFLOW_CHUNKS: bool = true;
const MAX_REFLOW_BATCH_LOGICAL_LINES: usize = 64;
const REFLOW_OVERSCAN_ROW_MULTIPLIER: usize = 1;
const REFLOW_OVERSCAN_ROW_CAP: usize = 256;
const COLD_SCROLLBACK_BACKLOG_DEPTH_CAP: usize = 1_048_576;
const SCROLLBACK_WARM_MAX_BYTES_CAP: usize = 1024 * 1024 * 1024;
const LAST_GOOD_FRAME_MAX_BYTES_MULTIPLIER: usize = 4;
const MOONSHOT_RECOMMENDED_ENV: &str = "FT_MOONSHOT_RECOMMENDED";
const ASCII_CLUSTER_RUN_APPEND_ENV: &str = "FT_MOONSHOT_TERM_ASCII_CLUSTER_RUN_APPEND";

#[cfg(test)]
static ASCII_CLUSTER_RUN_APPEND_TEST_OVERRIDE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
static ASCII_CLUSTER_RUN_APPEND_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) fn set_ascii_cluster_run_append_test_override(force: Option<bool>) {
    ASCII_CLUSTER_RUN_APPEND_TEST_OVERRIDE.store(
        match force {
            Some(false) => 1,
            Some(true) => 2,
            None => 0,
        },
        std::sync::atomic::Ordering::Relaxed,
    );
}

#[cfg(test)]
pub(crate) fn reset_ascii_cluster_run_append_hits() {
    ASCII_CLUSTER_RUN_APPEND_HITS.store(0, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn ascii_cluster_run_append_hits() -> usize {
    ASCII_CLUSTER_RUN_APPEND_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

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

fn ascii_cluster_run_append_enabled() -> bool {
    #[cfg(test)]
    match ASCII_CLUSTER_RUN_APPEND_TEST_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }

    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        // Round-7 promotion: this flag is part of the recommended dense-ASCII
        // term-render stack and is default-on, with both set-wide and per-flag
        // falsey escape hatches.
        moonshot_recommended_enabled() && !moonshot_env_falsey(ASCII_CLUSTER_RUN_APPEND_ENV)
    });
    *ENABLED
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastGoodFrameTransition {
    ResizeBegin,
    ResizeCommit,
    ContentMutation,
    ScrollbackErase,
}

impl LastGoodFrameTransition {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResizeBegin => "resize_begin",
            Self::ResizeCommit => "resize_commit",
            Self::ContentMutation => "content_mutation",
            Self::ScrollbackErase => "scrollback_erase",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastGoodFrameRollbackCause {
    ResizeCommitValidation,
    #[cfg(test)]
    ForcedFailureInjection,
}

impl LastGoodFrameRollbackCause {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResizeCommitValidation => "resize_commit_validation",
            #[cfg(test)]
            Self::ForcedFailureInjection => "forced_failure_injection",
        }
    }
}

#[derive(Debug, Clone)]
struct LastGoodFrame {
    visible_lines: Vec<Line>,
    cols: usize,
    rows: usize,
    dpi: u32,
    layout_signature: u64,
    captured_seqno: SequenceNo,
    estimated_bytes: usize,
    lineage_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct LastGoodFrameLifecycle {
    capture_count: u64,
    invalidation_count: u64,
    drop_over_budget_count: u64,
    rollback_count: u64,
    rollback_missing_snapshot_count: u64,
    current_retained_bytes: usize,
    peak_retained_bytes: usize,
    last_budget_bytes: usize,
    last_lineage_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResizeReadabilityGatePolicy {
    pub enabled: bool,
    pub max_line_badness_delta: i64,
    pub max_total_badness_delta: i64,
    pub max_fallback_ratio_percent: u8,
}

impl Default for ResizeReadabilityGatePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeWrapGateFailureReason {
    LineBadnessDeltaExceeded,
    TotalBadnessDeltaExceeded,
    FallbackRatioExceeded,
}

impl ResizeWrapGateFailureReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::LineBadnessDeltaExceeded => "line_badness_delta_exceeded",
            Self::TotalBadnessDeltaExceeded => "total_badness_delta_exceeded",
            Self::FallbackRatioExceeded => "fallback_ratio_exceeded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeWrapGateStatus {
    Disabled,
    Pass,
    Fail(ResizeWrapGateFailureReason),
}

impl ResizeWrapGateStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Pass => "pass",
            Self::Fail(_) => "fail",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResizeWrapPolicy {
    pub kp_cost_model: MonospaceKpCostModel,
    pub scorecard_enabled: bool,
    pub readability_gate: ResizeReadabilityGatePolicy,
}

impl Default for ResizeWrapPolicy {
    fn default() -> Self {
        Self {
            kp_cost_model: MonospaceKpCostModel::terminal_default(),
            scorecard_enabled: true,
            readability_gate: ResizeReadabilityGatePolicy::default(),
        }
    }
}

impl ResizeWrapPolicy {
    pub(crate) fn from_terminal_configuration(config: &dyn TerminalConfiguration) -> Self {
        Self {
            kp_cost_model: config.resize_wrap_kp_cost_model(),
            scorecard_enabled: config.resize_wrap_scorecard_enabled(),
            readability_gate: ResizeReadabilityGatePolicy {
                enabled: config.resize_wrap_readability_gate_enabled(),
                max_line_badness_delta: config.resize_wrap_readability_max_line_badness_delta(),
                max_total_badness_delta: config.resize_wrap_readability_max_total_badness_delta(),
                max_fallback_ratio_percent: config
                    .resize_wrap_readability_max_fallback_ratio_percent()
                    .min(100),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ResizeWrapScorecard {
    pub scored_lines: usize,
    pub dp_lines: usize,
    pub fallback_lines: usize,
    pub greedy_total_cost: u64,
    pub selected_total_cost: u64,
    pub max_badness_delta: i64,
    pub total_badness_delta: i64,
}

impl ResizeWrapScorecard {
    fn record_line(&mut self, scorecard: MonospaceLineWrapScorecard) {
        self.scored_lines = self.scored_lines.saturating_add(1);
        match scorecard.mode {
            MonospaceWrapMode::Dp => {
                self.dp_lines = self.dp_lines.saturating_add(1);
            }
            MonospaceWrapMode::Fallback => {
                self.fallback_lines = self.fallback_lines.saturating_add(1);
            }
        }
        self.greedy_total_cost = self
            .greedy_total_cost
            .saturating_add(scorecard.greedy_total_cost);
        self.selected_total_cost = self
            .selected_total_cost
            .saturating_add(scorecard.selected_total_cost);
        self.max_badness_delta = self.max_badness_delta.max(scorecard.badness_delta);
        self.total_badness_delta = self
            .total_badness_delta
            .saturating_add(scorecard.badness_delta);
    }

    fn fallback_ratio_percent(&self) -> usize {
        if self.scored_lines == 0 {
            return 0;
        }
        self.fallback_lines.saturating_mul(100) / self.scored_lines
    }

    fn gate_status(&self, policy: ResizeReadabilityGatePolicy) -> ResizeWrapGateStatus {
        if !policy.enabled {
            return ResizeWrapGateStatus::Disabled;
        }
        if self.max_badness_delta > policy.max_line_badness_delta {
            return ResizeWrapGateStatus::Fail(
                ResizeWrapGateFailureReason::LineBadnessDeltaExceeded,
            );
        }
        if self.total_badness_delta > policy.max_total_badness_delta {
            return ResizeWrapGateStatus::Fail(
                ResizeWrapGateFailureReason::TotalBadnessDeltaExceeded,
            );
        }
        if self.fallback_ratio_percent() > usize::from(policy.max_fallback_ratio_percent) {
            return ResizeWrapGateStatus::Fail(ResizeWrapGateFailureReason::FallbackRatioExceeded);
        }
        ResizeWrapGateStatus::Pass
    }

    fn to_machine_payload(&self, policy: ResizeReadabilityGatePolicy) -> String {
        let status = self.gate_status(policy);
        let reason = match status {
            ResizeWrapGateStatus::Fail(reason) => {
                format!("\"{}\"", reason.as_str())
            }
            _ => "null".to_string(),
        };

        format!(
            "{{\"gate\":\"resize_wrap_readability\",\"status\":\"{}\",\"reason\":{},\"scored_lines\":{},\"dp_lines\":{},\"fallback_lines\":{},\"fallback_ratio_percent\":{},\"max_badness_delta\":{},\"total_badness_delta\":{},\"greedy_total_cost\":{},\"selected_total_cost\":{},\"policy\":{{\"enabled\":{},\"max_line_badness_delta\":{},\"max_total_badness_delta\":{},\"max_fallback_ratio_percent\":{}}}}}",
            status.as_str(),
            reason,
            self.scored_lines,
            self.dp_lines,
            self.fallback_lines,
            self.fallback_ratio_percent(),
            self.max_badness_delta,
            self.total_badness_delta,
            self.greedy_total_cost,
            self.selected_total_cost,
            if policy.enabled { "true" } else { "false" },
            policy.max_line_badness_delta,
            policy.max_total_badness_delta,
            policy.max_fallback_ratio_percent
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReflowBatchPriority {
    Viewport,
    NearViewport,
    ColdScrollback,
}

impl ReflowBatchPriority {
    fn as_str(self) -> &'static str {
        match self {
            Self::Viewport => "viewport",
            Self::NearViewport => "near_viewport",
            Self::ColdScrollback => "cold_scrollback",
        }
    }

    fn rationale(self) -> &'static str {
        match self {
            Self::Viewport => "intersects visible viewport",
            Self::NearViewport => "inside overscan window",
            Self::ColdScrollback => "outside overscan window",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReflowBatchPlan {
    logical_range: Range<usize>,
    priority: ReflowBatchPriority,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ViewportReflowPlan {
    batches: Vec<ReflowBatchPlan>,
}

impl ViewportReflowPlan {
    fn full_scan(logical_count: usize) -> Self {
        let mut batches = Vec::new();
        let mut start = 0usize;
        while start < logical_count {
            let end = (start + MAX_REFLOW_BATCH_LOGICAL_LINES).min(logical_count);
            batches.push(ReflowBatchPlan {
                logical_range: start..end,
                priority: ReflowBatchPriority::ColdScrollback,
            });
            start = end;
        }
        Self { batches }
    }

    fn covers_each_logical_line_once(&self, logical_count: usize) -> bool {
        if logical_count == 0 {
            return self.batches.is_empty();
        }
        let mut coverage = vec![0u8; logical_count];
        for batch in &self.batches {
            if batch.logical_range.end > logical_count
                || batch.logical_range.start >= batch.logical_range.end
            {
                return false;
            }
            for idx in batch.logical_range.clone() {
                coverage[idx] = coverage[idx].saturating_add(1);
            }
        }
        coverage.into_iter().all(|count| count == 1)
    }
}

fn ranges_intersect(lhs: &Range<usize>, rhs: &Range<usize>) -> bool {
    lhs.start < rhs.end && rhs.start < lhs.end
}

fn duration_micros_u64(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WrapCacheKey {
    physical_cols: usize,
    dpi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WrapLineCacheKey {
    physical_cols: usize,
    dpi: u32,
    line_len: usize,
    line_shape_hash: [u8; 16],
    badness_scale: u64,
    forced_break_penalty: u64,
    lookahead_limit: usize,
    max_dp_states: usize,
    scorecard_enabled: bool,
}

impl WrapLineCacheKey {
    fn new(line: &Line, physical_cols: usize, dpi: u32, policy: ResizeWrapPolicy) -> Self {
        Self {
            physical_cols,
            dpi,
            line_len: line.len(),
            line_shape_hash: line.compute_shape_hash(),
            badness_scale: policy.kp_cost_model.badness_scale,
            forced_break_penalty: policy.kp_cost_model.forced_break_penalty,
            lookahead_limit: policy.kp_cost_model.lookahead_limit,
            max_dp_states: policy.kp_cost_model.max_dp_states,
            scorecard_enabled: policy.scorecard_enabled,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedWrappedLine {
    lines: Arc<[Line]>,
    scorecard: Option<MonospaceLineWrapScorecard>,
}

#[derive(Debug, Clone)]
struct CachedResizeLines {
    lines: Arc<[Arc<[Line]>]>,
    row_prefix: Arc<std::sync::OnceLock<Arc<[usize]>>>,
    has_images: bool,
    scorecard: Option<ResizeWrapScorecard>,
    gate_payload: Option<String>,
}

impl CachedResizeLines {
    fn row_prefix(&self) -> &Arc<[usize]> {
        self.row_prefix.get_or_init(|| {
            // Counts belong to these immutable chunks, independent of cell
            // seqnos, hyperlink scan state and mutable image payloads.
            #[cfg(test)]
            REFLOW_ROW_PREFIX_BUILDS.with(|count| count.set(count.get() + 1));
            let mut prefix = Vec::with_capacity(self.lines.len().saturating_add(1));
            prefix.push(0);
            let mut total_rows = 0usize;
            for lines in self.lines.iter() {
                total_rows = total_rows.saturating_add(lines.len());
                prefix.push(total_rows);
            }
            Arc::from(prefix)
        })
    }
}

#[derive(Debug, Clone)]
struct LogicalLineWrapCache {
    // Cold preparation relies on exact source-row validation at publication.
    // Until then, an unsigned cache cannot authorize a generic cache lookup.
    // Images and direct source reconstruction retain the fresh-hash path.
    source_signature: Option<u64>,
    // At most one published target, sharing immutable chunks from the most
    // recent layout. Reuse requires exact ordered content equality, not a hash
    // or the publication seqno. Pruning must discard this witness entirely.
    published_target: Option<Arc<[Arc<[Line]>]>>,
    logical_lines: Arc<[CachedLogicalLine]>,
    wrapped_by_key: HashMap<WrapCacheKey, CachedResizeLines>,
    wrap_key_order: VecDeque<WrapCacheKey>,
}

#[derive(Debug, Clone)]
struct CachedLogicalLine {
    line: Line,
    // Shared across preparation snapshots. Content extraction happens once on
    // a compute worker; width changes reuse the immutable token allocation.
    wrap_source: Option<Arc<std::sync::OnceLock<LineWrapLayout>>>,
}

// Bound retained token, width-prefix and break-array slots while physical-row storage still
// coexists with logical content. This is not a bound on the entire terminal or
// externally shared image/attribute payloads. Prefer recent history.
const MAX_RETAINED_WRAP_TOKEN_BYTES: usize = 64 * 1024 * 1024;

fn retained_wrap_token_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        if std::env::var_os("FT_DISABLE_RETAINED_WRAP_TOKENS").is_some_and(|value| value == "1") {
            0
        } else {
            MAX_RETAINED_WRAP_TOKEN_BYTES
        }
    })
}

/// Owned wrap work. This carries no authority to replace terminal state.
/// Capture is performed under the terminal lock; `prepare` runs without it.
pub struct ScreenReflowPreparation {
    snapshot: Screen,
    source_lines: VecDeque<Line>,
    source_cursor: CursorPosition,
    source_logical_cursor: Option<(usize, usize)>,
    source_dpi: u32,
    target: TerminalSize,
    ready: bool,
    applied: bool,
}

impl ScreenReflowPreparation {
    pub fn was_applied(&self) -> bool {
        self.applied
    }

    fn logical_cursor_for(&self, cursor: CursorPosition) -> Option<Option<(usize, usize)>> {
        // The row controls trailing-blank pruning. Same-row cursor movement
        // changes only the offset, while visibility/style/sequence do not
        // change wrap geometry. Exact line validation remains mandatory.
        if cursor.y != self.source_cursor.y || cursor.seqno < self.source_cursor.seqno {
            return None;
        }
        // An absent physical-to-logical mapping is valid in the existing
        // height/ConPTY resize path. Preserve it only for unchanged coordinates;
        // the outer None instead means this preparation cannot be reused.
        let Some((group, column)) = self.source_logical_cursor else {
            return (cursor.x == self.source_cursor.x).then_some(None);
        };
        let prefix = column.checked_sub(self.source_cursor.x)?;
        Some(Some((group, prefix.checked_add(cursor.x)?)))
    }

    pub fn prepare(&mut self, is_cancelled: impl Fn() -> bool) -> bool {
        self.ready = false;
        self.applied = false;
        // Image payloads are internally mutable and cannot be frozen by Line's
        // copy-on-write cells. Keep those screens on the synchronous path.
        if is_cancelled() || self.snapshot.lines.iter().any(Line::has_image_attachments) {
            return false;
        }
        self.source_lines = self.snapshot.lines.reflow_source().clone();
        // Pruning only removes rows after the cursor. Compute its logical
        // prefix on the immutable worker source before that pruning, then
        // reuse it only under the same exact-source authority as the wraps.
        self.source_logical_cursor = self.snapshot.logical_cursor_from_physical(
            self.source_cursor.x,
            self.snapshot.phys_row(self.source_cursor.y),
        );
        self.snapshot
            .prune_resize_trailing_blanks(self.source_cursor);
        if self.target.dpi != self.snapshot.dpi {
            if let Some(cache) = self.snapshot.rewrap_cache.as_mut() {
                Arc::make_mut(cache).clear_wraps();
            }
            self.snapshot.dpi = self.target.dpi;
        }
        self.ready = self
            .snapshot
            .logical_wraps_for_resize(
                self.target.cols.max(1),
                self.source_cursor.seqno,
                false,
                &is_cancelled,
            )
            .is_some();
        if !self.ready || is_cancelled() {
            self.ready = false;
            return false;
        }
        let cache = Arc::make_mut(self.snapshot.rewrap_cache.as_mut().unwrap());
        let key = WrapCacheKey {
            physical_cols: self.target.cols.max(1),
            dpi: self.target.dpi,
        };
        if let Some(wrapped) = cache.wrapped_by_key.get_mut(&key) {
            // Populate once on this worker. A direct uncached resize keeps
            // using its existing scratch prefix, without paying a second pass.
            wrapped.row_prefix();
        }
        self.ready = !is_cancelled();
        self.ready
    }
}

enum WrappedResizeLines {
    Cached(CachedResizeLines),
    Scratch { logical_count: usize },
}

/// A target selected only after exact live-source validation in the resize
/// transaction. It does not grant authority across another terminal mutation.
struct VerifiedPreparedResize {
    wrapped: CachedResizeLines,
    logical_count: usize,
    cache_entries: usize,
    logical_cursor: Option<(usize, usize)>,
}

#[derive(Debug, Clone)]
enum LogicalLineForResize {
    PhysicalLine(usize),
    PhysicalRange {
        range: Range<usize>,
        seqno: SequenceNo,
        logical: std::sync::OnceLock<Line>,
    },
    Owned(Line),
}

#[derive(Debug, Clone)]
struct LogicalLineRebuild {
    logical_lines: Vec<LogicalLineForResize>,
    physical_ranges: Vec<Range<usize>>,
}

#[derive(Debug, Clone)]
enum RewrapScratch {
    PhysicalLine(usize),
    Lines(Vec<Line>),
    SharedLines(Arc<[Line]>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScrollbackSpillOutcome {
    cold_lines_evicted: usize,
    cold_bytes_evicted: usize,
}

#[derive(Debug, Clone, Default)]
struct ScrollbackTieringState {
    warm_line_bytes: VecDeque<usize>,
    warm_bytes: usize,
    warm_spill_lines_total: u64,
    warm_spill_bytes_total: u64,
    cold_spill_lines_total: u64,
    cold_spill_bytes_total: u64,
}

#[derive(Debug, Clone, Default)]
struct ColdScrollbackReflowWorker {
    active_intent: Option<SequenceNo>,
    backlog_depth: usize,
    peak_backlog_depth: usize,
    completion_throughput_lines_per_sec: u64,
    completed_lines_total: u64,
    completed_batches_total: u64,
    cancellation_count: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CursorConsistencyTelemetry {
    checks_passed: u64,
    checks_failed: u64,
}

impl CursorConsistencyTelemetry {
    fn record(&mut self, passed: bool) {
        if passed {
            self.checks_passed = self.checks_passed.saturating_add(1);
        } else {
            self.checks_failed = self.checks_failed.saturating_add(1);
        }
    }

    fn total_checks(&self) -> u64 {
        self.checks_passed.saturating_add(self.checks_failed)
    }
}

impl ColdScrollbackReflowWorker {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn begin_intent(&mut self, seqno: SequenceNo, backlog_depth: usize) {
        if let Some(active_intent) = self.active_intent {
            if active_intent != seqno && self.backlog_depth > 0 {
                self.cancellation_count = self.cancellation_count.saturating_add(1);
            }
        }

        self.active_intent = Some(seqno);
        self.backlog_depth = backlog_depth.min(COLD_SCROLLBACK_BACKLOG_DEPTH_CAP);
        self.peak_backlog_depth = self.peak_backlog_depth.max(self.backlog_depth);
    }

    fn complete_cold_batch(&mut self, seqno: SequenceNo, batch_lines: usize) {
        if self.active_intent != Some(seqno) {
            return;
        }
        self.backlog_depth = self.backlog_depth.saturating_sub(batch_lines);
        self.completed_lines_total = self
            .completed_lines_total
            .saturating_add(batch_lines as u64);
        self.completed_batches_total = self.completed_batches_total.saturating_add(1);
    }

    fn finish_intent(
        &mut self,
        seqno: SequenceNo,
        elapsed: std::time::Duration,
        completed_lines_for_intent: usize,
    ) {
        if self.active_intent != Some(seqno) {
            return;
        }

        self.completion_throughput_lines_per_sec = if completed_lines_for_intent == 0 {
            0
        } else {
            let elapsed_nanos = elapsed.as_nanos().max(1);
            let rate =
                (completed_lines_for_intent as u128).saturating_mul(1_000_000_000) / elapsed_nanos;
            rate.min(u64::MAX as u128) as u64
        };
        self.active_intent = None;
        self.backlog_depth = 0;
    }

    #[cfg(test)]
    fn backlog_depth(&self) -> usize {
        self.backlog_depth
    }

    fn peak_backlog_depth(&self) -> usize {
        self.peak_backlog_depth
    }

    fn completion_throughput_lines_per_sec(&self) -> u64 {
        self.completion_throughput_lines_per_sec
    }

    #[cfg(test)]
    fn completed_lines_total(&self) -> u64 {
        self.completed_lines_total
    }

    #[cfg(test)]
    fn completed_batches_total(&self) -> u64 {
        self.completed_batches_total
    }

    fn cancellation_count(&self) -> u64 {
        self.cancellation_count
    }

    #[cfg(test)]
    fn active_intent(&self) -> Option<SequenceNo> {
        self.active_intent
    }
}

impl LogicalLineWrapCache {
    fn new(source_signature: Option<u64>, logical_lines: Vec<Line>) -> Self {
        Self::with_token_budget(
            source_signature,
            logical_lines,
            retained_wrap_token_budget(),
        )
    }

    fn with_token_budget(
        source_signature: Option<u64>,
        logical_lines: Vec<Line>,
        mut remaining: usize,
    ) -> Self {
        let mut logical_lines: Vec<_> = logical_lines
            .into_iter()
            .rev()
            .map(|line| {
                let bytes = line
                    .len()
                    .checked_mul(
                        std::mem::size_of::<Cell>()
                            + 2 * std::mem::size_of::<u128>()
                            + std::mem::size_of::<bool>(),
                    )
                    // Retained plans own source cells, cumulative widths,
                    // word widths, space flags and a growable break vector.
                    .and_then(|bytes| {
                        line.len()
                            .checked_mul(2)?
                            .max(8)
                            .checked_mul(std::mem::size_of::<usize>())?
                            .checked_add(bytes)
                    })
                    .and_then(|bytes| {
                        bytes.checked_add(
                            std::mem::size_of::<std::sync::OnceLock<LineWrapLayout>>()
                                + std::mem::size_of::<LineWrapWidthPrefixScratch>()
                                + std::mem::size_of::<u128>()
                                // Arc headers for source cells, prefix and
                                // the lazily initialized retained layout.
                                + 6 * std::mem::size_of::<usize>(),
                        )
                    });
                let wrap_source = bytes.filter(|bytes| *bytes <= remaining).map(|bytes| {
                    remaining -= bytes;
                    Arc::new(std::sync::OnceLock::new())
                });
                CachedLogicalLine { line, wrap_source }
            })
            .collect();
        logical_lines.reverse();
        Self {
            source_signature,
            published_target: None,
            logical_lines: Arc::from(logical_lines),
            wrapped_by_key: HashMap::new(),
            wrap_key_order: VecDeque::new(),
        }
    }

    fn matches_published_target(&self, current: &VecDeque<Line>) -> bool {
        self.published_target.as_ref().is_some_and(|chunks| {
            let mut published = chunks.iter().flat_map(|chunk| chunk.iter());
            current.iter().all(|line| {
                published.next().is_some_and(|before| {
                    (reuse_unlinked_scan_state_for_reflow()
                        || line.implicit_hyperlinks_are_scanned()
                            == before.implicit_hyperlinks_are_scanned())
                        && line.is_same_reflow_content(before)
                })
            }) && published.next().is_none()
        })
    }

    fn touch_key(&mut self, key: WrapCacheKey) {
        if let Some(idx) = self.wrap_key_order.iter().position(|k| *k == key) {
            self.wrap_key_order.remove(idx);
        }
        self.wrap_key_order.push_back(key);
    }

    fn get_wrapped(&mut self, key: WrapCacheKey) -> Option<CachedResizeLines> {
        let wrapped = self.wrapped_by_key.get(&key).cloned();
        if wrapped.is_some() {
            self.touch_key(key);
        }
        wrapped
    }

    fn insert_wrapped(
        &mut self,
        key: WrapCacheKey,
        wrapped: Vec<Arc<[Line]>>,
        scorecard: Option<ResizeWrapScorecard>,
        gate_payload: Option<String>,
    ) {
        if !self.wrapped_by_key.contains_key(&key)
            && self.wrapped_by_key.len() >= MAX_WRAP_CACHE_ENTRIES
        {
            if let Some(evicted) = self.wrap_key_order.pop_front() {
                self.wrapped_by_key.remove(&evicted);
            }
        }
        // ImageData may change behind an Arc without mutating a cached Line.
        // Its content-derived shape hash must continue to be computed fresh.
        let has_images = wrapped
            .iter()
            .flat_map(|chunk| chunk.iter())
            .any(Line::has_image_attachments);
        self.wrapped_by_key.insert(
            key,
            CachedResizeLines {
                lines: Arc::from(wrapped),
                row_prefix: Arc::new(std::sync::OnceLock::new()),
                has_images,
                scorecard,
                gate_payload,
            },
        );
        self.touch_key(key);
    }

    fn clear_wraps(&mut self) {
        self.wrapped_by_key.clear();
        self.wrap_key_order.clear();
    }
}

trait ReflowLogicalLine {
    fn line<'a>(&'a self, physical_lines: &'a VecDeque<Line>) -> &'a Line;

    fn clone_line(&self, physical_lines: &VecDeque<Line>) -> Line {
        self.line(physical_lines).clone()
    }

    fn scratch_for_unwrapped(&self, physical_lines: &VecDeque<Line>) -> RewrapScratch;

    fn retained_wrap_source(&self) -> Option<&std::sync::OnceLock<LineWrapLayout>> {
        None
    }
}

impl ReflowLogicalLine for CachedLogicalLine {
    fn line<'a>(&'a self, _physical_lines: &'a VecDeque<Line>) -> &'a Line {
        &self.line
    }

    fn scratch_for_unwrapped(&self, _physical_lines: &VecDeque<Line>) -> RewrapScratch {
        RewrapScratch::Lines(vec![self.line.clone()])
    }

    fn retained_wrap_source(&self) -> Option<&std::sync::OnceLock<LineWrapLayout>> {
        self.wrap_source.as_deref()
    }
}

impl ReflowLogicalLine for LogicalLineForResize {
    fn line<'a>(&'a self, physical_lines: &'a VecDeque<Line>) -> &'a Line {
        match self {
            Self::PhysicalLine(idx) => &physical_lines[*idx],
            Self::PhysicalRange {
                range,
                seqno,
                logical,
            } => logical.get_or_init(|| {
                let rows = physical_lines.range(range.clone());
                Line::try_compact_logical_rows(rows.clone(), *seqno).unwrap_or_else(|| {
                    // Images and the diagnostic eager control retain the
                    // original reconstruction semantics on the same worker.
                    let mut joined: Option<Line> = None;
                    for row in rows {
                        let mut row = row.clone();
                        row.update_last_change_seqno(*seqno);
                        if row.last_cell_was_wrapped() {
                            row.set_last_cell_was_wrapped(false, *seqno);
                        }
                        match &mut joined {
                            Some(line) => line.append_line(row, *seqno),
                            None => joined = Some(row),
                        }
                    }
                    joined.expect("a logical physical range is nonempty")
                })
            }),
            Self::Owned(line) => line,
        }
    }

    fn scratch_for_unwrapped(&self, physical_lines: &VecDeque<Line>) -> RewrapScratch {
        match self {
            Self::PhysicalLine(idx) => RewrapScratch::PhysicalLine(*idx),
            Self::PhysicalRange { .. } => {
                RewrapScratch::Lines(vec![self.line(physical_lines).clone()])
            }
            Self::Owned(line) => RewrapScratch::Lines(vec![line.clone()]),
        }
    }
}

impl ReflowLogicalLine for Line {
    fn line<'a>(&'a self, _physical_lines: &'a VecDeque<Line>) -> &'a Line {
        self
    }

    fn scratch_for_unwrapped(&self, _physical_lines: &VecDeque<Line>) -> RewrapScratch {
        RewrapScratch::Lines(vec![self.clone()])
    }
}

impl RewrapScratch {
    fn row_count(&self) -> usize {
        match self {
            Self::PhysicalLine(_) => 1,
            Self::Lines(lines) => lines.len(),
            Self::SharedLines(lines) => lines.len(),
        }
    }

    fn shared_chunk(&self, physical_lines: &VecDeque<Line>) -> Arc<[Line]> {
        match self {
            Self::PhysicalLine(idx) => Arc::from(vec![physical_lines[*idx].clone()]),
            Self::Lines(lines) => Arc::from(lines.clone()),
            Self::SharedLines(lines) => Arc::clone(lines),
        }
    }
}

impl ScrollbackTieringState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn record_spill(&mut self, line_bytes: usize, warm_max_bytes: usize) -> ScrollbackSpillOutcome {
        let mut outcome = ScrollbackSpillOutcome::default();
        let bounded_line_bytes = line_bytes.max(std::mem::size_of::<Line>());
        self.warm_spill_lines_total = self.warm_spill_lines_total.saturating_add(1);
        self.warm_spill_bytes_total = self
            .warm_spill_bytes_total
            .saturating_add(bounded_line_bytes as u64);

        if warm_max_bytes == 0 {
            self.cold_spill_lines_total = self.cold_spill_lines_total.saturating_add(1);
            self.cold_spill_bytes_total = self
                .cold_spill_bytes_total
                .saturating_add(bounded_line_bytes as u64);
            outcome.cold_lines_evicted = 1;
            outcome.cold_bytes_evicted = bounded_line_bytes;
            return outcome;
        }

        self.warm_line_bytes.push_back(bounded_line_bytes);
        self.warm_bytes = self.warm_bytes.saturating_add(bounded_line_bytes);

        while self.warm_bytes > warm_max_bytes {
            if let Some(evicted) = self.warm_line_bytes.pop_front() {
                self.warm_bytes = self.warm_bytes.saturating_sub(evicted);
                self.cold_spill_lines_total = self.cold_spill_lines_total.saturating_add(1);
                self.cold_spill_bytes_total =
                    self.cold_spill_bytes_total.saturating_add(evicted as u64);
                outcome.cold_lines_evicted = outcome.cold_lines_evicted.saturating_add(1);
                outcome.cold_bytes_evicted = outcome.cold_bytes_evicted.saturating_add(evicted);
            } else {
                self.warm_bytes = 0;
                break;
            }
        }

        outcome
    }

    fn evict_all_warm(&mut self) -> ScrollbackSpillOutcome {
        let mut outcome = ScrollbackSpillOutcome::default();

        while let Some(evicted) = self.warm_line_bytes.pop_front() {
            self.warm_bytes = self.warm_bytes.saturating_sub(evicted);
            self.cold_spill_lines_total = self.cold_spill_lines_total.saturating_add(1);
            self.cold_spill_bytes_total =
                self.cold_spill_bytes_total.saturating_add(evicted as u64);
            outcome.cold_lines_evicted = outcome.cold_lines_evicted.saturating_add(1);
            outcome.cold_bytes_evicted = outcome.cold_bytes_evicted.saturating_add(evicted);
        }

        self.warm_bytes = 0;
        outcome
    }

    fn warm_resident_lines(&self) -> usize {
        self.warm_line_bytes.len()
    }
}

/// `scrollback_size` and `scrollback_tier_config` of a configuration,
/// captured when the configuration is installed and at the start of every
/// parse batch (ft-yccm0.2.4). The GUI's `TermConfig` locks a mutex and
/// clones an `Arc` per read, and scrolling used to read these several times
/// per row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrollbackPolicy {
    size: usize,
    tier: crate::config::ScrollbackTierConfig,
}

impl ScrollbackPolicy {
    fn capture(config: &dyn TerminalConfiguration) -> Self {
        Self {
            size: config.scrollback_size(),
            tier: config.scrollback_tier_config(),
        }
    }
}

/// ft-yccm0.6 A/B switches for the scrollback path, read once from the
/// environment; each is on unless set to 0. For measurements only:
/// - `FT_SCROLLBACK_COLD_GEOMETRY=0` skips the wrap-geometry capture of every
///   row spilled to the cold sink (`record_cold_geometry_row`). The cold
///   geometry index stays empty, as after a capture that fails, and a cold
///   rewrap takes its no-geometry path.
/// - `FT_SCROLLBACK_WARM_COMPRESS=0` keeps rows that scroll into scrollback in
///   the storage they had instead of compressing them. Uncompressed rows
///   count more bytes, so the warm budget also spills sooner.
fn scrollback_switch_on(value: Option<&std::ffi::OsStr>) -> bool {
    !value.is_some_and(|value| value == "0")
}

#[cfg(feature = "use_serde")]
fn cold_geometry_capture_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        scrollback_switch_on(std::env::var_os("FT_SCROLLBACK_COLD_GEOMETRY").as_deref())
    })
}

/// What a line-feed flood's scrolls share, from
/// [`Screen::flood_scroll_plan`] (ft-wd6cy).
pub(crate) struct FloodScroll {
    max_allowed: usize,
    compress: bool,
}

pub(crate) fn scrollback_compression_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        scrollback_switch_on(std::env::var_os("FT_SCROLLBACK_WARM_COMPRESS").as_deref())
    })
}

fn scrollback_hot_size(policy: &ScrollbackPolicy, allow_scrollback: bool) -> usize {
    if !allow_scrollback {
        return 0;
    }
    let total = policy.size;
    let tier = policy.tier;
    if !tier.enabled {
        return total;
    }
    if total == 0 {
        return 0;
    }
    tier.hot_lines.max(1).min(total)
}

#[cfg(feature = "use_serde")]
fn accumulate_checkpoint_usage(
    current: &mut usize,
    additional: usize,
    maximum: usize,
    resource: &'static str,
) -> Result<(), ScreenCheckpointCaptureError> {
    let observed = current
        .checked_add(additional)
        .ok_or(ScreenCheckpointCaptureError::ArithmeticOverflow(resource))?;
    if observed > maximum {
        return Err(ScreenCheckpointCaptureError::ResourceLimit {
            resource,
            observed,
            maximum,
        });
    }
    *current = observed;
    Ok(())
}

/// Charge a whole line, or nothing if it does not fit.
#[cfg(feature = "use_serde")]
fn charge_checkpoint_line(
    line: &Line,
    limits: &ScreenCheckpointLimits,
    usage: &mut ScreenCheckpointUsage,
) -> Result<(), ScreenCheckpointCaptureError> {
    let mut charged = *usage;
    inspect_checkpoint_line(line, limits, &mut charged)?;
    *usage = charged;
    Ok(())
}

/// Say once per process that a checkpoint is leaving history out: those rows
/// then depend on the pane's store, with no other sign of why they could go.
#[cfg(feature = "use_serde")]
fn note_history_over_checkpoint_limits(rows: usize) {
    static NOTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !NOTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        warn!(
            "scrollback is over what a recovery checkpoint holds, here by {rows} rows; a restore \
             keeps them from the pane's store if the store still matches, and otherwise brings \
             back only the newest rows"
        );
    }
}

#[cfg(feature = "use_serde")]
fn inspect_checkpoint_line(
    line: &Line,
    limits: &ScreenCheckpointLimits,
    usage: &mut ScreenCheckpointUsage,
) -> Result<(), ScreenCheckpointCaptureError> {
    if !limits.allow_images && line.has_image_attachments() {
        return Err(ScreenCheckpointCaptureError::UnsupportedGraphicsState);
    }
    accumulate_checkpoint_usage(&mut usage.lines, 1, limits.max_total_lines, "screen_lines")?;
    accumulate_checkpoint_usage(
        &mut usage.retained_capture_bytes,
        limits.estimated_bytes_per_line,
        limits.max_retained_capture_bytes,
        "retained_capture_bytes",
    )?;
    accumulate_checkpoint_usage(
        &mut usage.cells,
        line.len(),
        limits.max_total_cells,
        "screen_cells",
    )?;
    let cell_structural_bytes = line
        .len()
        .checked_mul(limits.estimated_bytes_per_cell)
        .ok_or(ScreenCheckpointCaptureError::ArithmeticOverflow(
            "retained_capture_bytes",
        ))?;
    accumulate_checkpoint_usage(
        &mut usage.retained_capture_bytes,
        cell_structural_bytes,
        limits.max_retained_capture_bytes,
        "retained_capture_bytes",
    )?;

    let mut semantic_cells = 0usize;
    for cell in line.visible_cells() {
        accumulate_checkpoint_usage(
            &mut usage.cell_records,
            1,
            limits.max_total_cell_records,
            "screen_cell_records",
        )?;
        let width = cell.width();
        if !(1..=2).contains(&width) {
            return Err(ScreenCheckpointCaptureError::InvalidLineGeometry);
        }
        // A protected cell would come back unprotected.
        if !limits.allow_protection && cell.attrs().protected() {
            return Err(ScreenCheckpointCaptureError::UnsupportedCharacterProtection);
        }
        semantic_cells = semantic_cells.checked_add(width).ok_or(
            ScreenCheckpointCaptureError::ArithmeticOverflow("semantic_line_cells"),
        )?;

        let text_bytes = cell.str().len();
        if text_bytes > limits.max_string_bytes {
            return Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "cell_text_bytes",
                observed: text_bytes,
                maximum: limits.max_string_bytes,
            });
        }
        accumulate_checkpoint_usage(
            &mut usage.cell_text_bytes,
            text_bytes,
            limits.max_total_cell_text_bytes,
            "cell_text_bytes",
        )?;
        accumulate_checkpoint_usage(
            &mut usage.retained_capture_bytes,
            text_bytes,
            limits.max_retained_capture_bytes,
            "retained_capture_bytes",
        )?;

        if let Some(link) = cell.attrs().hyperlink() {
            if link.params().len() > limits.max_hyperlink_params_per_link {
                return Err(ScreenCheckpointCaptureError::ResourceLimit {
                    resource: "hyperlink_params_per_link",
                    observed: link.params().len(),
                    maximum: limits.max_hyperlink_params_per_link,
                });
            }
            accumulate_checkpoint_usage(
                &mut usage.hyperlink_params,
                link.params().len(),
                limits.max_total_hyperlink_params,
                "hyperlink_params",
            )?;

            let mut link_bytes = link.uri().len();
            if link.uri().len() > limits.max_string_bytes {
                return Err(ScreenCheckpointCaptureError::ResourceLimit {
                    resource: "hyperlink_uri_bytes",
                    observed: link.uri().len(),
                    maximum: limits.max_string_bytes,
                });
            }
            for (key, value) in link.params() {
                if key.len() > limits.max_string_bytes {
                    return Err(ScreenCheckpointCaptureError::ResourceLimit {
                        resource: "hyperlink_param_key_bytes",
                        observed: key.len(),
                        maximum: limits.max_string_bytes,
                    });
                }
                if value.len() > limits.max_string_bytes {
                    return Err(ScreenCheckpointCaptureError::ResourceLimit {
                        resource: "hyperlink_param_value_bytes",
                        observed: value.len(),
                        maximum: limits.max_string_bytes,
                    });
                }
                link_bytes = link_bytes
                    .checked_add(key.len())
                    .and_then(|bytes| bytes.checked_add(value.len()))
                    .ok_or(ScreenCheckpointCaptureError::ArithmeticOverflow(
                        "hyperlink_bytes",
                    ))?;
            }
            accumulate_checkpoint_usage(
                &mut usage.hyperlink_bytes,
                link_bytes,
                limits.max_total_hyperlink_bytes,
                "hyperlink_bytes",
            )?;
            accumulate_checkpoint_usage(
                &mut usage.retained_capture_bytes,
                link_bytes,
                limits.max_retained_capture_bytes,
                "retained_capture_bytes",
            )?;
        }
    }

    if semantic_cells != line.len() {
        return Err(ScreenCheckpointCaptureError::InvalidLineGeometry);
    }
    Ok(())
}

impl Screen {
    #[cfg(feature = "use_serde")]
    fn fragments_match_interval(
        fragments: &ColdRowFragments,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        now: &crate::config::ScrollbackInterval,
    ) -> bool {
        if !Arc::ptr_eq(&fragments.sink, sink) {
            return false;
        }
        let Some(rows) = now.rows() else {
            return true;
        };
        let mut retained = fragments.rows.range(rows);
        let Some((&first, _)) = retained.next() else {
            return true;
        };
        let last = retained.next_back().map_or(first, |(&key, _)| key);
        last.checked_add(1)
            .is_some_and(|end| now.retains(&fragments.interval, first..end))
    }

    #[cfg(feature = "use_serde")]
    fn same_cold_fragments(&self, previous: &Option<Arc<ColdRowFragments>>) -> bool {
        match (&self.cold_row_fragments, previous) {
            (None, None) => true,
            (Some(now), Some(before)) => Arc::ptr_eq(now, before),
            _ => false,
        }
    }

    /// Capture only a complete resident-head logical group wholly above the
    /// live viewport. This transaction cannot move an active/saved cursor.
    /// Visible-head seams require the separate cursor-anchor transaction.
    #[cfg(feature = "use_serde")]
    pub fn capture_cold_seam_reflow(&self) -> anyhow::Result<Option<ColdSeamReflow>> {
        self.capture_cold_seam_reflow_before(self.lines.len().saturating_sub(self.physical_rows))
    }

    /// The terminal may authorize completed visible rows before its cursor.
    /// The exclusive bound must be checked again against the live cursor at
    /// installation; screen-only callers can authorize historical rows only.
    #[cfg(feature = "use_serde")]
    pub(crate) fn capture_cold_seam_reflow_before(
        &self,
        resident_end: usize,
    ) -> anyhow::Result<Option<ColdSeamReflow>> {
        use crate::config::ScrollbackIntervalCapture;
        if !self.allow_scrollback || self.recovery_scrollback.is_some() {
            return Ok(None);
        }
        let Some(sink) = self.config.scrollback_spill_sink() else {
            return Ok(None);
        };
        let interval = match sink.try_capture_scrollback_interval() {
            ScrollbackIntervalCapture::Ready(interval) => interval,
            ScrollbackIntervalCapture::Busy => anyhow::bail!(ColdReadMetadataBusy),
            ScrollbackIntervalCapture::Unavailable => {
                anyhow::bail!("cold seam metadata unavailable");
            }
        };
        let frontier = self.phys_to_stable_row_index(0);
        let Some(rows) = interval.rows() else {
            return Ok(None);
        };
        if rows.start >= frontier {
            return Ok(None);
        }
        anyhow::ensure!(rows.end >= frontier, "cold seam discontinuity");
        if let Some(fragments) = &self.cold_row_fragments {
            anyhow::ensure!(
                Self::fragments_match_interval(fragments, &sink, &interval),
                "cold seam source replaced"
            );
            if fragments.aligned_at(
                frontier,
                self.physical_cols,
                self.dpi,
                self.resize_wrap_policy,
            ) && fragments.alignment_retained(&interval)
            {
                return Ok(None);
            }
        }
        let maximum = resident_end
            .min(self.lines.len())
            .min(ScreenLineRead::MAX_ROWS - 1);
        let mut budget = LineReadCaptureBudget::default();
        let mut count = None;
        for index in 0..maximum {
            let line = self.render_row(index).expect("validated resident range");
            // Vector tail lookup visits visible cells; clustered tail lookup
            // is constant-time. Conservatively charge columns for both before
            // inspecting either, sharing the eventual snapshot work budget.
            budget.work_left = budget
                .work_left
                .checked_sub(line.len().max(1))
                .ok_or_else(|| anyhow::anyhow!("cold seam boundary work limit"))?;
            if !line.last_cell_was_wrapped() {
                count = Some(index + 1);
                break;
            }
        }
        let Some(count) = count else {
            return Ok(None);
        };
        let resident = self
            .capture_resident_rows(0..count, &mut budget)
            .ok_or_else(|| anyhow::anyhow!("cold seam resident snapshot limit"))?;
        Ok(Some(ColdSeamReflow {
            witness: self.capture_coordinate_witness(),
            sink,
            interval,
            frontier,
            resident,
            previous: self.cold_row_fragments.clone(),
            policy: self.resize_wrap_policy,
            replacement: None,
            selection_source_lengths: Vec::new(),
            source: None,
            retired_layout: None,
            cursor: None,
        }))
    }

    /// Commit under the caller's exact pane/resize authority and terminal
    /// lock. Swaps retain all displaced payloads in the worker-owned plan.
    #[cfg(feature = "use_serde")]
    pub fn install_cold_seam_reflow(
        &mut self,
        prepared: &mut ColdSeamReflow,
        seqno: SequenceNo,
    ) -> anyhow::Result<bool> {
        self.install_cold_seam_reflow_before(
            prepared,
            seqno,
            self.lines.len().saturating_sub(self.physical_rows),
        )
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn install_cold_seam_reflow_before(
        &mut self,
        prepared: &mut ColdSeamReflow,
        seqno: SequenceNo,
        resident_end: usize,
    ) -> anyhow::Result<bool> {
        use crate::config::ScrollbackIntervalCapture;
        if seqno == SequenceNo::MAX
            || prepared.replacement.is_none()
            || !self.matches_coordinate_witness(&prepared.witness)
            || !self.same_cold_fragments(&prepared.previous)
            || self.phys_to_stable_row_index(0) != prepared.frontier
            || prepared.resident.len() > resident_end.min(self.lines.len())
            || !self
                .lines
                .range(0..prepared.resident.len())
                .zip(&prepared.resident)
                .all(|(now, before)| now.is_same_reflow_source(before))
        {
            return Ok(false);
        }
        let Some(sink) = self.config.scrollback_spill_sink() else {
            return Ok(false);
        };
        if !Arc::ptr_eq(&sink, &prepared.sink) {
            return Ok(false);
        }
        let now = match sink.try_capture_scrollback_interval() {
            ScrollbackIntervalCapture::Ready(now) => now,
            ScrollbackIntervalCapture::Busy => anyhow::bail!(ColdReadMetadataBusy),
            ScrollbackIntervalCapture::Unavailable => return Ok(false),
        };
        let Some(source) = prepared.source.as_ref() else {
            return Ok(false);
        };
        if !now.retains(&prepared.interval, source.clone()) {
            return Ok(false);
        }
        let Some((replacement, rows)) = prepared.replacement.as_mut() else {
            return Ok(false);
        };
        let source_lengths = &prepared.selection_source_lengths;
        let source_resident = &prepared.resident;
        let frontier = prepared.frontier;
        if !Self::fragments_match_interval(replacement, &sink, &now) {
            return Ok(false);
        }
        let mut anchors = std::mem::take(&mut self.selection_anchors);
        anchors.0.retain_mut(|entry| {
            if entry.owner.strong_count() == 0
                || !self.matches_coordinate_witness(&entry.witness)
                || !self.selection_entry_rows_unchanged(entry)
                || !self.selection_anchor_points_are_resident(&entry.points)
            {
                return false;
            }
            let Some(old_cold_cells) = source_lengths
                .iter()
                .try_fold(0usize, |sum, len| sum.checked_add(*len))
            else {
                return false;
            };
            for index in 0..3 {
                let logical = if let Some(cold) = &entry.cold_points[index] {
                    if !std::ptr::addr_eq(Arc::as_ptr(&sink), cold.group.sink.as_ptr())
                        || !now.retains(&cold.group.interval, cold.group.source.clone())
                        || !cold.group.matches_fragments(&self.cold_row_fragments)
                    {
                        return false;
                    }
                    if source.contains(&cold.group.source.start) {
                        let Ok(offset) = usize::try_from(cold.group.source.start - source.start)
                        else {
                            return false;
                        };
                        let Some(prefix) = source_lengths.get(..offset).and_then(|lengths| {
                            lengths
                                .iter()
                                .try_fold(0usize, |sum, len| sum.checked_add(*len))
                        }) else {
                            return false;
                        };
                        let Some(cells) = prefix.checked_add(cold.group.cells) else {
                            return false;
                        };
                        Some((cells, cold.before))
                    } else {
                        // The seam copies fragments outside its source range
                        // without changing their cells. Rebind only after the
                        // old identity and retained interval passed above.
                        let cold = entry.cold_points[index].as_mut().unwrap();
                        cold.group.fragments = replacement
                            .rows
                            .range(cold.group.source.clone())
                            .next()
                            .map(|_| Arc::downgrade(replacement));
                        continue;
                    }
                } else if let Some(point) = entry.points[index] {
                    let Some(row) = self.stable_row_to_phys(point.row) else {
                        return false;
                    };
                    if row >= source_resident.len() {
                        continue;
                    }
                    let Some(cells) = source_resident[..row]
                        .iter()
                        .try_fold(old_cold_cells, |sum, line| sum.checked_add(line.len()))
                        .and_then(|sum| sum.checked_add(point.column.unwrap_or(0)))
                    else {
                        return false;
                    };
                    Some((
                        cells,
                        point.column.is_none() && entry.normalized_start != Some(index),
                    ))
                } else {
                    None
                };
                let Some((mut remaining, before)) = logical else {
                    continue;
                };
                let mut mapped = false;
                for (&row, line) in replacement.rows.range(source.clone()) {
                    if remaining < line.len() {
                        entry.cold_points[index] = Some(ColdSelectionPointAnchor {
                            group: ColdViewportAnchor {
                                sink: Arc::downgrade(&sink),
                                interval: now.clone(),
                                source: row..row + 1,
                                cells: remaining,
                                fragments: Some(Arc::downgrade(replacement)),
                            },
                            before,
                        });
                        entry.points[index] = None;
                        mapped = true;
                        break;
                    }
                    remaining -= line.len();
                }
                if mapped {
                    continue;
                }
                for (row, line) in rows.iter().enumerate() {
                    if remaining < line.len() || row + 1 == rows.len() {
                        entry.points[index] = Some(SelectionAnchorCoordinate {
                            row: frontier + row as StableRowIndex,
                            column: if before {
                                remaining.checked_sub(1)
                            } else {
                                Some(remaining)
                            },
                        });
                        entry.cold_points[index] = None;
                        mapped = true;
                        break;
                    }
                    remaining -= line.len();
                }
                if !mapped {
                    return false;
                }
            }
            true
        });
        for (live, replacement) in self.lines.range_mut(0..rows.len()).zip(rows) {
            replacement.update_last_change_seqno(seqno);
            std::mem::swap(live, replacement);
        }
        let previous = self.cold_row_fragments.replace(Arc::clone(replacement));
        prepared.previous = previous;
        prepared.retired_layout = self.cold_visual_layout.take();
        self.invalidate_layout_witnesses();
        self.cold_visual_seqno = seqno;
        self.finish_selection_anchor_resize(anchors, seqno);
        Ok(true)
    }
    #[cfg(feature = "use_serde")]
    fn capture_resident_rows(
        &self,
        range: Range<usize>,
        budget: &mut LineReadCaptureBudget,
    ) -> Option<Vec<Line>> {
        if let Some(rows) = self.lines.page() {
            rows.charge_snapshot_views(
                range.clone(),
                &mut budget.bytes_left,
                &mut budget.work_left,
            )?;
        }
        Line::try_clone_rows_for_snapshot(
            self.lines.range(range),
            &mut budget.bytes_left,
            &mut budget.work_left,
        )
    }

    /// Capture a bounded request without invoking any blocking sink method.
    #[cfg(feature = "use_serde")]
    pub fn capture_line_read(
        &self,
        requested: Range<StableRowIndex>,
    ) -> anyhow::Result<ScreenLineRead> {
        self.capture_line_read_with_budget(requested, &mut LineReadCaptureBudget::default())
    }

    #[cfg(feature = "use_serde")]
    pub fn capture_line_read_with_budget(
        &self,
        requested: Range<StableRowIndex>,
        budget: &mut LineReadCaptureBudget,
    ) -> anyhow::Result<ScreenLineRead> {
        use crate::config::ScrollbackIntervalCapture;
        let count = requested.end.saturating_sub(requested.start).max(0) as usize;
        anyhow::ensure!(count <= ScreenLineRead::MAX_ROWS, "line read row limit");
        let hot_top = self.phys_to_stable_row_index(0);
        let newest = self.phys_to_stable_row_index(self.lines.len());
        let mut oldest = hot_top;
        let mut oldest_is_known = true;
        let mut cold = None;
        if self.allow_scrollback {
            if let Some(sink) = self.config.scrollback_spill_sink() {
                match sink.try_capture_scrollback_interval() {
                    ScrollbackIntervalCapture::Ready(interval) => {
                        if requested.start < hot_top {
                            if let Some(fragments) = &self.cold_row_fragments {
                                anyhow::ensure!(
                                    Self::fragments_match_interval(fragments, &sink, &interval),
                                    "cold fragment source replaced"
                                );
                            }
                        }
                        if let Some(rows) = interval.rows() {
                            // A missing cold/hot seam is not permission to rebase
                            // a requested cold row onto resident row zero.
                            anyhow::ensure!(rows.end >= hot_top, "cold read discontinuity");
                            oldest = rows.start.min(hot_top);
                            if let Some(layout) = self.cold_visual_layout_for_interval(&interval) {
                                oldest = layout.visual.start;
                            }
                        }
                        cold = Some((sink, interval));
                    }
                    _ if requested.start >= hot_top && requested.end <= newest => {
                        oldest_is_known = false;
                    }
                    ScrollbackIntervalCapture::Busy => anyhow::bail!(ColdReadMetadataBusy),
                    ScrollbackIntervalCapture::Unavailable => {
                        anyhow::bail!("cold read metadata unavailable");
                    }
                }
            }
        }
        let len = count.min(newest.saturating_sub(oldest).max(0) as usize);
        let first = if count == 0 {
            requested.start
        } else if requested.end > newest {
            newest.saturating_sub(len as StableRowIndex).max(oldest)
        } else {
            requested.start.max(oldest)
        };
        let end = first
            .checked_add(len as StableRowIndex)
            .ok_or_else(|| anyhow::anyhow!("line read range overflow"))?;
        let resident_first = first.max(hot_top).min(end);
        let resident = if resident_first < end {
            let start = self
                .stable_row_to_phys(resident_first)
                .ok_or_else(|| anyhow::anyhow!("resident read unavailable"))?;
            let stop = start + (end - resident_first) as usize;
            anyhow::ensure!(stop <= self.lines.len(), "resident read unavailable");
            self.capture_resident_rows(start..stop, budget)
                .ok_or_else(|| anyhow::anyhow!("resident snapshot allocation/work limit"))?
        } else {
            Vec::new()
        };
        let layout = if first < resident_first {
            let stored = cold.as_ref().and_then(|(sink, interval)| {
                self.capture_stored_physical_layout(sink, interval, hot_top, budget)
            });
            stored.or_else(|| {
                cold.as_ref()
                    .and_then(|(_, interval)| self.cold_visual_layout_for_interval(interval))
                    .filter(|layout| resident_first <= layout.visual.end)
                    .and_then(|_| self.cold_visual_layout.as_ref().map(Arc::clone))
            })
        } else {
            None
        };
        let geometry = if first < resident_first && layout.is_none() {
            cold.as_ref().and_then(|(sink, interval)| {
                self.capture_cold_geometry(sink, interval, hot_top, budget)
            })
        } else {
            None
        };
        Ok(ScreenLineRead {
            witness: self.capture_coordinate_witness(),
            layout_seqno: self.cold_visual_seqno,
            first,
            end,
            resident_first,
            resident,
            cold,
            hydrated: Vec::new(),
            selection_source_lengths: Vec::new(),
            payload_bytes: 0,
            complete: false,
            cold_context: None,
            rendered: None,
            hot_top,
            visible_top: self
                .phys_to_stable_row_index(self.lines.len().saturating_sub(self.physical_rows)),
            known_resident_history_start: (oldest_is_known && oldest == hot_top).then_some(hot_top),
            wrap_policy: self.resize_wrap_policy,
            layout,
            logical_view: None,
            index_budget_exhausted: Arc::clone(&self.cold_index_budget_exhausted),
            attempted_index: !self
                .cold_index_budget_exhausted
                .load(std::sync::atomic::Ordering::Acquire),
            fragments: self.cold_row_fragments.clone(),
            geometry,
            wait_for_shared_geometry: true,
            requested_physical_rows_only: false,
        })
    }

    #[cfg(feature = "use_serde")]
    fn capture_cold_geometry(
        &self,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: &crate::config::ScrollbackInterval,
        frontier: StableRowIndex,
        budget: &mut LineReadCaptureBudget,
    ) -> Option<ColdGeometrySnapshot> {
        let index = self.cold_geometry_index.as_ref()?;
        let retained = interval.rows()?;
        if !Arc::ptr_eq(sink, &index.sink)
            || index.source.start > retained.start
            || index.source.end != frontier
            || !interval.retains(&index.interval, retained.start..frontier)
        {
            return None;
        }
        let skip = usize::try_from(retained.start.checked_sub(index.source.start)?).ok()?;
        let count = usize::try_from(frontier.checked_sub(retained.start)?).ok()?;
        let absolute_skip = index.head_skip.checked_add(skip)?;
        let page_skip = absolute_skip / ColdGeometryIndex::PAGE_ROWS;
        let page_count = index.pages.len().checked_sub(page_skip)?;
        if count == 0 || page_count > budget.work_left {
            return None;
        }
        let bytes = page_count
            .checked_mul(std::mem::size_of::<Arc<ColdGeometryPage>>())?
            .checked_add(std::mem::size_of::<ColdGeometrySnapshot>())?;
        if bytes > budget.bytes_left {
            return None;
        }
        let mut pages = Vec::new();
        pages.try_reserve_exact(page_count).ok()?;
        let actual_bytes = pages
            .capacity()
            .checked_mul(std::mem::size_of::<Arc<ColdGeometryPage>>())?
            .checked_add(std::mem::size_of::<ColdGeometrySnapshot>())?;
        if actual_bytes > budget.bytes_left {
            return None;
        }
        pages.extend(index.pages.iter().skip(page_skip).cloned());
        budget.work_left -= page_count;
        budget.bytes_left -= actual_bytes;
        Some(ColdGeometrySnapshot {
            source: retained.start..frontier,
            pages,
            head_skip: absolute_skip % ColdGeometryIndex::PAGE_ROWS,
            row_count: count,
            calculation: Arc::clone(&index.calculation),
        })
    }

    #[cfg(feature = "use_serde")]
    fn admitted_stored_physical_layout(
        &self,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: &crate::config::ScrollbackInterval,
        frontier: StableRowIndex,
    ) -> Option<&StoredPhysicalLayout> {
        let stored = self.stored_physical_layout.as_ref()?;
        let retained = interval.rows()?;
        if self.cold_row_fragments.is_some()
            || self
                .cold_visual_layout_for_interval(interval)
                .is_some_and(|layout| !layout.stored_physical())
            || !Arc::ptr_eq(sink, &stored.sink)
            || !self.matches_coordinate_witness(&stored.witness)
            || stored.source.start > retained.start
            || stored.source.end != frontier
            || !interval.retains(&stored.interval, retained.start..frontier)
        {
            return None;
        }
        Some(stored)
    }

    #[cfg(feature = "use_serde")]
    fn capture_stored_physical_layout(
        &self,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: &crate::config::ScrollbackInterval,
        frontier: StableRowIndex,
        budget: &mut LineReadCaptureBudget,
    ) -> Option<Arc<ColdVisualLayout>> {
        let stored = self.admitted_stored_physical_layout(sink, interval, frontier)?;
        let retained = interval.rows()?;
        if let Some(layout) = self.cold_visual_layout.as_ref().filter(|layout| {
            layout.stored_physical()
                && layout.source == (retained.start..frontier)
                && self.matches_coordinate_witness(&layout.witness)
                && interval.retains(&layout.interval, layout.source.clone())
        }) {
            return Some(Arc::clone(layout));
        }
        let count = stored.groups.len();
        let bytes = count
            .checked_mul(std::mem::size_of::<(
                Range<StableRowIndex>,
                Range<StableRowIndex>,
            )>())?
            .checked_add(
                std::mem::size_of::<ColdVisualLayout>() + 2 * std::mem::size_of::<usize>(),
            )?;
        if count > budget.work_left || bytes > budget.bytes_left {
            return None;
        }
        let mut groups = Vec::with_capacity(count);
        for group in &stored.groups {
            let source = group.start.max(retained.start)..group.end.min(frontier);
            if source.start < source.end {
                groups.push((source.clone(), source));
            }
        }
        budget.work_left -= count;
        budget.bytes_left -= bytes;
        Some(Arc::new(ColdVisualLayout {
            kind: ColdVisualLayoutKind::StoredPhysical {
                open_tail: stored.open_tail,
            },
            source: retained.start..frontier,
            visual: retained.start..frontier,
            resident_frontier: frontier,
            groups,
            witness: stored.witness.clone(),
            interval: interval.clone(),
        }))
    }

    /// Call under the terminal lock, in the same critical section as publication.
    #[cfg(feature = "use_serde")]
    pub fn validates_line_read(&self, read: &ScreenLineRead) -> bool {
        self.try_validate_line_read(read).unwrap_or(false)
    }

    /// Plan the read needed to resolve a retained viewport anchor. With current
    /// geometry this is its complete logical group. Otherwise request the last
    /// cold row to rebuild geometry on the hydration worker before locating the
    /// group. The refresh range is never a resolved viewport position.
    /// Busy source metadata defers a paint; invalidated sources drop the anchor.
    #[cfg(feature = "use_serde")]
    pub fn cold_viewport_anchor_read_range(
        &self,
        anchor: &ColdViewportAnchor,
    ) -> Result<Option<Range<StableRowIndex>>, ColdReadMetadataBusy> {
        let Some(sink) = self.config.scrollback_spill_sink() else {
            return Ok(None);
        };
        if !std::ptr::addr_eq(Arc::as_ptr(&sink), anchor.sink.as_ptr())
            || !anchor.matches_fragments(&self.cold_row_fragments)
        {
            return Ok(None);
        }
        let interval = match sink.try_capture_scrollback_interval() {
            crate::config::ScrollbackIntervalCapture::Ready(interval) => interval,
            crate::config::ScrollbackIntervalCapture::Busy => return Err(ColdReadMetadataBusy),
            crate::config::ScrollbackIntervalCapture::Unavailable => return Ok(None),
        };
        if !interval.retains(&anchor.interval, anchor.source.clone()) {
            return Ok(None);
        }
        if let Some(layout) = self.cold_visual_layout_for_interval(&interval) {
            return Ok(layout.viewport_anchor_group(anchor));
        }
        // Appending output can invalidate a reflowed layout without scheduling
        // a resize worker. Bootstrap from the oldest reachable row, as the
        // resize worker does: the tail can belong to an unfinished cold/hot
        // seam and cannot be hydrated from the closed-group index.
        let frontier = self.phys_to_stable_row_index(0);
        let rows = interval.rows().ok_or(ColdReadMetadataBusy)?;
        let last = frontier.checked_sub(1).ok_or(ColdReadMetadataBusy)?;
        if last < rows.start || frontier > rows.end {
            return Err(ColdReadMetadataBusy);
        }
        Ok(Some(StableRowIndex::MIN..StableRowIndex::MIN + 1))
    }

    /// Plan only this endpoint's complete group, or the bounded geometry
    /// refresh needed to find it. Busy and invalid remain distinct outcomes.
    #[cfg(feature = "use_serde")]
    pub fn cold_selection_anchor_read_range(
        &self,
        anchor: &ColdSelectionPointAnchor,
    ) -> Result<Option<Range<StableRowIndex>>, ColdReadMetadataBusy> {
        let group = &anchor.group;
        let Some(sink) = self.config.scrollback_spill_sink() else {
            return Ok(None);
        };
        if !std::ptr::addr_eq(Arc::as_ptr(&sink), group.sink.as_ptr())
            || !group.matches_fragments(&self.cold_row_fragments)
        {
            return Ok(None);
        }
        let interval = match sink.try_capture_scrollback_interval() {
            crate::config::ScrollbackIntervalCapture::Ready(interval) => interval,
            crate::config::ScrollbackIntervalCapture::Busy => return Err(ColdReadMetadataBusy),
            crate::config::ScrollbackIntervalCapture::Unavailable => return Ok(None),
        };
        if !interval.retains(&group.interval, group.source.clone()) {
            return Ok(None);
        }
        if let Some(layout) = self.cold_visual_layout_for_interval(&interval) {
            // A retained open seam can temporarily be absent from a closed
            // layout. Its source identity remains valid while the seam worker
            // completes; absence is not evidence of pruning or replacement.
            return layout
                .groups
                .iter()
                .find(|(source, _)| source.contains(&group.source.start))
                .map(|(_, visual)| Some(visual.clone()))
                .ok_or(ColdReadMetadataBusy);
        }
        let frontier = self.phys_to_stable_row_index(0);
        let rows = interval.rows().ok_or(ColdReadMetadataBusy)?;
        let last = frontier.checked_sub(1).ok_or(ColdReadMetadataBusy)?;
        if last < rows.start || frontier > rows.end {
            return Err(ColdReadMetadataBusy);
        }
        // Capture clamps this one-row probe to the oldest reachable row. The
        // tail may be an unfinished seam, so retrying it cannot bootstrap the
        // closed-group layout needed by an otherwise retained selection.
        Ok(Some(StableRowIndex::MIN..StableRowIndex::MIN + 1))
    }

    /// Publication callers that can retry must distinguish transient metadata
    /// contention from a read whose source is no longer valid. Paint callers
    /// may use `validates_line_read` to defer either refusal.
    #[cfg(feature = "use_serde")]
    pub fn try_validate_line_read(
        &self,
        read: &ScreenLineRead,
    ) -> Result<bool, ColdReadMetadataBusy> {
        if !read.complete || read.row_count() != read.end.saturating_sub(read.first) as usize {
            return Ok(false);
        }
        self.validates_line_read_source(read)
    }

    #[cfg(feature = "use_serde")]
    fn validates_line_read_source(
        &self,
        read: &ScreenLineRead,
    ) -> Result<bool, ColdReadMetadataBusy> {
        use crate::config::ScrollbackIntervalCapture;
        // Which check refused a read: enable with
        // RUST_LOG=frankenterm_term::line_read=debug (a refused chunk is
        // what makes a text read restart, ft-ukqe3).
        let refused = |reason: &str| {
            log::debug!(target: "frankenterm_term::line_read", "line read refused: {reason}");
            Ok(false)
        };
        if !self.matches_coordinate_witness(&read.witness) {
            return refused("coordinate witness replaced");
        }
        if !self.same_cold_fragments(&read.fragments) {
            return refused("cold row fragments changed");
        }
        if read.first < read.resident_first || read.layout.is_some() {
            if read.layout.as_ref().is_some_and(|layout| {
                !layout.stored_physical()
                    && layout.resident_frontier != self.phys_to_stable_row_index(0)
            }) {
                // Canonical visual rows are anchored to the complete cold
                // frontier. New source rows can have a different wrapped row
                // count and shift even a closed prefix's visual origin.
                return refused("canonical layout frontier moved");
            }
            if read.layout.as_ref().is_some_and(|layout| {
                matches!(
                    layout.kind,
                    ColdVisualLayoutKind::StoredPhysical { open_tail: true }
                ) && layout.resident_frontier < self.phys_to_stable_row_index(0)
                    && read
                        .cold_context
                        .as_ref()
                        .is_some_and(|context| context.end == layout.source.end)
            }) {
                // The old bytes are retained, but this cached logical context
                // ended at an open seam. Newly spilled rows may continue or
                // close that same logical group; never certify its old end.
                return refused("context ended at an open seam that has since spilled");
            }
            if read.layout_seqno != self.cold_visual_seqno {
                // Another worker may have published while this read was in
                // flight. Identical or prefix-extending mappings are safe;
                // shifted coordinates must never roll the live map backwards.
                // An old physical layout still identifies closed prefix rows
                // even when its open tail is no longer current. The check
                // above rejects that tail, and source retention is checked
                // below before the cached bytes can be reused.
                let current = self.current_cold_visual_layout().or_else(|| {
                    self.cold_visual_layout.as_deref().filter(|layout| {
                        layout.stored_physical()
                            && self.matches_coordinate_witness(&layout.witness)
                            && layout.resident_frontier <= self.phys_to_stable_row_index(0)
                    })
                });
                let compatible = read
                    .layout
                    .as_ref()
                    .zip(current)
                    .is_some_and(|(before, now)| {
                        std::ptr::eq(before.as_ref(), now)
                            || before.extends(now)
                            || now.extends(before)
                    });
                if !compatible {
                    return refused("cold visual layout replaced incompatibly");
                }
            }
            let Some((source, before)) = &read.cold else {
                return refused("cold rows read without a cold source");
            };
            let Some(current) = self.config.scrollback_spill_sink() else {
                return refused("cold sink removed");
            };
            if !Arc::ptr_eq(source, &current) {
                return refused("cold sink replaced");
            }
            match current.try_capture_scrollback_interval() {
                ScrollbackIntervalCapture::Ready(now)
                    if read.layout.as_ref().is_none_or(|layout| {
                        layout.resident_frontier <= self.phys_to_stable_row_index(0)
                            && now
                                .rows()
                                .is_some_and(|rows| rows.start == layout.source.start)
                    }) && now.retains(
                        before,
                        read.cold_context
                            .clone()
                            .unwrap_or(read.first..read.resident_first),
                    ) => {}
                ScrollbackIntervalCapture::Busy => return Err(ColdReadMetadataBusy),
                ScrollbackIntervalCapture::Ready(_) => {
                    return refused("cold store moved its start or no longer retains the rows")
                }
                ScrollbackIntervalCapture::Unavailable => {
                    return refused("cold store interval unavailable")
                }
            }
        }
        if !read.resident.is_empty() {
            // While the coordinate witness holds, history rows never change:
            // only a resize, rewrap, clear or region scroll rewrites them,
            // and each replaces the witness. A busy pane does spill its
            // oldest hot rows to cold storage as it prints, and those rows
            // are still the ones this read took. Requiring them to stay
            // resident refused every multi-chunk read of a pane printing
            // faster than a chunk could hydrate (ft-ukqe3). A spilled row
            // must have been history when read, and still be retained; rows
            // still resident must be unchanged.
            let resident_now = self.phys_to_stable_row_index(0);
            let spilled = usize::try_from(resident_now.saturating_sub(read.resident_first).max(0))
                .unwrap_or(usize::MAX)
                .min(read.resident.len());
            if spilled != 0 {
                let spilled_end = read.resident_first + spilled as StableRowIndex;
                if spilled_end > read.visible_top {
                    return refused("rows visible when read have spilled");
                }
                let Some(sink) = self.config.scrollback_spill_sink() else {
                    return refused("spilled rows without a cold sink");
                };
                match sink.try_capture_scrollback_interval() {
                    ScrollbackIntervalCapture::Ready(now)
                        if now.rows().is_some_and(|rows| {
                            rows.start <= read.resident_first && rows.end >= spilled_end
                        }) => {}
                    ScrollbackIntervalCapture::Busy => return Err(ColdReadMetadataBusy),
                    _ => return refused("spilled rows no longer retained"),
                }
            }
            let unspilled = &read.resident[spilled..];
            if !unspilled.is_empty() {
                let Some(start) =
                    self.stable_row_to_phys(read.resident_first + spilled as StableRowIndex)
                else {
                    return refused("resident rows evicted");
                };
                if start
                    .checked_add(unspilled.len())
                    .is_none_or(|end| end > self.lines.len())
                {
                    return refused("resident rows out of range");
                }
                if !self
                    .lines
                    .iter()
                    .skip(start)
                    .zip(unspilled)
                    .all(|(now, before)| now == before)
                {
                    return refused("resident rows changed");
                }
            }
        }
        Ok(true)
    }

    /// Install only after all reads in a publication transaction validate.
    /// The stored prefix and resident coordinates are unchanged; consumers
    /// now share this generation's visual-to-source mapping.
    #[cfg(feature = "use_serde")]
    pub fn line_read_changes_layout(&self, read: &ScreenLineRead) -> bool {
        read.layout.as_ref().is_some_and(|next| {
            // This compares coordinate mappings, not permission to publish
            // bytes. Source validation has its own retained-interval fence.
            // Re-probing storage here can observe Busy just after validation
            // and turn an unchanged mapping into a spurious sequence advance.
            self.cold_visual_layout_for_comparison()
                .is_none_or(|current| {
                    if std::ptr::eq(next.as_ref(), current) {
                        return false;
                    }
                    // Extending an unchanged prefix with already-current-width
                    // rows does not invalidate older visual coordinates. An
                    // older validated read of that prefix is unchanged too;
                    // installation keeps the more complete current layout.
                    !next.extends(current) && !current.extends(next)
                })
        })
    }

    /// A native numeric-coordinate action may initialize an identity mapping,
    /// but may not reinterpret its coordinates through a new wrapped layout.
    /// This is a mapping check only: callers must separately validate the read,
    /// source sequence, dimensions and retained interval under publication lock.
    #[cfg(feature = "use_serde")]
    pub fn line_read_preserves_coordinates(&self, read: &ScreenLineRead) -> bool {
        if !self.line_read_changes_layout(read) {
            return true;
        }
        read.layout.as_ref().is_some_and(|next| {
            self.cold_visual_layout_at_current_coordinates().is_none()
                && next.stored_physical()
                && next.source == next.visual
                && next.resident_frontier == self.phys_to_stable_row_index(0)
                && read.fragments.is_none()
        })
    }

    #[cfg(feature = "use_serde")]
    pub fn validates_prepared_cold_layout(
        &self,
        prepared: &PreparedColdLayout,
    ) -> Result<bool, ColdReadMetadataBusy> {
        if prepared.installed {
            return Ok(false);
        }
        self.validates_line_read_source(&prepared.source)
    }

    #[cfg(feature = "use_serde")]
    pub fn prepared_cold_layout_changes_layout(&self, prepared: &PreparedColdLayout) -> bool {
        self.line_read_changes_layout(&prepared.source)
    }

    /// Validate and install under the caller's pane/resize authority. A single
    /// receipt cannot publish twice or retire its displaced layout under lock.
    #[cfg(feature = "use_serde")]
    pub fn install_prepared_cold_layout(
        &mut self,
        prepared: &mut PreparedColdLayout,
        seqno: SequenceNo,
    ) -> Result<bool, ColdReadMetadataBusy> {
        if seqno == SequenceNo::MAX || !self.validates_prepared_cold_layout(prepared)? {
            return Ok(false);
        }
        prepared.retired_layout = self.replace_line_read_layout(&prepared.source, seqno);
        prepared.installed = true;
        Ok(true)
    }

    /// Reconcile asynchronous retention/replacement with the terminal's wire
    /// sequence. The caller increments its sequence before publishing a pair.
    /// Busy is not an unchanged authority and must defer the observation.
    #[cfg(feature = "use_serde")]
    pub fn refresh_cold_source_observation(
        &mut self,
    ) -> Result<Option<bool>, ColdReadMetadataBusy> {
        Ok(self
            .refresh_cold_source()?
            .map(|change| change != ColdSourceChange::Unchanged))
    }

    /// [`Self::refresh_cold_source_observation`], reporting only changes that
    /// can move the coordinates of retained rows (ft-wpgjw). Evicting the
    /// oldest cold rows cannot: retained rows keep their stable index, and
    /// reads validate retention of their exact rows separately. Once the
    /// scrollback is full every spill evicts, so counting eviction as a change
    /// moved a pane's line-layout floor on almost every observation under
    /// heavy output and no layout-fenced read survived its round trip. An
    /// installed cold visual layout is anchored at the interval's start, so
    /// while one exists eviction still counts.
    #[cfg(feature = "use_serde")]
    pub fn refresh_cold_source_coordinates(
        &mut self,
    ) -> Result<Option<bool>, ColdReadMetadataBusy> {
        Ok(self.refresh_cold_source()?.map(|change| match change {
            ColdSourceChange::Unchanged => false,
            ColdSourceChange::OldestEvicted => self.cold_visual_layout_for_comparison().is_some(),
            ColdSourceChange::Changed => true,
        }))
    }

    #[cfg(feature = "use_serde")]
    fn refresh_cold_source(&mut self) -> Result<Option<ColdSourceChange>, ColdReadMetadataBusy> {
        let Some(sink) = self
            .config
            .scrollback_spill_sink()
            .filter(|_| self.allow_scrollback)
        else {
            return Ok(Some(if self.cold_source_observation.take().is_some() {
                ColdSourceChange::Changed
            } else {
                ColdSourceChange::Unchanged
            }));
        };
        let now = match sink.try_capture_scrollback_interval() {
            crate::config::ScrollbackIntervalCapture::Ready(now) => now,
            crate::config::ScrollbackIntervalCapture::Busy => return Err(ColdReadMetadataBusy),
            crate::config::ScrollbackIntervalCapture::Unavailable => return Ok(None),
        };
        let change = match self.cold_source_observation.as_ref() {
            Some((before_sink, before)) if Arc::ptr_eq(before_sink, &sink) => {
                match (before.rows(), now.rows()) {
                    (Some(before_rows), Some(now_rows)) => {
                        if before_rows.start == now_rows.start
                            && now_rows.end >= before_rows.end
                            && now.retains(before, before_rows.clone())
                        {
                            ColdSourceChange::Unchanged
                        } else if before_rows.start < now_rows.start
                            && now_rows.start < before_rows.end
                            && now_rows.end >= before_rows.end
                            && now.retains(before, now_rows.start..before_rows.end)
                        {
                            ColdSourceChange::OldestEvicted
                        } else {
                            ColdSourceChange::Changed
                        }
                    }
                    (None, None) => ColdSourceChange::Unchanged,
                    _ => ColdSourceChange::Changed,
                }
            }
            _ => ColdSourceChange::Changed,
        };
        if change != ColdSourceChange::Unchanged {
            self.cold_index_budget_exhausted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        }
        self.cold_source_observation = Some((sink, now));
        Ok(Some(change))
    }

    /// Authoritative scrollback geometry derived from the active cold observation,
    /// valid only after a successful refresh under terminal lock.
    /// Row count is computed against live hot rows.
    #[cfg(feature = "use_serde")]
    pub fn observed_scrollback_geometry(&self) -> Option<(StableRowIndex, usize)> {
        let hot_top = self.phys_to_stable_row_index(0);
        let newest = self.phys_to_stable_row_index(self.lines.len());
        let Some(sink) = self
            .config
            .scrollback_spill_sink()
            .filter(|_| self.allow_scrollback)
        else {
            let rows = usize::try_from(newest.saturating_sub(hot_top)).unwrap_or(0);
            return Some((hot_top, rows));
        };
        let (observed_sink, interval) = self.cold_source_observation.as_ref()?;
        if !Arc::ptr_eq(observed_sink, &sink) {
            return None;
        }
        let oldest = if let Some(layout) = self.cold_visual_layout_for_interval(interval) {
            layout.visual.start
        } else {
            interval.rows().map(|rows| rows.start).unwrap_or(hot_top)
        }
        .min(hot_top);
        let rows = usize::try_from(newest.saturating_sub(oldest)).unwrap_or(0);
        Some((oldest, rows))
    }

    #[cfg(feature = "use_serde")]
    pub fn install_line_read_layout(&mut self, read: &ScreenLineRead, seqno: SequenceNo) {
        drop(self.replace_line_read_layout(read, seqno));
    }

    #[cfg(feature = "use_serde")]
    fn replace_line_read_layout(
        &mut self,
        read: &ScreenLineRead,
        seqno: SequenceNo,
    ) -> Option<Arc<ColdVisualLayout>> {
        if let Some(layout) = &read.layout {
            if self.current_cold_visual_layout().is_some_and(|current| {
                std::ptr::eq(layout.as_ref(), current) || current.extends(layout)
            }) {
                return None;
            }
            if self.line_read_changes_layout(read) {
                self.cold_visual_seqno = seqno;
            }
            return self.cold_visual_layout.replace(Arc::clone(layout));
        }
        None
    }

    #[cfg(feature = "use_serde")]
    pub fn cold_visual_layout_seqno(&self) -> SequenceNo {
        self.cold_visual_seqno
    }

    /// Expand presentation work to complete indexed logical groups before
    /// hyperlink scanning. Binary search touches metadata only, never storage.
    #[cfg(feature = "use_serde")]
    pub fn expand_cold_logical_range(
        &self,
        requested: Range<StableRowIndex>,
    ) -> Range<StableRowIndex> {
        if requested.start >= requested.end {
            return requested;
        }
        let frontier = self.phys_to_stable_row_index(0);
        let admitted = self.config.scrollback_spill_sink().and_then(|sink| {
            let crate::config::ScrollbackIntervalCapture::Ready(interval) =
                sink.try_capture_scrollback_interval()
            else {
                return None;
            };
            let retained = interval.rows()?;
            self.admitted_stored_physical_layout(&sink, &interval, frontier)
                .map(|stored| (stored, retained))
        });
        let (start, mut stop, open_tail) = if let Some((stored, retained)) = admitted {
            // The published layout can lag ordinary append. Consult the
            // atomically admitted groups without copying or decoding them so
            // a formerly resident continuation is included after it spills.
            let first = stored
                .groups
                .partition_point(|source| source.end <= requested.start.max(retained.start));
            let end = stored
                .groups
                .partition_point(|source| source.start < requested.end);
            if first >= end {
                return requested;
            }
            (
                stored.groups[first]
                    .start
                    .max(retained.start)
                    .min(requested.start),
                stored.groups[end - 1].end.max(requested.end),
                stored.open_tail && end == stored.groups.len(),
            )
        } else {
            let Some(layout) = self.current_cold_visual_layout() else {
                return requested;
            };
            let first = layout
                .groups
                .partition_point(|(_, visual)| visual.end <= requested.start);
            let end = layout
                .groups
                .partition_point(|(_, visual)| visual.start < requested.end);
            if first >= end {
                return requested;
            }
            (
                layout.groups[first].1.start.min(requested.start),
                layout.groups[end - 1].1.end.max(requested.end),
                matches!(
                    layout.kind,
                    ColdVisualLayoutKind::StoredPhysical { open_tail: true }
                ) && end == layout.groups.len()
                    && layout.resident_frontier == frontier,
            )
        };
        if open_tail {
            // The spill frontier may split a logical group. Its resident tail
            // is already decoded; inspect only bounded wrap bits, never reflow
            // or cold IO under the terminal lock.
            for (offset, line) in self.lines.iter().enumerate().take(ScreenLineRead::MAX_ROWS) {
                let row_end = frontier.saturating_add(offset as StableRowIndex + 1);
                if row_end.saturating_sub(start) as usize > ScreenLineRead::MAX_ROWS {
                    break;
                }
                stop = stop.max(row_end);
                if !line.last_cell_was_wrapped() {
                    break;
                }
            }
        }
        start..stop
    }

    #[cfg(feature = "use_serde")]
    fn current_cold_visual_layout(&self) -> Option<&ColdVisualLayout> {
        // Avoid invoking a sink at all when the local coordinates are stale.
        self.cold_visual_layout_at_current_coordinates()?;
        let sink = self.config.scrollback_spill_sink()?;
        match sink.try_capture_scrollback_interval() {
            crate::config::ScrollbackIntervalCapture::Ready(interval) => {
                self.cold_visual_layout_for_interval(&interval)
            }
            crate::config::ScrollbackIntervalCapture::Busy => {
                let (before_sink, interval) = self.cold_source_observation.as_ref()?;
                if Arc::ptr_eq(before_sink, &sink) {
                    self.cold_visual_layout_for_interval(interval)
                } else {
                    None
                }
            }
            crate::config::ScrollbackIntervalCapture::Unavailable => None,
        }
    }

    /// A capture already owns one coherent interval. Re-probing its sink here
    /// could turn temporary contention into a false cache miss and payload
    /// reindex. Publication still revalidates against the live source.
    #[cfg(feature = "use_serde")]
    fn cold_visual_layout_for_interval(
        &self,
        interval: &crate::config::ScrollbackInterval,
    ) -> Option<&ColdVisualLayout> {
        self.cold_visual_layout_at_current_coordinates()
            .filter(|layout| {
                interval
                    .rows()
                    .is_some_and(|rows| rows.start == layout.source.start)
                    && interval.retains(&layout.interval, layout.source.clone())
            })
    }

    /// The installed layout as a baseline for deciding whether a read changes
    /// coordinates. Unlike [`Self::cold_visual_layout_at_current_coordinates`]
    /// it survives the resident frontier advancing: ordinary output spills
    /// rows below a Canonical layout without remapping its rows, and
    /// `extends` decides whether that older prefix is still exact. Treating
    /// the stale baseline as absent reported every append as a layout change,
    /// which re-fenced cold selections that the append never touched
    /// (ft-gufyy). A different witness or a frontier that moved backwards
    /// (clear, replacement, resize) still yields no baseline.
    #[cfg(feature = "use_serde")]
    fn cold_visual_layout_for_comparison(&self) -> Option<&ColdVisualLayout> {
        let layout = self.cold_visual_layout.as_deref()?;
        (self.matches_coordinate_witness(&layout.witness)
            && layout.resident_frontier <= self.phys_to_stable_row_index(0))
        .then_some(layout)
    }

    #[cfg(feature = "use_serde")]
    fn cold_visual_layout_at_current_coordinates(&self) -> Option<&ColdVisualLayout> {
        let layout = self.cold_visual_layout.as_deref()?;
        let frontier = self.phys_to_stable_row_index(0);
        if !self.matches_coordinate_witness(&layout.witness)
            || layout.resident_frontier > frontier
            || (!layout.stored_physical() && layout.resident_frontier != frontier)
            || (matches!(
                layout.kind,
                ColdVisualLayoutKind::StoredPhysical { open_tail: true }
            ) && layout.resident_frontier < frontier)
        {
            return None;
        }
        Some(layout)
    }

    /// Capture without consulting configuration/sink callbacks or scanning
    /// lines. Cloning the token only increments its reference count.
    pub fn capture_coordinate_witness(&self) -> ScreenCoordinateWitness {
        ScreenCoordinateWitness {
            identity: Arc::clone(&self.coordinate_identity.0),
            rows: self.physical_rows,
            cols: self.physical_cols,
            dpi: self.dpi,
        }
    }

    /// Constant-time, allocation-free local check. Ordinary append and hot
    /// eviction preserve stable coordinates, but may change interval retention;
    /// callers must separately validate the exact requested storage interval.
    pub fn matches_coordinate_witness(&self, witness: &ScreenCoordinateWitness) -> bool {
        Arc::ptr_eq(&self.coordinate_identity.0, &witness.identity)
            && self.physical_rows == witness.rows
            && self.physical_cols == witness.cols
            && self.dpi == witness.dpi
    }

    /// Capture the structural layout without consulting storage or scanning
    /// rows. Ordinary scrolling keeps this token valid even when it invalidates
    /// a coordinate witness for selections or in-flight cold reads.
    pub fn capture_layout_witness(&self) -> ScreenLayoutWitness {
        ScreenLayoutWitness {
            identity: Arc::clone(&self.layout_identity.0),
            rows: self.physical_rows,
            cols: self.physical_cols,
            dpi: self.dpi,
        }
    }

    pub fn matches_layout_witness(&self, witness: &ScreenLayoutWitness) -> bool {
        Arc::ptr_eq(&self.layout_identity.0, &witness.identity)
            && self.physical_rows == witness.rows
            && self.physical_cols == witness.cols
            && self.dpi == witness.dpi
    }

    /// Capture a resident selection against a caller's atomic terminal source
    /// observation. The caller must hold terminal ownership and supply its
    /// current sequence. Cold rows and ambiguous gaps in wrapped rows require
    /// a separate source-bound history projection and are not certified here.
    /// Points are [origin, range start, range end] in the original drag order;
    /// both range endpoints must be present or both absent. Endpoint roles
    /// determine the meaning of BeforeZero when a physical row is unwrapped.
    pub fn capture_selection_anchor(
        &mut self,
        source_sequence: SequenceNo,
        points: [Option<SelectionAnchorCoordinate>; 3],
    ) -> Option<ScreenSelectionAnchor> {
        if !self.allow_scrollback
            || source_sequence == SequenceNo::MAX
            || points.iter().all(Option::is_none)
            || points[1].is_some() != points[2].is_some()
            || points[0].is_some_and(|point| point.column.is_none())
            || (points[1] == points[2] && points[1].is_some_and(|point| point.column.is_none()))
            || !self.selection_anchor_points_are_resident(&points)
        {
            return None;
        }
        self.selection_anchors
            .0
            .retain(|entry| entry.owner.strong_count() != 0);
        if self.selection_anchors.0.len() >= 16 {
            return None;
        }
        let token = ScreenSelectionAnchor(Arc::new(()));
        let entry = SelectionAnchorEntry {
            owner: Arc::downgrade(&token.0),
            source_sequence,
            witness: self.capture_coordinate_witness(),
            points,
            normalized_start: Self::selection_normalized_start(&points),
            #[cfg(feature = "use_serde")]
            cold_points: std::array::from_fn(|_| None),
        };
        self.selection_anchors.0.push(entry);
        Some(token)
    }

    pub fn resolve_selection_anchor(
        &self,
        token: &ScreenSelectionAnchor,
        source_sequence: SequenceNo,
    ) -> Option<[Option<SelectionAnchorCoordinate>; 3]> {
        let entry = self.selection_anchors.0.iter().find(|entry| {
            entry.owner.as_ptr() == Arc::as_ptr(&token.0)
                && entry.source_sequence <= source_sequence
                && source_sequence != SequenceNo::MAX
                && self.matches_coordinate_witness(&entry.witness)
                && self.selection_anchor_rows_unchanged_since(&entry.points, entry.source_sequence)
        })?;
        #[cfg(feature = "use_serde")]
        if entry.cold_points.iter().any(Option::is_some) {
            // Callers needing mixed/cold points must supply validated reads;
            // never return a partial drag through the resident-only API.
            return None;
        }
        self.selection_anchor_points_are_resident(&entry.points)
            .then_some(entry.points)
    }

    fn selection_anchor_points_are_resident(
        &self,
        points: &[Option<SelectionAnchorCoordinate>; 3],
    ) -> bool {
        points
            .iter()
            .flatten()
            .all(|point| self.selection_point_is_resident(*point))
    }

    fn selection_normalized_start(
        points: &[Option<SelectionAnchorCoordinate>; 3],
    ) -> Option<usize> {
        points[1].zip(points[2]).map(|(start, end)| {
            if (start.row, start.column) <= (end.row, end.column) {
                1
            } else {
                2
            }
        })
    }

    fn selection_entry_rows_unchanged(&self, entry: &SelectionAnchorEntry) -> bool {
        #[cfg(feature = "use_serde")]
        if entry.cold_points.iter().any(Option::is_some) {
            // A mixed selection includes every resident row between the cold
            // frontier and its furthest resident point, including interior rows.
            let last = entry.points.iter().flatten().map(|point| point.row).max();
            return last.is_none_or(|last| {
                self.stable_row_to_phys(last).is_some_and(|last| {
                    (0..=last).all(|row| {
                        self.lines.row_changed_since(row, entry.source_sequence) == Some(false)
                    })
                })
            });
        }
        self.selection_anchor_rows_unchanged_since(&entry.points, entry.source_sequence)
    }

    #[cfg(feature = "use_serde")]
    pub fn selection_points_read_ranges(
        &self,
        points: &[Option<SelectionAnchorCoordinate>; 3],
    ) -> Result<Vec<Range<StableRowIndex>>, ColdReadMetadataBusy> {
        let frontier = self.phys_to_stable_row_index(0);
        let mut ranges = Vec::with_capacity(3);
        for point in points.iter().flatten().filter(|point| point.row < frontier) {
            let end = point.row.checked_add(1).ok_or(ColdReadMetadataBusy)?;
            let range = self.expand_cold_logical_range(point.row..end);
            if !ranges.contains(&range) {
                ranges.push(range);
            }
        }
        Ok(ranges)
    }

    /// Cold source immutability is checked by the hydrated read's retained
    /// interval. This check covers the entire resident portion, not merely
    /// the endpoints, before source-sequence advancement may be accepted.
    #[cfg(feature = "use_serde")]
    pub fn selection_points_resident_span_unchanged_since(
        &self,
        points: &[Option<SelectionAnchorCoordinate>; 3],
        sequence: SequenceNo,
    ) -> bool {
        let frontier = self.phys_to_stable_row_index(0);
        let mut rows = points.iter().flatten().map(|point| point.row);
        let Some(first) = rows.next() else {
            return false;
        };
        let (first, last) = rows.fold((first, first), |(first, last), row| {
            (first.min(row), last.max(row))
        });
        if last < frontier {
            return true;
        }
        let Some(first) = self.stable_row_to_phys(first.max(frontier)) else {
            return false;
        };
        let Some(last) = self.stable_row_to_phys(last) else {
            return false;
        };
        (first..=last).all(|row| self.lines.row_changed_since(row, sequence) == Some(false))
    }

    #[cfg(feature = "use_serde")]
    pub fn capture_selection_anchor_with_reads(
        &mut self,
        source_sequence: SequenceNo,
        points: [Option<SelectionAnchorCoordinate>; 3],
        reads: &[&ScreenLineRead],
    ) -> Result<Option<ScreenSelectionAnchor>, ColdReadMetadataBusy> {
        if !self.allow_scrollback
            || source_sequence == SequenceNo::MAX
            || reads.len() > 3
            || points.iter().all(Option::is_none)
            || points[1].is_some() != points[2].is_some()
            || points[0].is_some_and(|point| point.column.is_none())
            || (points[1] == points[2] && points[1].is_some_and(|point| point.column.is_none()))
        {
            return Ok(None);
        }
        let normalized_start = Self::selection_normalized_start(&points);
        let mut resident = points;
        let mut cold_points = std::array::from_fn(|_| None);
        for index in 0..3 {
            let Some(point) = points[index] else {
                continue;
            };
            if self.selection_point_is_resident(point) {
                continue;
            }
            if point.row >= self.phys_to_stable_row_index(0) {
                return Ok(None);
            }
            for read in reads {
                if self.try_validate_line_read(read)? {
                    cold_points[index] = read.capture_cold_selection_point(
                        point,
                        index != 0 && normalized_start != Some(index),
                    );
                    if cold_points[index].is_some() {
                        break;
                    }
                }
            }
            if cold_points[index].is_none() {
                return Ok(None);
            }
            resident[index] = None;
        }
        self.selection_anchors
            .0
            .retain(|entry| entry.owner.strong_count() != 0);
        if self.selection_anchors.0.len() >= 16 {
            // Live viewport/selection tokens temporarily occupy this bounded
            // registry. This does not make supported coordinates unremappable:
            // callers must retain the gesture and retry after a token retires.
            return Err(ColdReadMetadataBusy);
        }
        let token = ScreenSelectionAnchor(Arc::new(()));
        self.selection_anchors.0.push(SelectionAnchorEntry {
            owner: Arc::downgrade(&token.0),
            source_sequence,
            witness: self.capture_coordinate_witness(),
            points: resident,
            normalized_start,
            cold_points,
        });
        Ok(Some(token))
    }

    #[cfg(feature = "use_serde")]
    pub fn selection_anchor_read_ranges(
        &self,
        token: &ScreenSelectionAnchor,
        sequence: SequenceNo,
    ) -> Result<Option<Vec<Range<StableRowIndex>>>, ColdReadMetadataBusy> {
        let Some(entry) = self.selection_anchors.0.iter().find(|entry| {
            entry.owner.as_ptr() == Arc::as_ptr(&token.0)
                && sequence != SequenceNo::MAX
                && entry.source_sequence <= sequence
                && self.matches_coordinate_witness(&entry.witness)
                && self.selection_anchor_points_are_resident(&entry.points)
                && self.selection_entry_rows_unchanged(entry)
        }) else {
            return Ok(None);
        };
        let mut ranges = Vec::with_capacity(3);
        for point in entry.cold_points.iter().flatten() {
            let Some(range) = self.cold_selection_anchor_read_range(point)? else {
                return Ok(None);
            };
            if !ranges.contains(&range) {
                ranges.push(range);
            }
        }
        Ok(Some(ranges))
    }

    #[cfg(feature = "use_serde")]
    pub fn resolve_selection_anchor_with_reads(
        &self,
        token: &ScreenSelectionAnchor,
        sequence: SequenceNo,
        reads: &[&ScreenLineRead],
    ) -> Result<Option<[Option<SelectionAnchorCoordinate>; 3]>, ColdReadMetadataBusy> {
        if reads.len() > 3 {
            return Ok(None);
        }
        if self
            .selection_anchor_read_ranges(token, sequence)?
            .is_none()
        {
            return Ok(None);
        }
        let Some(entry) = self
            .selection_anchors
            .0
            .iter()
            .find(|entry| entry.owner.as_ptr() == Arc::as_ptr(&token.0))
        else {
            return Ok(None);
        };
        let mut points = entry.points;
        for (index, cold) in entry.cold_points.iter().enumerate() {
            if let Some(cold) = cold {
                let mut mapped = None;
                for read in reads {
                    if self.try_validate_line_read(read)? {
                        mapped = read.resolve_cold_selection_point(cold);
                        if mapped.is_some() {
                            break;
                        }
                    }
                }
                let Some(mapped) = mapped else {
                    return Ok(None);
                };
                points[index] = Some(mapped);
            }
        }
        Ok(Some(points))
    }

    fn selection_point_is_resident(&self, point: SelectionAnchorCoordinate) -> bool {
        let Some(row) = self.stable_row_to_phys(point.row) else {
            return false;
        };
        let line = &self.lines[row];
        point.column != Some(usize::MAX)
            && (!line.last_cell_was_wrapped()
                || point.column.is_none_or(|column| column < line.len()))
    }

    /// The terminal owner supplies the current source sequence. Advancing
    /// that sequence elsewhere does not invalidate these resident coordinates
    /// when every row in the selected span is unchanged. Never load cold rows
    /// or accept pruned endpoints as evidence of an unchanged selection.
    pub fn selection_anchor_rows_unchanged_since(
        &self,
        points: &[Option<SelectionAnchorCoordinate>; 3],
        sequence: SequenceNo,
    ) -> bool {
        let mut rows = points.iter().flatten().map(|point| point.row);
        let Some(first) = rows.next() else {
            return false;
        };
        let (start, end) = rows.fold((first, first), |(start, end), row| {
            (start.min(row), end.max(row))
        });
        let Some(start) = self.stable_row_to_phys(start) else {
            return false;
        };
        let Some(end) = self
            .stable_row_to_phys(end)
            .and_then(|end| end.checked_add(1))
        else {
            return false;
        };
        // Validate sequence metadata without materializing page rows. A large
        // selection is rechecked for every clipboard chunk and resize
        // preparation; those observations must not pin a second row store.
        (start..end).all(|row| self.lines.row_changed_since(row, sequence) == Some(false))
    }

    /// LocalPane finalizes its layout floor after the terminal resize. Only
    /// anchors already mapped to this exact Screen can follow that publication
    /// sequence increment; an invalidated/replaced Screen cannot be blessed.
    pub fn publish_selection_anchor_sequence(
        &mut self,
        resize_sequence: SequenceNo,
        published_sequence: SequenceNo,
    ) {
        if published_sequence == SequenceNo::MAX
            || (published_sequence != resize_sequence
                && resize_sequence.checked_add(1) != Some(published_sequence))
        {
            return;
        }
        let witness = self.capture_coordinate_witness();
        for entry in &mut self.selection_anchors.0 {
            if entry.source_sequence == resize_sequence
                && Arc::ptr_eq(&entry.witness.identity, &witness.identity)
                && entry.witness.rows == witness.rows
                && entry.witness.cols == witness.cols
                && entry.witness.dpi == witness.dpi
            {
                entry.source_sequence = published_sequence;
            }
        }
    }

    fn take_selection_anchors_for_resize(&mut self, seqno: SequenceNo) -> SelectionAnchorRegistry {
        let mut anchors = std::mem::take(&mut self.selection_anchors);
        anchors.0.retain(|entry| {
            entry.owner.strong_count() != 0
                && seqno != SequenceNo::MAX
                && seqno
                    .checked_sub(1)
                    .is_some_and(|before| entry.source_sequence <= before)
                && self.matches_coordinate_witness(&entry.witness)
                && self.selection_anchor_points_are_resident(&entry.points)
                && self.selection_entry_rows_unchanged(entry)
        });
        anchors
    }

    fn finish_selection_anchor_resize(
        &mut self,
        mut anchors: SelectionAnchorRegistry,
        seqno: SequenceNo,
    ) {
        anchors
            .0
            .retain(|entry| self.selection_anchor_points_are_resident(&entry.points));
        for entry in &mut anchors.0 {
            entry.source_sequence = seqno;
            entry.witness = self.capture_coordinate_witness();
        }
        self.selection_anchors = anchors;
    }

    pub(crate) fn invalidate_coordinate_witnesses(&mut self) {
        self.coordinate_identity = ScreenCoordinateIdentity::default();
        #[cfg(feature = "use_serde")]
        {
            self.cold_index_budget_exhausted = Arc::new(std::sync::atomic::AtomicBool::new(false));
            self.stored_physical_layout = None;
        }
    }

    pub(crate) fn invalidate_layout_witnesses(&mut self) {
        self.layout_identity = ScreenLayoutIdentity::default();
        self.invalidate_coordinate_witnesses();
    }

    /// Validate and account only the resident screen model.
    ///
    /// This is intentionally non-cloning and never crosses the cold-storage
    /// capability boundary. Returns how many of the oldest rows the limits
    /// leave out: a checkpoint holds the newest history that fits, because
    /// `scrollback_lines` can retain more than the limits hold and a recovery
    /// image of the newest history beats none.
    #[cfg(feature = "use_serde")]
    pub(crate) fn preflight_resident_checkpoint_usage(
        &self,
        limits: &ScreenCheckpointLimits,
        usage: &mut ScreenCheckpointUsage,
    ) -> Result<usize, ScreenCheckpointCaptureError> {
        if self.physical_rows == 0 || self.physical_rows > limits.max_rows {
            return Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "physical_rows",
                observed: self.physical_rows,
                maximum: limits.max_rows,
            });
        }
        if self.physical_cols == 0 || self.physical_cols > limits.max_cols {
            return Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "physical_cols",
                observed: self.physical_cols,
                maximum: limits.max_cols,
            });
        }
        let visible_grid_cells = self.physical_rows.checked_mul(self.physical_cols).ok_or(
            ScreenCheckpointCaptureError::ArithmeticOverflow("visible_grid_cells"),
        )?;
        if visible_grid_cells > limits.max_visible_grid_cells {
            return Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "visible_grid_cells",
                observed: visible_grid_cells,
                maximum: limits.max_visible_grid_cells,
            });
        }
        if self.keyboard_stack.len() > limits.max_keyboard_stack_depth {
            return Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "keyboard_stack_depth",
                observed: self.keyboard_stack.len(),
                maximum: limits.max_keyboard_stack_depth,
            });
        }
        let keyboard_stack_bytes = self
            .keyboard_stack
            .len()
            .checked_mul(std::mem::size_of::<KeyboardEncoding>())
            .ok_or(ScreenCheckpointCaptureError::ArithmeticOverflow(
                "retained_capture_bytes",
            ))?;
        accumulate_checkpoint_usage(
            &mut usage.retained_capture_bytes,
            keyboard_stack_bytes,
            limits.max_retained_capture_bytes,
            "retained_capture_bytes",
        )?;
        // Newest first, so that what the limits leave out is the oldest
        // history. Only history can give way: a visible row that does not fit
        // is still an error.
        let history = self.lines.len().saturating_sub(self.physical_rows);
        for (index, line) in self.lines.iter().enumerate().rev() {
            match charge_checkpoint_line(line, limits, usage) {
                Ok(()) => {}
                Err(ScreenCheckpointCaptureError::ResourceLimit { .. }) if index < history => {
                    return Ok(index + 1);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(0)
    }

    /// Drop the oldest rows of a recovered screen that the checkpoint limits
    /// leave out, as a capture of it would. `scrollback_lines` can retain more
    /// than a checkpoint holds, so a replay can legitimately get here.
    #[cfg(feature = "use_serde")]
    pub(crate) fn fit_recovered_history_to_checkpoint(
        &mut self,
        limits: &ScreenCheckpointLimits,
        usage: &mut ScreenCheckpointUsage,
    ) -> Result<(), ScreenCheckpointCaptureError> {
        let over_limits = self.preflight_resident_checkpoint_usage(limits, usage)?;
        if over_limits != 0 {
            note_history_over_checkpoint_limits(over_limits);
            self.lines.discard_prefix(over_limits);
            self.advance_stable_row_index_offset(over_limits);
            self.raise_recovery_boundary_to_oldest_row();
        }
        Ok(())
    }

    /// The resident lines that show an image.
    #[cfg(feature = "use_serde")]
    pub(crate) fn lines_with_images(&self) -> impl Iterator<Item = &Line> {
        self.lines
            .iter()
            .filter(|line| line.has_image_attachments())
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn checkpoint_parts_staged(
        &self,
        limits: &ScreenCheckpointLimits,
        usage: &mut ScreenCheckpointUsage,
    ) -> Result<StagedScreenCheckpoint, ScreenCheckpointCaptureError> {
        let resident_oldest = self.stable_row_index_offset;

        // Inspect every resident line before asking the sink to allocate or
        // decode a cold snapshot. This also establishes the remaining global
        // checkpoint budget supplied to the sink.
        let over_limits = self.preflight_resident_checkpoint_usage(limits, usage)?;
        if over_limits != 0 {
            note_history_over_checkpoint_limits(over_limits);
        }
        let kept_oldest = resident_oldest.checked_add(over_limits).ok_or(
            ScreenCheckpointCaptureError::ArithmeticOverflow("stable_row_index_offset"),
        )?;

        if let Some(recovery) = self.recovery_scrollback {
            let oldest_stable = StableRowIndex::try_from(resident_oldest)
                .map_err(|_| ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?;
            let resident_count = StableRowIndex::try_from(self.lines.len())
                .map_err(|_| ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?;
            let resident_newest = oldest_stable
                .checked_add(resident_count)
                .ok_or(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?;
            let boundary = recovery.original_cold_prefix_newest_exclusive;
            if boundary < oldest_stable || boundary > resident_newest {
                return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
            }
            let cold_prefix_line_count = usize::try_from(boundary - oldest_stable)
                .map_err(|_| ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?
                .saturating_sub(over_limits);
            if !self.allow_scrollback
                && (cold_prefix_line_count != 0 || recovery.expected_generation.is_some())
            {
                return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
            }
            let mut keyboard_stack = Vec::new();
            keyboard_stack
                .try_reserve_exact(self.keyboard_stack.len())
                .map_err(|_| ScreenCheckpointCaptureError::ResourceAllocation("keyboard_stack"))?;
            keyboard_stack.extend(self.keyboard_stack.iter().cloned());

            return Ok(StagedScreenCheckpoint {
                resident_lines: self
                    .lines
                    .iter()
                    .skip(over_limits)
                    .map(Line::semantic_checkpoint_clone)
                    .collect(),
                resident_oldest: kept_oldest,
                cold_snapshot_generation: recovery.expected_generation,
                cold_prefix_line_count,
                allow_scrollback: self.allow_scrollback,
                keyboard_stack,
                physical_rows: self.physical_rows,
                physical_cols: self.physical_cols,
                dpi: self.dpi,
                saved_cursor: self.saved_cursor.clone(),
                cold_source: None,
            });
        }

        let cold_source = if self.allow_scrollback {
            if let Some(sink) = self.config.scrollback_spill_sink() {
                let expected_newest_exclusive =
                    StableRowIndex::try_from(resident_oldest).map_err(|_| {
                        ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent
                    })?;
                let max_cold_bytes =
                    u64::try_from(limits.max_cold_scrollback_bytes).map_err(|_| {
                        ScreenCheckpointCaptureError::ArithmeticOverflow("cold_scrollback_bytes")
                    })?;
                let (before_interval, fragments) = if let Some(fragments) = &self.cold_row_fragments
                {
                    let crate::config::ScrollbackIntervalCapture::Ready(before) =
                        sink.try_capture_scrollback_interval()
                    else {
                        return Err(
                            ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent,
                        );
                    };
                    if !Self::fragments_match_interval(fragments, &sink, &before) {
                        return Err(
                            ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent,
                        );
                    }
                    (before, Some(Arc::clone(fragments)))
                } else {
                    let crate::config::ScrollbackIntervalCapture::Ready(before) =
                        sink.try_capture_scrollback_interval()
                    else {
                        return Err(
                            ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent,
                        );
                    };
                    (before, None)
                };
                Some(StagedColdSource {
                    sink,
                    before_interval,
                    expected_newest_exclusive,
                    max_cold_bytes,
                    fragments,
                })
            } else {
                None
            }
        } else {
            None
        };

        let mut keyboard_stack = Vec::new();
        keyboard_stack
            .try_reserve_exact(self.keyboard_stack.len())
            .map_err(|_| ScreenCheckpointCaptureError::ResourceAllocation("keyboard_stack"))?;
        keyboard_stack.extend(self.keyboard_stack.iter().cloned());

        Ok(StagedScreenCheckpoint {
            resident_lines: self
                .lines
                .iter()
                .skip(over_limits)
                .map(Line::semantic_checkpoint_clone)
                .collect(),
            resident_oldest: kept_oldest,
            cold_snapshot_generation: None,
            cold_prefix_line_count: 0,
            allow_scrollback: self.allow_scrollback,
            keyboard_stack,
            physical_rows: self.physical_rows,
            physical_cols: self.physical_cols,
            dpi: self.dpi,
            saved_cursor: self.saved_cursor.clone(),
            cold_source,
        })
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn checkpoint_parts(
        &self,
        limits: &ScreenCheckpointLimits,
        usage: &mut ScreenCheckpointUsage,
    ) -> Result<ScreenCheckpointParts, ScreenCheckpointCaptureError> {
        self.checkpoint_parts_staged(limits, usage)?
            .materialize(limits, usage)
    }
}

#[cfg(feature = "use_serde")]
impl StagedScreenCheckpoint {
    pub(crate) fn materialize(
        self,
        limits: &ScreenCheckpointLimits,
        usage: &mut ScreenCheckpointUsage,
    ) -> Result<ScreenCheckpointParts, ScreenCheckpointCaptureError> {
        let (oldest, cold_snapshot_generation, cold_prefix_line_count, mut cold_lines) =
            if let Some(cold) = self.cold_source {
                let snapshot = cold
                    .sink
                    .snapshot_newest_scrollback(
                        cold.expected_newest_exclusive,
                        ScrollbackSnapshotLimits {
                            max_rows: limits.max_total_lines.saturating_sub(usage.lines),
                            max_stored_bytes: cold.max_cold_bytes,
                            max_decoded_bytes: limits
                                .max_retained_capture_bytes
                                .saturating_sub(usage.retained_capture_bytes),
                            max_physical_bytes: cold.max_cold_bytes,
                        },
                    )
                    .map_err(ScreenCheckpointCaptureError::ColdScrollbackSnapshot)?;
                if !snapshot.rows().is_empty()
                    && snapshot.fidelity() != ScrollbackSnapshotFidelity::ExactSemantic
                {
                    return Err(ScreenCheckpointCaptureError::ColdScrollbackNotRecoveryGrade);
                }
                if snapshot.newest_stable_row_exclusive() != cold.expected_newest_exclusive
                    || snapshot.stored_bytes() > cold.max_cold_bytes
                    || snapshot.decoded_bytes()
                        > limits
                            .max_retained_capture_bytes
                            .saturating_sub(usage.retained_capture_bytes)
                {
                    return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
                }
                // The store ends where the resident rows began, which is
                // before the first row kept if the limits left some out.
                let store_newest =
                    usize::try_from(cold.expected_newest_exclusive).map_err(|_| {
                        ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent
                    })?;
                let oldest = match (snapshot.oldest_stable_row(), snapshot.rows().is_empty()) {
                    (None, true) => store_newest,
                    (Some(oldest), false) => usize::try_from(oldest).map_err(|_| {
                        ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent
                    })?,
                    _ => {
                        return Err(
                            ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent,
                        );
                    }
                };
                if oldest > store_newest
                    || store_newest.checked_sub(oldest) != Some(snapshot.rows().len())
                {
                    return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
                }
                let generation = snapshot.generation();
                let cold_prefix_line_count = snapshot.rows().len();

                let crate::config::ScrollbackIntervalCapture::Ready(after) =
                    cold.sink.try_capture_scrollback_interval()
                else {
                    return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
                };
                if !after.same_lineage(&cold.before_interval) {
                    return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
                }
                let oldest_stable = StableRowIndex::try_from(oldest).map_err(|_| {
                    ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent
                })?;
                // The snapshot can begin after the store's oldest row, when the
                // store holds more than the limits do, but never before it.
                if cold_prefix_line_count > 0
                    && (!after.retains(
                        &cold.before_interval,
                        oldest_stable..cold.expected_newest_exclusive,
                    ) || cold
                        .before_interval
                        .rows()
                        .is_none_or(|rows| rows.start > oldest_stable)
                        || after.rows().is_none_or(|rows| rows.start > oldest_stable))
                {
                    return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
                }

                // Newest first, as for the resident rows: the oldest history
                // is what the limits leave out. A row the resident rows left
                // no room for leaves every older row out as well.
                let mut cold_lines = snapshot.into_rows();
                let mut first_kept = cold_prefix_line_count;
                if self.resident_oldest == store_newest {
                    for (index, line) in cold_lines.iter_mut().enumerate().rev() {
                        let stable_idx = match oldest_stable.checked_add(index as StableRowIndex) {
                            Some(idx) => idx,
                            None => return Err(
                                ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent,
                            ),
                        };
                        let replacement = cold
                            .fragments
                            .as_ref()
                            .and_then(|fragments| fragments.rows.get(&stable_idx));
                        match charge_checkpoint_line(replacement.unwrap_or(&*line), limits, usage) {
                            Ok(()) => {}
                            Err(ScreenCheckpointCaptureError::ResourceLimit { .. }) => break,
                            Err(error) => return Err(error),
                        }
                        *line = replacement.unwrap_or(&*line).semantic_checkpoint_clone();
                        first_kept = index;
                    }
                }
                cold_lines.drain(..first_kept);
                let left_out_of_snapshot = cold.before_interval.rows().map_or(0, |rows| {
                    usize::try_from(oldest_stable - rows.start).unwrap_or(0)
                });
                if first_kept + left_out_of_snapshot != 0 {
                    note_history_over_checkpoint_limits(first_kept + left_out_of_snapshot);
                }
                (
                    self.resident_oldest - cold_lines.len(),
                    Some(generation),
                    cold_lines.len(),
                    cold_lines,
                )
            } else {
                (
                    self.resident_oldest,
                    self.cold_snapshot_generation,
                    self.cold_prefix_line_count,
                    Vec::new(),
                )
            };

        let total_lines = cold_lines
            .len()
            .checked_add(self.resident_lines.len())
            .ok_or(ScreenCheckpointCaptureError::ArithmeticOverflow(
                "screen_lines",
            ))?;
        if usage.lines > limits.max_total_lines {
            return Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "screen_lines",
                observed: usage.lines,
                maximum: limits.max_total_lines,
            });
        }

        let mut lines = Vec::new();
        lines
            .try_reserve_exact(total_lines)
            .map_err(|_| ScreenCheckpointCaptureError::ResourceAllocation("screen_lines"))?;
        lines.append(&mut cold_lines);
        lines.extend(self.resident_lines);

        Ok(ScreenCheckpointParts {
            lines,
            stable_row_index_offset: oldest,
            cold_snapshot_generation,
            cold_prefix_line_count,
            allow_scrollback: self.allow_scrollback,
            keyboard_stack: self.keyboard_stack,
            physical_rows: self.physical_rows,
            physical_cols: self.physical_cols,
            dpi: self.dpi,
            saved_cursor: self.saved_cursor,
        })
    }
}

impl Screen {
    /// Rebuild a screen from parts that have already passed the terminal
    /// checkpoint validator.  Only semantic state is installed; all caches,
    /// workers, scorecards, telemetry, and configuration-derived policies come
    /// from a fresh `Screen::new` instance.
    #[cfg(feature = "use_serde")]
    pub(crate) fn from_validated_checkpoint_parts(
        parts: ScreenCheckpointParts,
        config: &Arc<dyn TerminalConfiguration>,
        seqno: SequenceNo,
        bidi_mode: BidiMode,
    ) -> Result<Self, ScreenCheckpointCaptureError> {
        let oldest = StableRowIndex::try_from(parts.stable_row_index_offset)
            .map_err(|_| ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?;
        let cold_prefix_line_count = StableRowIndex::try_from(parts.cold_prefix_line_count)
            .map_err(|_| ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?;
        let original_cold_prefix_newest_exclusive = oldest
            .checked_add(cold_prefix_line_count)
            .ok_or(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)?;
        if parts.cold_prefix_line_count > parts.lines.len().saturating_sub(parts.physical_rows)
            || (!parts.allow_scrollback
                && (parts.cold_prefix_line_count != 0 || parts.cold_snapshot_generation.is_some()))
        {
            return Err(ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent);
        }
        let size = TerminalSize {
            rows: parts.physical_rows,
            cols: parts.physical_cols,
            pixel_width: 0,
            pixel_height: 0,
            dpi: parts.dpi,
        };
        let mut screen =
            Self::try_new(size, config, parts.allow_scrollback, seqno, bidi_mode, true)
                .map_err(|_| ScreenCheckpointCaptureError::ResourceAllocation("screen"))?;
        screen.lines = Rows::Legacy(parts.lines.into());
        screen.stable_row_index_offset = parts.stable_row_index_offset;
        screen.recovery_scrollback = Some(RecoveryScrollbackBoundary {
            expected_generation: parts.cold_snapshot_generation,
            original_cold_prefix_newest_exclusive,
            supersede_cold_successors: false,
            cleared_since_checkpoint: false,
        });
        screen.keyboard_stack = parts.keyboard_stack;
        screen.saved_cursor = parts.saved_cursor;
        Ok(screen)
    }

    /// Create a new Screen with the specified dimensions.
    /// The Cells in the viewable portion of the screen are set to the
    /// default cell attributes.
    pub fn new(
        size: TerminalSize,
        config: &Arc<dyn TerminalConfiguration>,
        allow_scrollback: bool,
        seqno: SequenceNo,
        bidi_mode: BidiMode,
    ) -> Screen {
        Self::try_new(size, config, allow_scrollback, seqno, bidi_mode, false)
            // ubs:ignore[rust.ownership.panic-macro] — This infallible constructor cannot return a partially allocated screen; recovery uses the fallible constructor.
            .unwrap_or_else(|()| panic!("unable to allocate terminal screen"))
    }

    fn try_new(
        size: TerminalSize,
        config: &Arc<dyn TerminalConfiguration>,
        allow_scrollback: bool,
        seqno: SequenceNo,
        bidi_mode: BidiMode,
        checkpoint_restore: bool,
    ) -> Result<Screen, ()> {
        let physical_rows = size.rows.max(1);
        let physical_cols = size.cols.max(1);
        let scrollback_policy = ScrollbackPolicy::capture(config.as_ref());

        let capacity = if checkpoint_restore {
            0
        } else {
            physical_rows
                .checked_add(scrollback_hot_size(&scrollback_policy, allow_scrollback))
                .ok_or(())?
        };
        let engine = config.grid_engine();
        let mut lines = VecDeque::new();
        if engine == GridEngine::Legacy || checkpoint_restore {
            lines.try_reserve_exact(capacity).map_err(|_| ())?;
        }
        if !checkpoint_restore {
            for _ in 0..physical_rows {
                let mut line = Line::new(seqno);
                bidi_mode.apply_to_line(&mut line, seqno);
                lines.push_back(line);
            }
        }
        let hot_cap =
            physical_rows.saturating_add(scrollback_hot_size(&scrollback_policy, allow_scrollback));
        let lines = Self::rows_for_engine(
            engine,
            lines,
            physical_cols,
            hot_cap,
            seqno,
            &bidi_mode,
            checkpoint_restore,
        );

        Ok(Screen {
            lines,
            config: Arc::clone(config),
            scrollback_policy,
            scrollback_tiering: ScrollbackTieringState::default(),
            recovery_scrollback: None,
            allow_scrollback,
            physical_rows,
            physical_cols,
            stable_row_index_offset: 0,
            coordinate_identity: ScreenCoordinateIdentity::default(),
            layout_identity: ScreenLayoutIdentity::default(),
            selection_anchors: SelectionAnchorRegistry::default(),
            #[cfg(feature = "use_serde")]
            cold_visual_layout: None,
            #[cfg(feature = "use_serde")]
            stored_physical_layout: None,
            #[cfg(feature = "use_serde")]
            cold_geometry_index: None,
            #[cfg(feature = "use_serde")]
            cold_row_fragments: None,
            #[cfg(feature = "use_serde")]
            cold_visual_seqno: 0,
            #[cfg(feature = "use_serde")]
            cold_source_observation: None,
            #[cfg(feature = "use_serde")]
            cold_index_budget_exhausted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dpi: size.dpi,
            keyboard_stack: vec![],
            saved_cursor: None,
            rewrap_cache: None,
            rewrap_line_cache: HashMap::new(),
            rewrap_line_cache_order: VecDeque::new(),
            rewrap_scratch_slots: Vec::new(),
            rewrap_row_prefix_scratch: Vec::new(),
            rewrap_width_prefix_scratch: LineWrapWidthPrefixScratch::default(),
            cold_scrollback_worker: ColdScrollbackReflowWorker::default(),
            last_viewport_first_reflow_us: 0,
            resize_wrap_policy: ResizeWrapPolicy::from_terminal_configuration(config.as_ref()),
            last_resize_wrap_scorecard: None,
            last_resize_wrap_gate_payload: None,
            cursor_consistency_telemetry: CursorConsistencyTelemetry::default(),
            last_good_frame: None,
            last_good_frame_lifecycle: LastGoodFrameLifecycle::default(),
            #[cfg(test)]
            rewrap_line_cache_hits: 0,
            #[cfg(test)]
            forced_rollback_cause: None,
        })
    }

    /// The rows a new screen starts with (ft-yccm0.3.3.4): `lines` as they
    /// are, or for [`GridEngine::Page`] the same rows in PageGrid pages:
    /// empty, clustered, with the screen's bidi mode, as `Line::new` plus
    /// `apply_to_line` makes them. A screen restored from a checkpoint keeps
    /// legacy rows, and so does one wider than a page row can be.
    fn rows_for_engine(
        engine: GridEngine,
        lines: VecDeque<Line>,
        physical_cols: usize,
        hot_cap: usize,
        seqno: SequenceNo,
        bidi_mode: &BidiMode,
        checkpoint_restore: bool,
    ) -> Rows {
        let Ok(cols) = u16::try_from(physical_cols) else {
            return Rows::Legacy(lines);
        };
        if engine != GridEngine::Page || checkpoint_restore || cols == u16::MAX {
            return Rows::Legacy(lines);
        }
        let viewport = lines.len();
        let mut rows = PageRows::new(cols, viewport, hot_cap);
        rows.scroll(viewport, seqno, false, 0);
        for index in 0..viewport {
            if let Some((page, row)) = rows.page_row(index) {
                native::new_row(
                    page,
                    row,
                    physical_cols,
                    &CellAttributes::blank(),
                    Some(bidi_mode),
                    seqno,
                );
            }
        }
        Rows::Page(Box::new(rows))
    }

    /// The storage the screen's rows are in now (ft-yccm0.3.3.4). A
    /// page-engine screen reports [`GridEngine::Legacy`] once an operation
    /// the page engine does not perform yet has returned its rows to legacy
    /// storage.
    pub fn grid_engine(&self) -> GridEngine {
        if self.lines.page().is_some() {
            GridEngine::Page
        } else {
            GridEngine::Legacy
        }
    }

    /// Row `index` for a native PageGrid write (ft-yccm0.3.3.4). `None` for
    /// legacy rows, and for a row whose edited view no longer fits its page;
    /// the caller then edits the row's `Line`.
    fn page_row(&mut self, index: PhysRowIndex) -> Option<(&mut Page, u32)> {
        self.lines.page_mut()?.page_row(index)
    }

    pub fn full_reset(&mut self) {
        self.keyboard_stack.clear();
    }

    pub(crate) fn set_config(&mut self, config: &Arc<dyn TerminalConfiguration>) {
        let resize_wrap_policy = ResizeWrapPolicy::from_terminal_configuration(config.as_ref());
        self.install_prepared_config(config, resize_wrap_policy);
    }

    pub(crate) fn install_prepared_config(
        &mut self,
        config: &Arc<dyn TerminalConfiguration>,
        resize_wrap_policy: ResizeWrapPolicy,
    ) {
        self.invalidate_layout_witnesses();
        if self.resize_wrap_policy != resize_wrap_policy {
            // Width/DPI cache keys describe results under the previous policy.
            // Keep the logical content, but recompute wraps and quality evidence.
            if let Some(cache) = self.rewrap_cache.as_mut() {
                Arc::make_mut(cache).clear_wraps();
            }
            self.last_resize_wrap_scorecard = None;
            self.last_resize_wrap_gate_payload = None;
        }
        self.config = Arc::clone(config);
        self.scrollback_policy = ScrollbackPolicy::capture(config.as_ref());
        self.resize_wrap_policy = resize_wrap_policy;
        self.clear_rewrap_line_cache();
    }

    /// Re-reads [`ScrollbackPolicy`] from the installed configuration; see
    /// `TerminalState::refresh_batch_config`.
    pub(crate) fn refresh_scrollback_policy(&mut self) {
        self.scrollback_policy = ScrollbackPolicy::capture(self.config.as_ref());
    }

    #[cfg(feature = "use_serde")]
    fn validated_recovery_scrollback_boundary(
        &self,
    ) -> Result<RecoveryScrollbackBoundary, ScrollbackActivationError> {
        let recovery = self
            .recovery_scrollback
            .ok_or(ScrollbackActivationError::MissingRecoveryBoundary)?;
        let oldest = StableRowIndex::try_from(self.stable_row_index_offset)
            .map_err(|_| ScrollbackActivationError::InvalidRecoveryBoundary)?;
        let resident_count = StableRowIndex::try_from(self.lines.len())
            .map_err(|_| ScrollbackActivationError::InvalidRecoveryBoundary)?;
        let newest = oldest
            .checked_add(resident_count)
            .ok_or(ScrollbackActivationError::InvalidRecoveryBoundary)?;
        if recovery.original_cold_prefix_newest_exclusive < oldest
            || recovery.original_cold_prefix_newest_exclusive > newest
            || (!self.allow_scrollback
                && (recovery.original_cold_prefix_newest_exclusive != oldest
                    || recovery.expected_generation.is_some()))
        {
            return Err(ScrollbackActivationError::InvalidRecoveryBoundary);
        }
        Ok(recovery)
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn preflight_recovery_without_scrollback(
        &self,
    ) -> Result<(), ScrollbackActivationError> {
        self.validated_recovery_scrollback_boundary()?;
        if self.allow_scrollback {
            return Err(ScrollbackActivationError::InvalidRecoveryBoundary);
        }
        Ok(())
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn preflight_recovery_checkpoint_boundary(
        &self,
    ) -> Result<(), ScreenCheckpointCaptureError> {
        self.validated_recovery_scrollback_boundary()
            .map(|_| ())
            .map_err(|_| ScreenCheckpointCaptureError::ColdScrollbackMetadataInconsistent)
    }

    /// Let activation supersede a cold store that advanced past the
    /// checkpoint's generation, through any clear the model replayed. Only a
    /// caller whose model is authoritative past the checkpoint may ask for
    /// this.
    #[cfg(feature = "use_serde")]
    pub(crate) fn supersede_recovered_cold_successors(&mut self) {
        if let Some(recovery) = self.recovery_scrollback.as_mut() {
            recovery.supersede_cold_successors = true;
        }
    }

    /// Rows a replay let go can be part of the recovered cold prefix, which
    /// then starts at the oldest row left.
    fn raise_recovery_boundary_to_oldest_row(&mut self) {
        if let Some(recovery) = self.recovery_scrollback.as_mut() {
            // An offset too large to name fails the boundary check, closed.
            let oldest = StableRowIndex::try_from(self.stable_row_index_offset)
                .unwrap_or(StableRowIndex::MAX);
            recovery.original_cold_prefix_newest_exclusive =
                recovery.original_cold_prefix_newest_exclusive.max(oldest);
        }
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn finish_recovery_without_scrollback(&mut self) {
        debug_assert!(!self.allow_scrollback);
        self.recovery_scrollback = None;
    }

    /// Atomically publish the exact desired cold prefix before removing any
    /// recovered resident row. Every fallible calculation and sink operation
    /// precedes the in-memory split, so an error leaves the complete model
    /// available for retry.
    ///
    /// A replay lets rows go as it scrolls past the retention, and a recovered
    /// model can still hold more scrollback than the live configuration
    /// retains: its resize can have rewrapped rows into more of them. Those
    /// oldest rows are the ones the live terminal would have dropped, so they
    /// are dropped here and never published. Refusing them instead failed the
    /// pane's spawn or restore outright (ft-gufg7).
    #[cfg(feature = "use_serde")]
    pub(crate) fn activate_recovered_scrollback(
        &mut self,
        live_config: &Arc<dyn TerminalConfiguration>,
    ) -> Result<(), ScrollbackActivationError> {
        let recovery = self.validated_recovery_scrollback_boundary()?;
        if !self.allow_scrollback {
            return Err(ScrollbackActivationError::InvalidRecoveryBoundary);
        }

        let recovered_scrollback = self.lines.len().saturating_sub(self.physical_rows);
        let live_policy = ScrollbackPolicy::capture(live_config.as_ref());
        let configured_scrollback = live_policy.size;
        let evicted = recovered_scrollback.saturating_sub(configured_scrollback);
        let resident_scrollback = recovered_scrollback - evicted;
        let retained_offset = self
            .stable_row_index_offset
            .checked_add(evicted)
            .ok_or(ScrollbackActivationError::InvalidRecoveryBoundary)?;

        let tier = live_policy.tier;
        let desired_hot_rows = if tier.enabled {
            scrollback_hot_size(&live_policy, true)
        } else {
            resident_scrollback
        };
        let cold_prefix_line_count = resident_scrollback.saturating_sub(desired_hot_rows);
        let max_retained_rows = if tier.enabled {
            configured_scrollback.saturating_sub(desired_hot_rows)
        } else {
            0
        };
        if cold_prefix_line_count > max_retained_rows {
            return Err(ScrollbackActivationError::ConfiguredRetentionInsufficient);
        }

        let new_resident_oldest = retained_offset
            .checked_add(cold_prefix_line_count)
            .ok_or(ScrollbackActivationError::InvalidRecoveryBoundary)?;
        let newest_stable_row_exclusive = StableRowIndex::try_from(new_resident_oldest)
            .map_err(|_| ScrollbackActivationError::InvalidRecoveryBoundary)?;
        let oldest_stable_row = if cold_prefix_line_count == 0 {
            None
        } else {
            Some(
                StableRowIndex::try_from(retained_offset)
                    .map_err(|_| ScrollbackActivationError::InvalidRecoveryBoundary)?,
            )
        };

        let sink = live_config.scrollback_spill_sink();
        if sink.is_none()
            && (recovery.expected_generation.is_some()
                || cold_prefix_line_count != 0
                || (tier.enabled && max_retained_rows != 0))
        {
            return Err(ScrollbackActivationError::MissingStorageCapability);
        }

        let next_coordinate_identity = ScreenCoordinateIdentity::default();
        let next_layout_identity = ScreenLayoutIdentity::default();
        if let Some(sink) = sink {
            // The prefix is the recovered rows after the evicted ones.
            let (first, second) = self.lines.legacy_mut().as_slices();
            let prefix_end = evicted + cold_prefix_line_count;
            let prefix = ScrollbackPrefix::from_slices(
                oldest_stable_row,
                newest_stable_row_exclusive,
                &first[evicted.min(first.len())..prefix_end.min(first.len())],
                &second
                    [evicted.saturating_sub(first.len())..prefix_end.saturating_sub(first.len())],
            )
            .map_err(ScrollbackActivationError::Spill)?;
            let ancestry = recovery
                .expected_generation
                .filter(|_| recovery.supersede_cold_successors)
                .map(|ancestor| ScrollbackAncestry {
                    ancestor,
                    cleared_since: recovery.cleared_since_checkpoint,
                });
            // A store that continues into these rows keeps what the checkpoint
            // left out; anything else is replaced.
            let extended = match ancestry {
                Some(ancestry) => sink
                    .extend_scrollback_to_prefix(ancestry, &prefix, max_retained_rows)
                    .map_err(ScrollbackActivationError::Spill)?
                    .map(|commit| (ancestry, commit)),
                None => None,
            };
            if let Some((ancestry, commit)) = extended {
                let model_oldest = oldest_stable_row.unwrap_or(newest_stable_row_exclusive);
                if !ancestry.admits(commit.generation())
                    || commit
                        .oldest_stable_row()
                        .is_none_or(|kept| kept > model_oldest)
                    || commit.newest_stable_row_exclusive() != newest_stable_row_exclusive
                {
                    return Err(ScrollbackActivationError::CommitOutcomeIndeterminate);
                }
            } else {
                let commit = match ancestry {
                    Some(ancestry) => sink.replace_scrollback_prefix_superseding(
                        ancestry,
                        prefix,
                        max_retained_rows,
                    ),
                    None => sink.replace_scrollback_prefix(
                        recovery.expected_generation,
                        prefix,
                        max_retained_rows,
                    ),
                }
                .map_err(ScrollbackActivationError::Spill)?;
                let generation_is_valid = match (ancestry, recovery.expected_generation) {
                    (Some(ancestry), _) => ancestry.admits_receipt(commit.generation()),
                    (None, Some(expected)) => {
                        commit.generation().content_epoch() == expected.content_epoch()
                            && expected
                                .revision()
                                .checked_add(1)
                                .is_some_and(|revision| commit.generation().revision() == revision)
                    }
                    (None, None) => commit.generation().revision() == 1,
                };
                if !generation_is_valid
                    || commit.oldest_stable_row() != oldest_stable_row
                    || commit.newest_stable_row_exclusive() != newest_stable_row_exclusive
                {
                    return Err(ScrollbackActivationError::CommitOutcomeIndeterminate);
                }
            }
        }

        // The sink receipt is now verified. These operations are allocation
        // free and infallible: publish-before-remove is the activation commit
        // order, and no later step may strand the only copy of a row.
        if evicted != 0 {
            warn!(
                "recovered scrollback held {recovered_scrollback} rows; the configured \
                 {configured_scrollback} retains the newest, as the live terminal would have"
            );
        }
        self.coordinate_identity = next_coordinate_identity;
        self.layout_identity = next_layout_identity;
        self.lines.discard_prefix(evicted + cold_prefix_line_count);
        self.stable_row_index_offset = new_resident_oldest;
        self.scrollback_tiering.reset();
        self.recovery_scrollback = None;
        Ok(())
    }

    #[cfg(any(test, feature = "use_serde"))]
    pub(crate) fn resize_wrap_policy(&self) -> ResizeWrapPolicy {
        self.resize_wrap_policy
    }

    #[cfg(test)]
    pub(crate) fn set_resize_wrap_policy(&mut self, policy: ResizeWrapPolicy) {
        let config = Arc::clone(&self.config);
        self.install_prepared_config(&config, policy);
    }

    #[cfg(test)]
    pub(crate) fn last_resize_wrap_gate_payload(&self) -> Option<&str> {
        self.last_resize_wrap_gate_payload.as_deref()
    }

    #[cfg(test)]
    fn force_resize_commit_rollback(&mut self, cause: LastGoodFrameRollbackCause) {
        self.forced_rollback_cause = Some(cause);
    }

    fn hot_scrollback_size(&self) -> usize {
        scrollback_hot_size(&self.scrollback_policy, self.allow_scrollback)
    }

    fn tiered_scrollback_warm_max_bytes(&self) -> usize {
        if !self.allow_scrollback {
            return 0;
        }
        let tier = self.scrollback_policy.tier;
        if !tier.enabled {
            return 0;
        }
        tier.warm_max_bytes.min(SCROLLBACK_WARM_MAX_BYTES_CAP)
    }

    fn cold_sink_retention_rows(&self) -> usize {
        if !self.allow_scrollback {
            return 0;
        }
        self.scrollback_policy
            .size
            .saturating_sub(self.hot_scrollback_size())
    }

    fn cold_sink_retained_rows(&self) -> usize {
        self.config
            .scrollback_spill_sink()
            .map(|sink| sink.retained_scrollback_rows())
            .unwrap_or(0)
    }

    fn cold_sink_retained_bytes(&self) -> usize {
        self.config
            .scrollback_spill_sink()
            .map(|sink| sink.retained_scrollback_bytes())
            .unwrap_or(0)
    }

    fn oldest_reachable_stable_row(&self) -> StableRowIndex {
        #[cfg(feature = "use_serde")]
        if let Some(layout) = self.current_cold_visual_layout() {
            return layout.visual.start;
        }
        let hot_top = self.phys_to_stable_row_index(0);
        let Some(sink) = self.config.scrollback_spill_sink() else {
            return hot_top;
        };
        let oldest = match sink.try_capture_scrollback_interval() {
            crate::config::ScrollbackIntervalCapture::Ready(interval) => {
                interval.rows().map(|rows| rows.start)
            }
            crate::config::ScrollbackIntervalCapture::Busy => {
                #[cfg(feature = "use_serde")]
                {
                    if let Some((before_sink, interval)) = &self.cold_source_observation {
                        if Arc::ptr_eq(before_sink, &sink) {
                            interval.rows().map(|rows| rows.start)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                #[cfg(not(feature = "use_serde"))]
                None
            }
            crate::config::ScrollbackIntervalCapture::Unavailable => None,
        };
        oldest.unwrap_or(hot_top).min(hot_top)
    }

    fn estimate_line_bytes(line: &Line) -> usize {
        Self::estimate_row_bytes(line.len())
    }

    /// [`Self::estimate_line_bytes`] of a row `len` cells long.
    fn estimate_row_bytes(len: usize) -> usize {
        len.saturating_mul(std::mem::size_of::<Cell>())
            .max(std::mem::size_of::<Line>())
    }

    fn apply_cold_spill_outcome(
        &mut self,
        seqno: SequenceNo,
        spill_outcome: ScrollbackSpillOutcome,
        reason: &'static str,
    ) {
        if spill_outcome.cold_lines_evicted == 0 {
            return;
        }
        if self
            .config
            .scrollback_spill_sink()
            .is_some_and(|sink| sink.requires_scrollback_flush())
        {
            // Queue admission is only a memory transfer. The deferred adapter
            // reports actual durable acknowledgements after its backing write;
            // never manufacture worker completions here before that happens.
            return;
        }

        self.cold_scrollback_worker
            .begin_intent(seqno, spill_outcome.cold_lines_evicted);
        self.cold_scrollback_worker
            .complete_cold_batch(seqno, spill_outcome.cold_lines_evicted);
        self.cold_scrollback_worker.finish_intent(
            seqno,
            Duration::from_millis(1),
            spill_outcome.cold_lines_evicted,
        );
        debug!(
            "tiered_scrollback_cold_spill reason={} seqno={} cold_lines_evicted={} cold_bytes_evicted={} warm_resident_lines={} warm_resident_bytes={}",
            reason,
            seqno,
            spill_outcome.cold_lines_evicted,
            spill_outcome.cold_bytes_evicted,
            self.scrollback_tiering.warm_resident_lines(),
            self.scrollback_tiering.warm_bytes
        );
    }

    fn record_scrollback_spill(
        &mut self,
        stable_row: StableRowIndex,
        line: &Line,
        seqno: SequenceNo,
    ) -> bool {
        // The row has left `lines`, and the scroll offering it adds one.
        let rows_left = self.lines.len().saturating_add(1);
        self.record_scrollback_spill_leaving(stable_row, line, seqno, rows_left)
    }

    /// [`Self::record_scrollback_spill`], where `rows_left` is how many rows
    /// the screen holds once the offered row has gone, counting rows the
    /// scroll still adds; only a pane without a store reads it (ft-qvt9l.1).
    /// scroll_up's move loop has removed the row and adds one (`len + 1`),
    /// its extra removals add none (`len`), and page_scroll_up removes its
    /// rows only after offering them all.
    fn record_scrollback_spill_leaving(
        &mut self,
        stable_row: StableRowIndex,
        line: &Line,
        seqno: SequenceNo,
        rows_left: usize,
    ) -> bool {
        if !self.allow_scrollback {
            return true;
        }
        if self.hot_scrollback_size() == 0 {
            return true;
        }
        let tier = self.scrollback_policy.tier;
        if !tier.enabled {
            return true;
        }
        let max_retained_rows = self.cold_sink_retention_rows();
        if max_retained_rows > 0 {
            let Some(sink) = self.config.scrollback_spill_sink() else {
                // ft-qvt9l: no store ever opened for this pane (a full disk,
                // a directory it cannot create). Keep classic bounded
                // scrollback: hold rows until the whole `scrollback_lines`
                // is resident, then let the oldest go, instead of holding
                // every row in memory for the pane's life. The row goes
                // while the rows left would still reach the limit. Counting a
                // new row for scroll_up's extra removals too freed one more
                // row on one scroll and refused the next, so at the limit
                // every other new row was allocated, not recycled; the page
                // engine, offering rows before removing any, dropped every row
                // above the hot tier at once (ft-qvt9l.1).
                let resident_limit = self
                    .physical_rows
                    .saturating_add(self.scrollback_policy.size);
                return rows_left >= resident_limit;
            };
            #[cfg(not(feature = "use_serde"))]
            if !sink.store_scrollback_line(stable_row, line, max_retained_rows) {
                return false;
            }
            #[cfg(feature = "use_serde")]
            match sink.store_scrollback_line_with_receipt(stable_row, line, max_retained_rows) {
                crate::config::ScrollbackLineAdmission::Refused => return false,
                crate::config::ScrollbackLineAdmission::Admitted {
                    interval: Some(interval),
                } => {
                    self.transport_selection_anchors_to_cold(&sink, &interval, stable_row, line);
                    self.advance_cold_seam_alignment(&sink, &interval, stable_row);
                    self.record_cold_geometry_row(
                        Arc::clone(&sink),
                        interval.clone(),
                        stable_row,
                        line,
                    );
                    self.record_stored_physical_row(sink, interval, stable_row, line);
                }
                crate::config::ScrollbackLineAdmission::Admitted { interval: None } => {
                    self.stored_physical_layout = None;
                    self.cold_geometry_index = None;
                }
            }
        }
        self.record_warm_spill(Self::estimate_line_bytes(line), seqno);
        true
    }

    /// The warm-tier accounting at the end of [`Self::record_scrollback_spill`],
    /// for a row of `line_bytes` (see [`Self::estimate_row_bytes`]).
    fn record_warm_spill(&mut self, line_bytes: usize, seqno: SequenceNo) {
        let spill_outcome = self
            .scrollback_tiering
            .record_spill(line_bytes, self.tiered_scrollback_warm_max_bytes());
        self.apply_cold_spill_outcome(seqno, spill_outcome, "budget_overflow");
    }

    #[cfg(feature = "use_serde")]
    fn advance_cold_seam_alignment(
        &mut self,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: &crate::config::ScrollbackInterval,
        row: StableRowIndex,
    ) {
        let previous = self.cold_row_fragments.clone();
        self.advance_cold_seam_alignment_inner(sink, interval, row);
        if let (Some(previous), Some(current)) = (previous, &self.cold_row_fragments) {
            if !Arc::ptr_eq(&previous, current) && Arc::ptr_eq(&previous.rows, &current.rows) {
                for entry in &mut self.selection_anchors.0 {
                    for point in entry.cold_points.iter_mut().flatten() {
                        if point
                            .group
                            .fragments
                            .as_ref()
                            .is_some_and(|old| old.as_ptr() == Arc::as_ptr(&previous))
                        {
                            point.group.fragments = Some(Arc::downgrade(current));
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "use_serde")]
    fn transport_selection_anchors_to_cold(
        &mut self,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: &crate::config::ScrollbackInterval,
        row: StableRowIndex,
        line: &Line,
    ) {
        self.selection_anchors.0.retain_mut(|entry| {
            let last = entry.points.iter().flatten().map(|point| point.row).max();
            let first = entry.points.iter().flatten().map(|point| point.row).min();
            let includes = last.is_some_and(|last| row <= last)
                && (entry.cold_points.iter().any(Option::is_some)
                    || first.is_some_and(|first| row >= first));
            if includes && line.changed_since(entry.source_sequence) {
                return false;
            }
            for index in 0..3 {
                if let Some(point) = entry.points[index].filter(|point| point.row == row) {
                    let Some(end) = row.checked_add(1) else {
                        return false;
                    };
                    entry.cold_points[index] = Some(ColdSelectionPointAnchor {
                        group: ColdViewportAnchor {
                            sink: Arc::downgrade(sink),
                            interval: interval.clone(),
                            source: row..end,
                            cells: point.column.unwrap_or(0),
                            fragments: None,
                        },
                        before: point.column.is_none() && entry.normalized_start != Some(index),
                    });
                    entry.points[index] = None;
                }
            }
            true
        });
    }

    #[cfg(feature = "use_serde")]
    fn advance_cold_seam_alignment_inner(
        &mut self,
        sink: &Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: &crate::config::ScrollbackInterval,
        row: StableRowIndex,
    ) {
        let Some(end) = row.checked_add(1) else {
            return;
        };
        let Some(fragments) = self.cold_row_fragments.as_mut() else {
            return;
        };
        if !Arc::ptr_eq(&fragments.sink, sink)
            || !fragments.aligned_at(row, self.physical_cols, self.dpi, self.resize_wrap_policy)
            || !interval.retains(&fragments.interval, fragments.aligned_source_start..row)
            || !interval.rows().is_some_and(|rows| rows.end == end)
        {
            return;
        }
        // The admitted row was already laid out on the resident side of this
        // exact seam. Moving it to the sink does not require reflowing its
        // continuation. Keep prior readers' certificates immutable: changing
        // their frontier would authorize cells they never captured.
        // The immutable row map is shared, so this copies only bounded metadata.
        let fragments = Arc::make_mut(fragments);
        fragments.aligned_frontier = end;
        fragments.interval = interval.clone();
    }

    #[cfg(feature = "use_serde")]
    fn record_cold_geometry_row(
        &mut self,
        sink: Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: crate::config::ScrollbackInterval,
        row: StableRowIndex,
        line: &Line,
    ) {
        if !cold_geometry_capture_enabled() {
            self.cold_geometry_index = None;
            return;
        }
        let extends = self.cold_geometry_index.as_ref().is_some_and(|index| {
            Arc::ptr_eq(&sink, &index.sink)
                && interval.same_lineage(&index.interval)
                && index.source.end == row
        });
        if !extends {
            self.cold_geometry_index = Some(ColdGeometryIndex {
                sink,
                interval: interval.clone(),
                source: row..row,
                pages: VecDeque::new(),
                head_skip: 0,
                geometry_bytes: 0,
                calculation: Arc::default(),
            });
        }
        let index = self.cold_geometry_index.as_mut().unwrap();
        index.interval = interval;
        if index.append(row, line).is_none() {
            self.cold_geometry_index = None;
        }
    }

    #[cfg(feature = "use_serde")]
    fn record_stored_physical_row(
        &mut self,
        sink: Arc<dyn crate::config::ScrollbackSpillSink>,
        interval: crate::config::ScrollbackInterval,
        row: StableRowIndex,
        line: &Line,
    ) {
        let Some(end) = row.checked_add(1) else {
            self.stored_physical_layout = None;
            return;
        };
        if self.cold_row_fragments.is_some()
            || !interval
                .rows()
                .is_some_and(|rows| rows.start <= row && rows.end == end)
        {
            self.stored_physical_layout = None;
            return;
        }
        let extends = self.stored_physical_layout.as_ref().is_some_and(|stored| {
            Arc::ptr_eq(&sink, &stored.sink)
                && self.matches_coordinate_witness(&stored.witness)
                && interval.same_lineage(&stored.interval)
                && stored.source.end == row
        });
        if !extends {
            self.stored_physical_layout = Some(StoredPhysicalLayout {
                sink,
                interval: interval.clone(),
                witness: self.capture_coordinate_witness(),
                source: row..row,
                groups: VecDeque::new(),
                open_tail: false,
            });
        }
        let stored = self.stored_physical_layout.as_mut().unwrap();
        stored.interval = interval;
        if !stored.append(row, line) {
            self.stored_physical_layout = None;
        }
    }

    /// Transfer a bounded slice of hot-tier overflow. The parser releases the
    /// terminal between slices without flushing a partially filled sink.
    /// One oversized physical row is indivisible, but cannot share a slice
    /// with another row once it exhausts the column-work budget.
    pub(crate) fn trim_deferred_scrollback(&mut self, seqno: SequenceNo) -> DeferredScrollbackTrim {
        const MAX_ROWS: usize = 16;
        const MAX_COLUMNS: usize = 2048;
        if !self.allow_scrollback
            || self.recovery_scrollback.is_some()
            || !self.scrollback_policy.tier.enabled
            || !self
                .config
                .scrollback_spill_sink()
                .is_some_and(|sink| sink.requires_scrollback_flush())
        {
            return DeferredScrollbackTrim::Settled { moved: false };
        }
        let limit = self
            .physical_rows
            .saturating_add(self.hot_scrollback_size());
        let excess = self.lines.len().saturating_sub(limit);
        if excess == 0 {
            return DeferredScrollbackTrim::Settled { moved: false };
        }
        let mut moved = 0usize;
        let mut columns = 0usize;
        let result = loop {
            if moved == excess {
                break DeferredScrollbackTrim::Settled { moved: true };
            }
            if moved == MAX_ROWS {
                break DeferredScrollbackTrim::Yielded;
            }
            let width = self
                .lines
                .page()
                .map_or_else(|| self.lines[moved].len(), |rows| rows.row_len(moved))
                .max(1);
            if moved > 0 && width > MAX_COLUMNS.saturating_sub(columns) {
                break DeferredScrollbackTrim::Yielded;
            }
            let line = self.lines[moved].clone_content();
            let stable_row = self.stable_row_index_for_removed_top(moved);
            // The prior pop-then-offer path counted the offered row in this
            // retention estimate. Offer first and keep refused rows in place.
            let rows_left = self.lines.len() - moved;
            if !self.record_scrollback_spill_leaving(stable_row, &line, seqno, rows_left) {
                break DeferredScrollbackTrim::AdmissionBlocked { moved: moved > 0 };
            }
            moved += 1;
            columns = columns.saturating_add(width);
        };
        if moved > 0 {
            self.lines.discard_prefix(moved);
            self.advance_stable_row_index_offset(moved);
        }
        result
    }

    /// Force all warm-tier residency into cold-tier accounting.
    ///
    /// This is the low-level primitive needed by fleet-level memory actions
    /// such as `EvictWarmScrollback` and emergency cleanup paths.
    pub fn evict_warm_scrollback(&mut self, seqno: SequenceNo) -> usize {
        if !self.allow_scrollback {
            return 0;
        }
        let tier = self.scrollback_policy.tier;
        if !tier.enabled {
            return 0;
        }

        let spill_outcome = self.scrollback_tiering.evict_all_warm();
        let evicted = spill_outcome.cold_lines_evicted;
        self.apply_cold_spill_outcome(seqno, spill_outcome, "manual_evict");
        evicted
    }

    fn visible_frame_snapshot(&self) -> Vec<Line> {
        let start = self.lines.len().saturating_sub(self.physical_rows);
        self.lines
            .iter()
            .skip(start)
            .take(self.physical_rows)
            .cloned()
            .collect()
    }

    fn estimate_frame_bytes(lines: &[Line]) -> usize {
        lines
            .iter()
            .map(|line| {
                line.len()
                    .saturating_mul(std::mem::size_of::<Cell>())
                    .max(std::mem::size_of::<Line>())
            })
            .sum()
    }

    fn retained_frame_byte_budget(&self) -> usize {
        self.physical_rows
            .saturating_mul(self.physical_cols.max(1))
            .saturating_mul(std::mem::size_of::<Cell>())
            .saturating_mul(LAST_GOOD_FRAME_MAX_BYTES_MULTIPLIER.max(1))
    }

    /// Every cell write lands here; with no frame retained (the usual case)
    /// it is one inlined check.
    #[inline]
    fn invalidate_last_good_frame(
        &mut self,
        transition: LastGoodFrameTransition,
        seqno: Option<SequenceNo>,
    ) {
        if self.last_good_frame.is_some() {
            self.invalidate_retained_last_good_frame(transition, seqno);
        }
    }

    #[inline(never)]
    fn invalidate_retained_last_good_frame(
        &mut self,
        transition: LastGoodFrameTransition,
        seqno: Option<SequenceNo>,
    ) {
        if let Some(prior) = self.last_good_frame.take() {
            self.last_good_frame_lifecycle.invalidation_count = self
                .last_good_frame_lifecycle
                .invalidation_count
                .saturating_add(1);
            self.last_good_frame_lifecycle.current_retained_bytes = 0;
            let lineage_id = self
                .last_good_frame_lifecycle
                .last_lineage_id
                .saturating_add(1);
            self.last_good_frame_lifecycle.last_lineage_id = lineage_id;
            debug!(
                "last_good_frame_lineage id={} transition={} action=invalidate seqno={:?} prior_lineage_id={} prior_seqno={} prior_dims={}x{} prior_signature={} prior_bytes={} prior_lines={}",
                lineage_id,
                transition.as_str(),
                seqno,
                prior.lineage_id,
                prior.captured_seqno,
                prior.cols,
                prior.rows,
                prior.layout_signature,
                prior.estimated_bytes,
                prior.visible_lines.len()
            );
        }
    }

    fn retain_last_good_frame(&mut self, seqno: SequenceNo, transition: LastGoodFrameTransition) {
        let visible_lines = self.visible_frame_snapshot();
        let estimated_bytes = Self::estimate_frame_bytes(&visible_lines);
        let budget_bytes = self.retained_frame_byte_budget();
        self.last_good_frame_lifecycle.last_budget_bytes = budget_bytes;

        if estimated_bytes > budget_bytes {
            self.last_good_frame_lifecycle.drop_over_budget_count = self
                .last_good_frame_lifecycle
                .drop_over_budget_count
                .saturating_add(1);
            self.invalidate_last_good_frame(transition, Some(seqno));
            debug!(
                "last_good_frame_lineage id={} transition={} action=drop_over_budget seqno={} estimated_bytes={} budget_bytes={}",
                self.last_good_frame_lifecycle.last_lineage_id,
                transition.as_str(),
                seqno,
                estimated_bytes,
                budget_bytes
            );
            return;
        }

        let layout_signature = Self::compute_layout_signature_for_lines(visible_lines.iter());
        let prior_dims = self
            .last_good_frame
            .as_ref()
            .map(|frame| format!("{}x{}", frame.cols, frame.rows))
            .unwrap_or_else(|| "none".to_string());
        let prior_signature = self
            .last_good_frame
            .as_ref()
            .map(|frame| frame.layout_signature.to_string())
            .unwrap_or_else(|| "none".to_string());
        let action = if self.last_good_frame.is_some() {
            "replace"
        } else {
            "retain"
        };

        self.last_good_frame_lifecycle.capture_count = self
            .last_good_frame_lifecycle
            .capture_count
            .saturating_add(1);
        self.last_good_frame_lifecycle.current_retained_bytes = estimated_bytes;
        self.last_good_frame_lifecycle.peak_retained_bytes = self
            .last_good_frame_lifecycle
            .peak_retained_bytes
            .max(estimated_bytes);
        let lineage_id = self
            .last_good_frame_lifecycle
            .last_lineage_id
            .saturating_add(1);
        self.last_good_frame_lifecycle.last_lineage_id = lineage_id;
        self.last_good_frame = Some(LastGoodFrame {
            visible_lines,
            cols: self.physical_cols,
            rows: self.physical_rows,
            dpi: self.dpi,
            layout_signature,
            captured_seqno: seqno,
            estimated_bytes,
            lineage_id,
        });

        debug!(
            "last_good_frame_lineage id={} transition={} action={} seqno={} dims={}x{} signature={} bytes={} budget_bytes={} prior_dims={} prior_signature={}",
            lineage_id,
            transition.as_str(),
            action,
            seqno,
            self.physical_cols,
            self.physical_rows,
            layout_signature,
            estimated_bytes,
            budget_bytes,
            prior_dims,
            prior_signature
        );
    }

    fn rollback_to_last_good_frame(
        &mut self,
        seqno: SequenceNo,
        cause: LastGoodFrameRollbackCause,
    ) -> bool {
        let Some(frame) = self.last_good_frame.clone() else {
            self.last_good_frame_lifecycle
                .rollback_missing_snapshot_count = self
                .last_good_frame_lifecycle
                .rollback_missing_snapshot_count
                .saturating_add(1);
            warn!(
                "last_good_frame_rollback cause={} action=missing_snapshot seqno={}",
                cause.as_str(),
                seqno
            );
            return false;
        };

        let prior_rows = self.physical_rows;
        let prior_cols = self.physical_cols;
        let prior_dpi = self.dpi;
        let old_visible_start = self.lines.len().saturating_sub(prior_rows);
        self.lines.truncate(old_visible_start);
        self.lines.extend(frame.visible_lines.iter().cloned());
        self.physical_rows = frame.rows;
        self.physical_cols = frame.cols;
        self.dpi = frame.dpi;
        self.mark_visible_lines_dirty(seqno);
        self.last_good_frame_lifecycle.rollback_count = self
            .last_good_frame_lifecycle
            .rollback_count
            .saturating_add(1);
        debug!(
            "last_good_frame_rollback cause={} action=applied seqno={} prior_dims={}x{} prior_dpi={} restored_dims={}x{} restored_dpi={} lineage_id={} signature={} bytes={} visible_lines={}",
            cause.as_str(),
            seqno,
            prior_cols,
            prior_rows,
            prior_dpi,
            frame.cols,
            frame.rows,
            frame.dpi,
            frame.lineage_id,
            frame.layout_signature,
            frame.estimated_bytes,
            frame.visible_lines.len()
        );
        true
    }

    fn mark_visible_lines_dirty(&mut self, seqno: SequenceNo) {
        let start = self.lines.len().saturating_sub(self.physical_rows);
        for idx in start..self.lines.len() {
            self.lines[idx].update_last_change_seqno(seqno);
        }
    }

    fn blank_line_borrowing_bidi(&self, seqno: SequenceNo) -> Line {
        let mut line = Line::new(seqno);
        if let Some((enabled, hint)) = self.lines.back().map(Line::bidi_info) {
            line.set_bidi_info(enabled, hint, seqno);
        }
        line
    }

    fn wrap_single_logical_line_for_resize(
        line: Line,
        physical_cols: usize,
        seqno: SequenceNo,
        policy: ResizeWrapPolicy,
        width_prefix_scratch: &mut LineWrapWidthPrefixScratch,
    ) -> (Vec<Line>, Option<MonospaceLineWrapScorecard>) {
        if line.len() <= physical_cols {
            return (vec![line], None);
        }

        let layout = Self::plan_terminal_line_wrap(
            line,
            physical_cols,
            policy.kp_cost_model,
            width_prefix_scratch,
        );
        let scorecard = policy.scorecard_enabled.then(|| layout.scorecard());
        (
            layout.deferred_rows(0..layout.row_count(), seqno),
            scorecard,
        )
    }

    // Stored terminal separators are content, including the spaces before an
    // insertion point. The generic wrap planner trims them and can thereby
    // move the cursor or join the next character to the preceding word.
    // This includes all-space paragraphs: trimming them destroys insertion
    // offsets just as surely as trimming the spaces following a visible word.
    fn plan_terminal_line_wrap(
        line: Line,
        cols: usize,
        cost_model: MonospaceKpCostModel,
        scratch: &mut LineWrapWidthPrefixScratch,
    ) -> LineWrapLayout {
        line.plan_wrap_preserving_trailing_spaces(cols, cost_model, scratch)
    }

    #[cfg(feature = "use_serde")]
    fn wrap_cold_logical_line(
        logical: Line,
        cols: usize,
        seqno: SequenceNo,
        policy: ResizeWrapPolicy,
        incomplete_prefix: bool,
        max_rows: usize,
    ) -> Option<Vec<Line>> {
        if incomplete_prefix && logical.len() == 0 {
            return Some(Vec::new());
        }
        let mut rows = if logical.len() <= cols {
            if max_rows == 0 {
                return None;
            }
            vec![logical]
        } else {
            let mut scratch = LineWrapWidthPrefixScratch::default();
            let layout = if incomplete_prefix {
                logical.plan_wrap_preserving_trailing_spaces(
                    cols,
                    policy.kp_cost_model,
                    &mut scratch,
                )
            } else {
                Self::plan_terminal_line_wrap(logical, cols, policy.kp_cost_model, &mut scratch)
            };
            // Natural word boundaries can leave spare columns. Only the actual
            // plan bounds output rows; ceil(cell_count / cols) cannot do so.
            // Refuse before allocating the deferred physical-row collection.
            if layout.row_count() > max_rows {
                return None;
            }
            layout.deferred_rows(0..layout.row_count(), seqno)
        };
        if incomplete_prefix {
            if let Some(last) = rows.last_mut() {
                last.set_last_cell_was_wrapped(true, seqno);
            }
        }
        Some(rows)
    }

    fn clear_rewrap_line_cache(&mut self) {
        self.rewrap_line_cache.clear();
        self.rewrap_line_cache_order.clear();
    }

    fn cached_rewrap_line(
        &self,
        key: WrapLineCacheKey,
    ) -> Option<(RewrapScratch, Option<MonospaceLineWrapScorecard>)> {
        if !FT_OSYAF_PERSISTENT_REFLOW_CHUNKS {
            return None;
        }

        self.rewrap_line_cache.get(&key).map(|cached| {
            (
                RewrapScratch::SharedLines(Arc::clone(&cached.lines)),
                cached.scorecard,
            )
        })
    }

    fn insert_rewrap_line_cache(&mut self, key: WrapLineCacheKey, cached: CachedWrappedLine) {
        if let Some(existing) = self.rewrap_line_cache.get_mut(&key) {
            *existing = cached;
            return;
        }

        while self.rewrap_line_cache.len() >= MAX_WRAP_LINE_CACHE_ENTRIES {
            let Some(evicted) = self.rewrap_line_cache_order.pop_front() else {
                break;
            };
            self.rewrap_line_cache.remove(&evicted);
        }

        self.rewrap_line_cache.insert(key, cached);
        self.rewrap_line_cache_order.push_back(key);
    }

    fn wrap_logical_line_source_for_resize<T>(
        logical_line: &T,
        physical_lines: &VecDeque<Line>,
        physical_cols: usize,
        seqno: SequenceNo,
        policy: ResizeWrapPolicy,
        width_prefix_scratch: &mut LineWrapWidthPrefixScratch,
    ) -> (RewrapScratch, Option<MonospaceLineWrapScorecard>)
    where
        T: ReflowLogicalLine,
    {
        let line = logical_line.line(physical_lines);
        if line.len() <= physical_cols {
            return (logical_line.scratch_for_unwrapped(physical_lines), None);
        }

        if let Some(retained) = logical_line.retained_wrap_source() {
            let mut initialized_for_request = false;
            let source = retained.get_or_init(|| {
                #[cfg(test)]
                REFLOW_RETAINED_SOURCE_BUILDS.with(|count| count.set(count.get() + 1));
                let layout = Self::plan_terminal_line_wrap(
                    line.clone(),
                    physical_cols,
                    policy.kp_cost_model,
                    width_prefix_scratch,
                )
                .retain_width_prefix();
                initialized_for_request = true;
                layout
            });
            // Only the caller whose initializer ran knows that this layout
            // already matches its width and cost policy. A concurrent caller
            // that waited for the same source must still plan its own request.
            let replanned;
            let layout = if initialized_for_request {
                source
            } else {
                #[cfg(test)]
                REFLOW_RETAINED_REPLAN_CALLS.with(|count| count.set(count.get() + 1));
                replanned =
                    source.replan(physical_cols, policy.kp_cost_model, width_prefix_scratch);
                &replanned
            };
            let scorecard = policy.scorecard_enabled.then(|| layout.scorecard());
            return (
                RewrapScratch::Lines(layout.deferred_rows(0..layout.row_count(), seqno)),
                scorecard,
            );
        }

        let line = logical_line.clone_line(physical_lines);
        let (lines, scorecard) = Self::wrap_single_logical_line_for_resize(
            line,
            physical_cols,
            seqno,
            policy,
            width_prefix_scratch,
        );
        (RewrapScratch::Lines(lines), scorecard)
    }

    fn wrap_logical_line_for_resize<T>(
        &mut self,
        logical_line: &T,
        physical_cols: usize,
        seqno: SequenceNo,
    ) -> (RewrapScratch, Option<MonospaceLineWrapScorecard>)
    where
        T: ReflowLogicalLine,
    {
        Self::wrap_logical_line_source_for_resize(
            logical_line,
            self.lines.reflow_source(),
            physical_cols,
            seqno,
            self.resize_wrap_policy,
            &mut self.rewrap_width_prefix_scratch,
        )
    }

    fn wrap_logical_line_for_resize_cached<T>(
        &mut self,
        logical_line: &T,
        physical_cols: usize,
        seqno: SequenceNo,
    ) -> (RewrapScratch, Option<MonospaceLineWrapScorecard>)
    where
        T: ReflowLogicalLine,
    {
        let line = logical_line.line(self.lines.reflow_source());
        if line.len() <= physical_cols {
            return self.wrap_logical_line_for_resize(logical_line, physical_cols, seqno);
        }

        let key = WrapLineCacheKey::new(line, physical_cols, self.dpi, self.resize_wrap_policy);
        if let Some(cached) = self.cached_rewrap_line(key) {
            #[cfg(test)]
            {
                self.rewrap_line_cache_hits = self.rewrap_line_cache_hits.saturating_add(1);
            }
            return cached;
        }

        let (wrapped, scorecard) =
            self.wrap_logical_line_for_resize(logical_line, physical_cols, seqno);
        if let RewrapScratch::Lines(lines) = &wrapped {
            self.insert_rewrap_line_cache(
                key,
                CachedWrappedLine {
                    lines: Arc::from(lines.clone()),
                    scorecard,
                },
            );
        }
        (wrapped, scorecard)
    }

    fn compute_layout_signature_for_lines<'a, I>(lines: I) -> u64
    where
        I: IntoIterator<Item = &'a Line>,
    {
        let mut hasher = DefaultHasher::new();
        let mut line_count = 0usize;
        for (idx, line) in lines.into_iter().enumerate() {
            line_count = idx + 1;
            Self::hash_layout_line(&mut hasher, line);
        }
        line_count.hash(&mut hasher);
        // ubs:ignore[rust.security.non-crypto-random] — This process-local layout cache fingerprint is neither a credential nor a cryptographic identity.
        hasher.finish()
    }

    fn hash_layout_line(hasher: &mut DefaultHasher, line: &Line) {
        #[cfg(test)]
        REFLOW_LAYOUT_LINE_HASHES.with(|count| count.set(count.get() + 1));
        line.len().hash(hasher);
        line.last_cell_was_wrapped().hash(hasher);
        if reuse_unlinked_scan_state_for_reflow()
            && !line.has_hyperlink()
            && line.implicit_hyperlinks_are_scanned()
        {
            // A no-match scan changes no cell or layout attribute. Normalize
            // only that derived bit. Linked lines keep their exact hash, and
            // cached materialization below clears the no-match scan state so
            // a changed rule epoch can never inherit an old "already scanned".
            let mut unscanned = line.clone();
            unscanned.invalidate_implicit_hyperlinks(line.current_seqno());
            unscanned.compute_shape_hash().hash(hasher);
        } else {
            line.compute_shape_hash().hash(hasher);
        }
    }

    fn compute_layout_signature(&self) -> u64 {
        #[cfg(test)]
        REFLOW_FULL_LAYOUT_SIGNATURE_SCANS.with(|count| count.set(count.get() + 1));
        Self::compute_layout_signature_for_lines(self.lines.iter())
    }

    fn logical_line_physical_ranges(lines: &VecDeque<Line>) -> Vec<Range<usize>> {
        if lines.is_empty() {
            return Vec::new();
        }

        let mut ranges = Vec::new();
        let mut start = 0usize;
        for (idx, line) in lines.iter().enumerate() {
            if !line.last_cell_was_wrapped() {
                ranges.push(start..idx + 1);
                start = idx + 1;
            }
        }

        if start < lines.len() {
            ranges.push(start..lines.len());
        }

        ranges
    }

    fn append_batches_for_indices(
        indices: &[usize],
        priority: ReflowBatchPriority,
        batches: &mut Vec<ReflowBatchPlan>,
    ) {
        if indices.is_empty() {
            return;
        }

        let mut run_start = indices[0];
        let mut run_end = run_start + 1;
        for &idx in indices.iter().skip(1) {
            if idx == run_end {
                run_end += 1;
                continue;
            }

            let mut chunk_start = run_start;
            while chunk_start < run_end {
                let chunk_end = (chunk_start + MAX_REFLOW_BATCH_LOGICAL_LINES).min(run_end);
                batches.push(ReflowBatchPlan {
                    logical_range: chunk_start..chunk_end,
                    priority,
                });
                chunk_start = chunk_end;
            }

            run_start = idx;
            run_end = idx + 1;
        }

        let mut chunk_start = run_start;
        while chunk_start < run_end {
            let chunk_end = (chunk_start + MAX_REFLOW_BATCH_LOGICAL_LINES).min(run_end);
            batches.push(ReflowBatchPlan {
                logical_range: chunk_start..chunk_end,
                priority,
            });
            chunk_start = chunk_end;
        }
    }

    fn build_viewport_reflow_plan_from_ranges(
        logical_ranges: &[Range<usize>],
        visible_phys_range: Range<usize>,
        total_phys_rows: usize,
    ) -> ViewportReflowPlan {
        if logical_ranges.is_empty() {
            return ViewportReflowPlan::default();
        }

        let overscan_rows = visible_phys_range
            .len()
            .saturating_mul(REFLOW_OVERSCAN_ROW_MULTIPLIER)
            .min(REFLOW_OVERSCAN_ROW_CAP)
            .max(1);
        let overscan_start = visible_phys_range.start.saturating_sub(overscan_rows);
        let overscan_end = (visible_phys_range.end + overscan_rows).min(total_phys_rows);
        let overscan_range = overscan_start..overscan_end;

        let mut viewport = Vec::new();
        let mut near = Vec::new();
        let mut cold = Vec::new();

        for (logical_idx, phys_range) in logical_ranges.iter().enumerate() {
            if ranges_intersect(phys_range, &visible_phys_range) {
                viewport.push(logical_idx);
            } else if ranges_intersect(phys_range, &overscan_range) {
                near.push(logical_idx);
            } else {
                cold.push(logical_idx);
            }
        }

        let mut batches = Vec::new();
        Self::append_batches_for_indices(&viewport, ReflowBatchPriority::Viewport, &mut batches);
        Self::append_batches_for_indices(&near, ReflowBatchPriority::NearViewport, &mut batches);
        Self::append_batches_for_indices(&cold, ReflowBatchPriority::ColdScrollback, &mut batches);
        ViewportReflowPlan { batches }
    }

    fn build_viewport_reflow_plan_for_current_snapshot(
        &self,
        logical_count: usize,
    ) -> ViewportReflowPlan {
        if logical_count == 0 {
            return ViewportReflowPlan::default();
        }

        let logical_ranges = Self::logical_line_physical_ranges(self.lines.reflow_source());
        self.build_viewport_reflow_plan_for_logical_ranges(&logical_ranges, logical_count)
    }

    fn build_viewport_reflow_plan_for_logical_ranges(
        &self,
        logical_ranges: &[Range<usize>],
        logical_count: usize,
    ) -> ViewportReflowPlan {
        if logical_count == 0 {
            return ViewportReflowPlan::default();
        }

        if logical_ranges.len() != logical_count {
            return ViewportReflowPlan::full_scan(logical_count);
        }

        let visible_start = self.lines.len().saturating_sub(self.physical_rows);
        let visible_range = visible_start..self.lines.len();
        Self::build_viewport_reflow_plan_from_ranges(
            &logical_ranges,
            visible_range,
            self.lines.len(),
        )
    }

    fn logical_cursor_from_physical(
        &self,
        cursor_x: usize,
        cursor_y: PhysRowIndex,
    ) -> Option<(usize, usize)> {
        #[cfg(test)]
        REFLOW_CURSOR_PREFIX_SCANS.with(|count| count.set(count.get() + 1));
        let mut logical_idx = 0usize;
        let mut prefix_len = 0usize;

        for (phys_idx, line) in self.lines.iter().enumerate() {
            if phys_idx == cursor_y {
                return Some((logical_idx, cursor_x.checked_add(prefix_len)?));
            }

            if line.last_cell_was_wrapped() {
                prefix_len = prefix_len.checked_add(line.len())?;
            } else {
                logical_idx = logical_idx.checked_add(1)?;
                prefix_len = 0;
            }
        }

        None
    }

    fn record_cursor_consistency_telemetry(
        &mut self,
        seqno: SequenceNo,
        cursor_x: usize,
        cursor_y: PhysRowIndex,
    ) {
        let (passed, reason) = if cursor_y >= self.lines.len() {
            (false, "cursor_phys_out_of_bounds")
        } else {
            // Every in-range physical row belongs to exactly one logical
            // range, including the final unterminated soft-wrapped range.
            // Computing the entire prefix merely to test existence cannot
            // detect another failure beyond the bounds check above.
            let stable_row = self.phys_to_stable_row_index(cursor_y);
            if self.stable_row_to_phys(stable_row) != Some(cursor_y) {
                (false, "stable_row_roundtrip_mismatch")
            } else {
                (true, "ok")
            }
        };

        self.cursor_consistency_telemetry.record(passed);
        debug!(
            "cursor_consistency seqno={:?} status={} reason={} cursor_x={} cursor_y={} checks_total={} checks_passed={} checks_failed={}",
            seqno,
            if passed { "pass" } else { "fail" },
            reason,
            cursor_x,
            cursor_y,
            self.cursor_consistency_telemetry.total_checks(),
            self.cursor_consistency_telemetry.checks_passed,
            self.cursor_consistency_telemetry.checks_failed
        );
    }

    #[cfg(test)]
    fn rebuild_logical_lines_from_physical(&self, seqno: SequenceNo) -> Vec<LogicalLineForResize> {
        self.rebuild_logical_lines_from_physical_inner(seqno, None)
            .logical_lines
    }

    fn rebuild_logical_lines_from_physical_with_ranges(
        &self,
        seqno: SequenceNo,
    ) -> (Vec<LogicalLineForResize>, Vec<Range<usize>>) {
        let rebuild = self.rebuild_logical_lines_from_physical_inner(seqno, None);
        (rebuild.logical_lines, rebuild.physical_ranges)
    }

    fn rebuild_logical_lines_from_physical_with_signature_and_ranges(
        &self,
        seqno: SequenceNo,
    ) -> (Vec<LogicalLineForResize>, u64, Vec<Range<usize>>) {
        #[cfg(test)]
        REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(count.get() + 1));
        let mut hasher = DefaultHasher::new();
        let rebuild = self.rebuild_logical_lines_from_physical_inner(seqno, Some(&mut hasher));
        self.lines.len().hash(&mut hasher);
        // ubs:ignore[rust.security.non-crypto-random] — This tuple carries a process-local layout cache fingerprint, not a security token.
        (
            rebuild.logical_lines,
            hasher.finish(),
            rebuild.physical_ranges,
        )
    }

    fn rebuild_logical_lines_from_physical_inner(
        &self,
        seqno: SequenceNo,
        mut signature_hasher: Option<&mut DefaultHasher>,
    ) -> LogicalLineRebuild {
        let mut logical_lines: Vec<LogicalLineForResize> = Vec::with_capacity(self.lines.len());
        let mut physical_ranges: Vec<Range<usize>> = Vec::with_capacity(self.lines.len());
        let mut joined_until = 0usize;

        for (idx, physical_line) in self.lines.iter().enumerate() {
            if let Some(hasher) = signature_hasher.as_deref_mut() {
                Self::hash_layout_line(hasher, physical_line);
            }

            if idx < joined_until {
                continue;
            }

            if physical_line.last_cell_was_wrapped() {
                let end = self
                    .lines
                    .range(idx..)
                    .position(|line| !line.last_cell_was_wrapped())
                    .map_or(self.lines.len(), |offset| idx + offset + 1);
                let logical =
                    Line::try_join_deferred_logical_rows(self.lines.range(idx..end), seqno)
                        .map(LogicalLineForResize::Owned)
                        .unwrap_or_else(|| LogicalLineForResize::PhysicalRange {
                            range: idx..end,
                            seqno,
                            logical: std::sync::OnceLock::new(),
                        });
                // Only discover ranges here. Expensive first-use token
                // construction runs when the existing viewport-prioritized
                // wrap workers first access a range, under their admission
                // and cancellation batch bounds. Cache publication reuses it.
                logical_lines.push(logical);
                physical_ranges.push(idx..end);
                joined_until = end;
                continue;
            }

            logical_lines.push(LogicalLineForResize::PhysicalLine(idx));
            physical_ranges.push(idx..idx + 1);
        }

        LogicalLineRebuild {
            logical_lines,
            physical_ranges,
        }
    }

    fn prepare_rewrap_scratch_slots(&mut self, logical_count: usize) {
        if self.rewrap_scratch_slots.len() < logical_count {
            self.rewrap_scratch_slots
                .resize_with(logical_count, || None);
        }
        for slot in self.rewrap_scratch_slots.iter_mut().take(logical_count) {
            *slot = None;
        }
    }

    fn clone_wrapped_from_scratch(&self, logical_count: usize) -> Vec<Arc<[Line]>> {
        let mut wrapped = Vec::with_capacity(logical_count);
        for slot in self.rewrap_scratch_slots.iter().take(logical_count) {
            wrapped.push(
                slot.as_ref()
                    .expect("missing wrapped line result after planner")
                    .shared_chunk(self.lines.reflow_source()),
            );
        }
        wrapped
    }

    fn rebuild_rewrap_row_prefix_scratch_from_slots(&mut self, logical_count: usize) {
        #[cfg(test)]
        REFLOW_ROW_PREFIX_BUILDS.with(|count| count.set(count.get() + 1));
        self.rewrap_row_prefix_scratch.clear();
        self.rewrap_row_prefix_scratch
            .reserve(logical_count.saturating_add(1));
        self.rewrap_row_prefix_scratch.push(0);

        let mut total_rows = 0usize;
        for slot in self.rewrap_scratch_slots.iter().take(logical_count) {
            total_rows = total_rows.saturating_add(
                slot.as_ref()
                    .expect("missing wrapped line result after planner")
                    .row_count(),
            );
            self.rewrap_row_prefix_scratch.push(total_rows);
        }
    }

    // Preparation can omit its first source hash because exact source rows
    // authorize publication. Subsequent text-only lookup uses an exact COW
    // target witness; images and unpublished direct sources retain hashing.
    fn logical_wraps_for_resize(
        &mut self,
        physical_cols: usize,
        seqno: SequenceNo,
        retain_source_signature: bool,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Option<(WrappedResizeLines, usize, bool, bool, usize)> {
        if is_cancelled() {
            return None;
        }
        let wrap_key = WrapCacheKey {
            physical_cols,
            dpi: self.dpi,
        };
        let mut logical_cache_hit = false;
        let mut wrap_cache_hit = false;
        let mut cache = self.rewrap_cache.take();
        let published_target_matches = cache
            .as_ref()
            .is_some_and(|entry| entry.matches_published_target(self.lines.reflow_source()));
        let source_signature = if !published_target_matches
            && cache
                .as_ref()
                .is_some_and(|entry| entry.source_signature.is_some())
        {
            #[cfg(test)]
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(count.get() + 1));
            Some(self.compute_layout_signature())
        } else {
            None
        };

        if let Some(entry) = cache.as_mut() {
            if published_target_matches
                || source_signature
                    // ubs:ignore[rust.security.constant-time-compare] — These are public layout cache fingerprints, not secret authentication material.
                    .is_some_and(|signature| entry.source_signature == Some(signature))
            {
                let entry = Arc::make_mut(entry);
                logical_cache_hit = true;
                let logical_count = entry.logical_lines.len();
                if let Some(mut wrapped) = entry.get_wrapped(wrap_key) {
                    wrap_cache_hit = true;
                    // Quality evidence belongs to this target layout, just as
                    // its cells do. A different cached width has different totals.
                    self.last_resize_wrap_scorecard = wrapped.scorecard.take();
                    self.last_resize_wrap_gate_payload = wrapped.gate_payload.take();
                    let cache_entries = entry.wrapped_by_key.len();
                    self.rewrap_cache = cache;
                    return Some((
                        WrappedResizeLines::Cached(wrapped),
                        logical_count,
                        logical_cache_hit,
                        wrap_cache_hit,
                        cache_entries,
                    ));
                }

                if !self.wrap_logical_lines_for_resize(
                    &entry.logical_lines,
                    physical_cols,
                    seqno,
                    Some(&self.build_viewport_reflow_plan_for_current_snapshot(logical_count)),
                    is_cancelled,
                ) {
                    return None;
                }
                entry.insert_wrapped(
                    wrap_key,
                    self.clone_wrapped_from_scratch(logical_count),
                    self.last_resize_wrap_scorecard.clone(),
                    self.last_resize_wrap_gate_payload.clone(),
                );
                let cache_entries = entry.wrapped_by_key.len();
                self.rewrap_cache = cache;
                return Some((
                    WrappedResizeLines::Scratch { logical_count },
                    logical_count,
                    logical_cache_hit,
                    wrap_cache_hit,
                    cache_entries,
                ));
            }
        }

        let (logical_lines, source_signature, logical_ranges) =
            if source_signature.is_some() || !retain_source_signature {
                let (logical_lines, logical_ranges) =
                    self.rebuild_logical_lines_from_physical_with_ranges(seqno);
                (logical_lines, source_signature, logical_ranges)
            } else {
                let (logical_lines, source_signature, logical_ranges) =
                    self.rebuild_logical_lines_from_physical_with_signature_and_ranges(seqno);
                (logical_lines, Some(source_signature), logical_ranges)
            };
        let logical_count = logical_lines.len();
        let reflow_plan =
            self.build_viewport_reflow_plan_for_logical_ranges(&logical_ranges, logical_count);
        if !self.wrap_logical_lines_for_resize(
            &logical_lines,
            physical_cols,
            seqno,
            Some(&reflow_plan),
            is_cancelled,
        ) {
            return None;
        }
        let cache_logical_lines = logical_lines
            .iter()
            .map(|line| line.clone_line(self.lines.reflow_source()))
            .collect();
        let mut new_cache = LogicalLineWrapCache::new(source_signature, cache_logical_lines);
        new_cache.insert_wrapped(
            wrap_key,
            self.clone_wrapped_from_scratch(logical_count),
            self.last_resize_wrap_scorecard.clone(),
            self.last_resize_wrap_gate_payload.clone(),
        );
        let cache_entries = new_cache.wrapped_by_key.len();
        self.rewrap_cache = Some(Arc::new(new_cache));
        Some((
            WrappedResizeLines::Scratch { logical_count },
            logical_count,
            logical_cache_hit,
            wrap_cache_hit,
            cache_entries,
        ))
    }

    fn needs_rewrap_for_width_change(&self, physical_cols: usize) -> bool {
        if physical_cols == self.physical_cols {
            return false;
        }

        if physical_cols > self.physical_cols {
            // Growing wider only needs reflow when we have soft-wrapped
            // logical lines to merge.
            self.lines.iter().any(Line::last_cell_was_wrapped)
        } else {
            // Shrinking may require adding wraps to long lines, and we
            // still need to preserve existing wrapped logical lines.
            self.lines
                .iter()
                .any(|line| line.last_cell_was_wrapped() || line.len() > physical_cols)
        }
    }

    fn wrap_logical_lines_for_resize<T>(
        &mut self,
        logical_lines: &[T],
        physical_cols: usize,
        seqno: SequenceNo,
        reflow_plan: Option<&ViewportReflowPlan>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> bool
    where
        T: ReflowLogicalLine + Sync,
    {
        let compute_pool = (logical_lines.len() >= 256)
            .then(reflow_compute_pool)
            .flatten();
        self.wrap_logical_lines_with_compute_pool(
            logical_lines,
            physical_cols,
            seqno,
            reflow_plan,
            is_cancelled,
            compute_pool,
        )
    }

    fn wrap_logical_lines_with_compute_pool<T>(
        &mut self,
        logical_lines: &[T],
        physical_cols: usize,
        seqno: SequenceNo,
        reflow_plan: Option<&ViewportReflowPlan>,
        is_cancelled: &dyn Fn() -> bool,
        compute_pool: Option<&ReflowComputePool>,
    ) -> bool
    where
        T: ReflowLogicalLine + Sync,
    {
        let logical_count = logical_lines.len();
        if logical_count == 0 {
            return true;
        }

        let wrap_policy = self.resize_wrap_policy;
        let mut wrap_scorecard = wrap_policy
            .scorecard_enabled
            .then(ResizeWrapScorecard::default);
        self.prepare_rewrap_scratch_slots(logical_count);
        let fallback_plan;
        let plan = match reflow_plan {
            Some(plan) if plan.covers_each_logical_line_once(logical_count) => plan,
            _ => {
                fallback_plan = ViewportReflowPlan::full_scan(logical_count);
                &fallback_plan
            }
        };
        let cold_backlog_depth = plan
            .batches
            .iter()
            .filter(|batch| batch.priority == ReflowBatchPriority::ColdScrollback)
            .map(|batch| {
                batch
                    .logical_range
                    .end
                    .saturating_sub(batch.logical_range.start)
            })
            .sum::<usize>();
        self.cold_scrollback_worker
            .begin_intent(seqno, cold_backlog_depth);
        let cold_started = Instant::now();
        let viewport_reflow_started = Instant::now();
        let mut viewport_ready_recorded = false;
        let mut cold_lines_completed = 0usize;
        let mut cold_batches_completed = 0usize;

        // Do not initialize the pool for small screens. A retained admission
        // guard prevents concurrent panes from flooding its queue; each batch
        // below joins before the next cancellation checkpoint.
        let admission = compute_pool.and_then(|pool| pool.admission.try_lock().ok());
        let compute_pool = compute_pool.filter(|_| admission.is_some());
        let worker_count = compute_pool.map_or(1, |pool| pool.pool.current_num_threads());

        for (batch_idx, batch) in plan.batches.iter().enumerate() {
            if is_cancelled() {
                return false;
            }
            let batch_len = batch
                .logical_range
                .end
                .saturating_sub(batch.logical_range.start);
            if batch_len == 0 {
                continue;
            }

            if batch.priority == ReflowBatchPriority::ColdScrollback && !viewport_ready_recorded {
                self.last_viewport_first_reflow_us =
                    duration_micros_u64(viewport_reflow_started.elapsed());
                viewport_ready_recorded = true;
            }

            debug!(
                "reflow planner batch={} logical={}..{} priority={} rationale={}",
                batch_idx,
                batch.logical_range.start,
                batch.logical_range.end,
                batch.priority.as_str(),
                batch.priority.rationale()
            );

            let batch_workers = worker_count.min(batch_len / 8).max(1);
            if batch_workers <= 1 {
                for idx in batch.logical_range.clone() {
                    let logical_line = &logical_lines[idx];
                    let (wrapped, line_scorecard) = self.wrap_logical_line_for_resize_cached(
                        logical_line,
                        physical_cols,
                        seqno,
                    );
                    if let (Some(scorecard), Some(line_scorecard)) =
                        (wrap_scorecard.as_mut(), line_scorecard)
                    {
                        scorecard.record_line(line_scorecard);
                    }
                    self.rewrap_scratch_slots[idx] = Some(wrapped);
                }
                if batch.priority == ReflowBatchPriority::ColdScrollback {
                    self.cold_scrollback_worker
                        .complete_cold_batch(seqno, batch_len);
                    cold_lines_completed = cold_lines_completed.saturating_add(batch_len);
                    cold_batches_completed = cold_batches_completed.saturating_add(1);
                }
                continue;
            }

            let chunk_size = batch_len.div_ceil(batch_workers).max(1);
            let mut pending_line_cache_inserts = Vec::new();
            #[cfg(test)]
            let mut pending_line_cache_hits = 0usize;
            let mut results: Vec<_> = (0..batch_workers).map(|_| None).collect();
            compute_pool
                .expect("parallel reflow requires admission")
                .pool
                .in_place_scope(|scope| {
                    for (worker_idx, result) in results.iter_mut().enumerate() {
                        let start = batch.logical_range.start + worker_idx * chunk_size;
                        if start >= batch.logical_range.end {
                            break;
                        }
                        let end = (start + chunk_size).min(batch.logical_range.end);
                        let logical_slice = &logical_lines[start..end];
                        let physical_lines = self.lines.reflow_source();
                        let line_cache = &self.rewrap_line_cache;
                        let dpi = self.dpi;
                        scope.spawn(move |_| {
                            let mut wrapped = Vec::with_capacity(end - start);
                            let mut width_prefix_scratch = LineWrapWidthPrefixScratch::default();
                            for (offset, line) in logical_slice.iter().enumerate() {
                                let idx = start + offset;
                                let cache_key = {
                                    let source_line = line.line(physical_lines);
                                    (source_line.len() > physical_cols).then(|| {
                                        WrapLineCacheKey::new(
                                            source_line,
                                            physical_cols,
                                            dpi,
                                            wrap_policy,
                                        )
                                    })
                                };
                                if let Some(key) = cache_key {
                                    if let Some(cached) = line_cache.get(&key) {
                                        wrapped.push((
                                            idx,
                                            RewrapScratch::SharedLines(Arc::clone(&cached.lines)),
                                            cached.scorecard,
                                            None,
                                            true,
                                        ));
                                        continue;
                                    }
                                }

                                let (wrapped_lines, line_scorecard) =
                                    Self::wrap_logical_line_source_for_resize(
                                        line,
                                        physical_lines,
                                        physical_cols,
                                        seqno,
                                        wrap_policy,
                                        &mut width_prefix_scratch,
                                    );
                                let cache_insert = match (cache_key, &wrapped_lines) {
                                    (Some(key), RewrapScratch::Lines(lines)) => Some((
                                        key,
                                        CachedWrappedLine {
                                            lines: Arc::from(lines.clone()),
                                            scorecard: line_scorecard,
                                        },
                                    )),
                                    _ => None,
                                };
                                wrapped.push((
                                    idx,
                                    wrapped_lines,
                                    line_scorecard,
                                    cache_insert,
                                    false,
                                ));
                            }
                            *result = Some(wrapped);
                        });
                    }
                });
            for result in results {
                for (idx, lines, line_scorecard, cache_insert, cache_hit) in
                    result.expect("joined reflow chunk must have a result")
                {
                    pending_line_cache_inserts.extend(cache_insert);
                    #[cfg(not(test))]
                    let _ = cache_hit;
                    #[cfg(test)]
                    if cache_hit {
                        pending_line_cache_hits = pending_line_cache_hits.saturating_add(1);
                    }
                    if let (Some(scorecard), Some(line_scorecard)) =
                        (wrap_scorecard.as_mut(), line_scorecard)
                    {
                        scorecard.record_line(line_scorecard);
                    }
                    self.rewrap_scratch_slots[idx] = Some(lines);
                }
            }
            for (key, cached) in pending_line_cache_inserts {
                self.insert_rewrap_line_cache(key, cached);
            }
            #[cfg(test)]
            {
                self.rewrap_line_cache_hits = self
                    .rewrap_line_cache_hits
                    .saturating_add(pending_line_cache_hits);
            }

            if batch.priority == ReflowBatchPriority::ColdScrollback {
                self.cold_scrollback_worker
                    .complete_cold_batch(seqno, batch_len);
                cold_lines_completed = cold_lines_completed.saturating_add(batch_len);
                cold_batches_completed = cold_batches_completed.saturating_add(1);
            }
        }

        if !viewport_ready_recorded {
            self.last_viewport_first_reflow_us =
                duration_micros_u64(viewport_reflow_started.elapsed());
        }

        self.cold_scrollback_worker.finish_intent(
            seqno,
            cold_started.elapsed(),
            cold_lines_completed,
        );
        debug!(
            "cold_scrollback_worker intent={:?} backlog_depth={} peak_backlog_depth={} completed_batches={} completed_lines={} throughput_lines_per_sec={} cancellation_count={}",
            seqno,
            cold_backlog_depth,
            self.cold_scrollback_worker.peak_backlog_depth(),
            cold_batches_completed,
            cold_lines_completed,
            self.cold_scrollback_worker
                .completion_throughput_lines_per_sec(),
            self.cold_scrollback_worker.cancellation_count()
        );

        for idx in 0..logical_count {
            if self.rewrap_scratch_slots[idx].is_some() {
                continue;
            }
            let (wrapped, line_scorecard) =
                self.wrap_logical_line_for_resize_cached(&logical_lines[idx], physical_cols, seqno);
            if let (Some(scorecard), Some(line_scorecard)) =
                (wrap_scorecard.as_mut(), line_scorecard)
            {
                scorecard.record_line(line_scorecard);
            }
            self.rewrap_scratch_slots[idx] = Some(wrapped);
        }

        if let Some(scorecard) = wrap_scorecard {
            let gate_status = scorecard.gate_status(wrap_policy.readability_gate);
            let payload = scorecard.to_machine_payload(wrap_policy.readability_gate);
            match gate_status {
                ResizeWrapGateStatus::Fail(_) => {
                    warn!("resize_wrap_scorecard_gate {}", payload);
                }
                _ => {
                    debug!("resize_wrap_scorecard_gate {}", payload);
                }
            }
            self.last_resize_wrap_scorecard = Some(scorecard);
            self.last_resize_wrap_gate_payload = Some(payload);
        } else {
            self.last_resize_wrap_scorecard = None;
            self.last_resize_wrap_gate_payload = None;
        }
        true
    }

    fn rewrap_lines(
        &mut self,
        physical_size: (usize, usize),
        cursor: (usize, PhysRowIndex),
        seqno: SequenceNo,
        verified: Option<VerifiedPreparedResize>,
        selection_anchors: &mut SelectionAnchorRegistry,
        saved_cursor: &mut Option<(usize, PhysRowIndex)>,
    ) -> (usize, PhysRowIndex) {
        let (physical_cols, physical_rows) = physical_size;
        let (cursor_x, cursor_y) = cursor;
        self.invalidate_layout_witnesses();
        let started = Instant::now();
        let old_cols = self.physical_cols;
        let original_len = self.lines.len();
        // Profiling-only stage attribution. Enable with
        // RUST_LOG=frankenterm_term::screen::reflow_profile=debug.
        // No extra clock reads are performed when this target is disabled.
        let profile_start =
            log::log_enabled!(target: "frankenterm_term::screen::reflow_profile", log::Level::Debug)
                .then(Instant::now);
        let logical_cursor = verified.as_ref().map_or_else(
            || self.logical_cursor_from_physical(cursor_x, cursor_y),
            |prepared| prepared.logical_cursor,
        );
        let logical_saved_cursor =
            saved_cursor.and_then(|(x, y)| self.logical_cursor_from_physical(x, y));
        // These are the live points at commit, never the worker snapshot's
        // points. Mapping reads only row lengths/wrap flags, not cell payloads.
        let logical_anchors: Vec<_> = selection_anchors
            .0
            .iter()
            .map(|entry| {
                let normalized_start = entry.normalized_start;
                std::array::from_fn::<_, 3, _>(|index| {
                    let point = entry.points[index];
                    point.and_then(|point| {
                        let row = self.stable_row_to_phys(point.row)?;
                        let (group, column) =
                            self.logical_cursor_from_physical(point.column.unwrap_or(0), row)?;
                        // BeforeZero starts include column zero; BeforeZero
                        // ends exclude it. Preserve that role through reversal.
                        let before = point.column.is_none() && normalized_start != Some(index);
                        Some((group, column, before))
                    })
                })
            })
            .collect();
        let cursor_elapsed = profile_start.map(|start| start.elapsed());
        let (wrapped, logical_count, logical_cache_hit, wrap_cache_hit, cache_entries) =
            if let Some(mut verified) = verified {
                // Exact source, cursor and policy validation already happened
                // under this same terminal lock, before trailing-blank pruning.
                // Reusing that target must retain its quality/scan semantics,
                // but does not need another full source-shape hash.
                self.last_resize_wrap_scorecard = verified.wrapped.scorecard.take();
                self.last_resize_wrap_gate_payload = verified.wrapped.gate_payload.take();
                (
                    WrappedResizeLines::Cached(verified.wrapped),
                    verified.logical_count,
                    true,
                    true,
                    verified.cache_entries,
                )
            } else {
                self.logical_wraps_for_resize(physical_cols, seqno, true, &|| false)
                    .expect("synchronous reflow cannot be cancelled")
            };
        let wraps_elapsed = profile_start.map(|start| start.elapsed());
        let cached_row_prefix = match &wrapped {
            WrappedResizeLines::Cached(wrapped) => Some(Arc::clone(wrapped.row_prefix())),
            WrappedResizeLines::Scratch { logical_count } => {
                self.rebuild_rewrap_row_prefix_scratch_from_slots(*logical_count);
                None
            }
        };
        let row_prefix = cached_row_prefix
            .as_deref()
            .unwrap_or(&self.rewrap_row_prefix_scratch);
        let mut adjusted_cursor = (cursor_x, cursor_y);
        let wrapped_count = row_prefix.last().copied().unwrap_or(0);
        let prefix_elapsed = profile_start.map(|start| start.elapsed());

        let required_capacity = wrapped_count.max(physical_rows);
        let mut pruned_rows = 0usize;
        self.lines = Rows::Legacy(match wrapped {
            WrappedResizeLines::Cached(wrapped) => {
                let mut rewrapped = std::mem::take(self.lines.legacy_mut());
                rewrapped.clear();
                // reserve is relative to len (now zero), not existing capacity.
                rewrapped.reserve(required_capacity);
                #[cfg(test)]
                REFLOW_CACHED_RESERVED_CAPACITY.with(|capacity| capacity.set(rewrapped.capacity()));
                for chunk in wrapped.lines.iter() {
                    for line in chunk.iter() {
                        let mut line = line.clone();
                        line.update_last_change_seqno(seqno);
                        rewrapped.push_back(line);
                    }
                }
                rewrapped
            }
            WrappedResizeLines::Scratch { logical_count } => {
                let source_lines = std::mem::take(self.lines.legacy_mut());
                let source_capacity = source_lines.capacity();
                let mut source_iter = source_lines.into_iter().enumerate();
                let mut next_source = source_iter.next();
                let mut rewrapped = VecDeque::with_capacity(required_capacity.max(source_capacity));

                for slot in self.rewrap_scratch_slots.iter_mut().take(logical_count) {
                    let scratch = slot
                        .take()
                        .expect("missing wrapped line result after planner");
                    match scratch {
                        RewrapScratch::PhysicalLine(target_idx) => {
                            let mut moved_line = None;
                            while let Some((phys_idx, mut line)) = next_source.take() {
                                next_source = source_iter.next();
                                if phys_idx == target_idx {
                                    line.update_last_change_seqno(seqno);
                                    moved_line = Some(line);
                                    break;
                                }
                            }
                            rewrapped.push_back(
                                moved_line.expect("missing borrowed physical line during rewrap"),
                            );
                        }
                        RewrapScratch::Lines(lines) => {
                            for mut line in lines {
                                line.update_last_change_seqno(seqno);
                                rewrapped.push_back(line);
                            }
                        }
                        RewrapScratch::SharedLines(chunk) => {
                            for line in chunk.iter() {
                                let mut line = line.clone();
                                line.update_last_change_seqno(seqno);
                                rewrapped.push_back(line);
                            }
                        }
                    }
                }
                rewrapped
            }
        });
        let materialize_elapsed = profile_start.map(|start| start.elapsed());

        if logical_cache_hit && reuse_unlinked_scan_state_for_reflow() {
            for line in &mut self.lines {
                if !line.has_hyperlink() {
                    line.invalidate_implicit_hyperlinks(seqno);
                }
            }
        }

        // Map through the actual chosen rows, not logical_x / window_width.
        // Wide graphemes and bounded wrap plans can leave a row underfull;
        // division then shifts the cursor onto another grapheme or a spacer.
        // A trailing virtual column remains on the last row of its record.
        if let Some((logical_idx, mut remaining)) = logical_cursor {
            if let (Some(&start), Some(&end)) =
                (row_prefix.get(logical_idx), row_prefix.get(logical_idx + 1))
            {
                for row in start..end {
                    let row_len = self.lines[row].len();
                    if remaining < row_len || row + 1 == end {
                        adjusted_cursor = (remaining, row);
                        break;
                    }
                    remaining -= row_len;
                }
            }
        }

        if let Some((logical_idx, mut remaining)) = logical_saved_cursor {
            if let (Some(&start), Some(&end)) =
                (row_prefix.get(logical_idx), row_prefix.get(logical_idx + 1))
            {
                for row in start..end {
                    let row_len = self.lines[row].len();
                    if remaining < row_len || row + 1 == end {
                        *saved_cursor = Some((remaining, row));
                        break;
                    }
                    remaining -= row_len;
                }
            }
        }

        let mut anchor_index = 0;
        selection_anchors.0.retain_mut(|entry| {
            let logical = &logical_anchors[anchor_index];
            anchor_index += 1;
            for (point, logical) in entry.points.iter_mut().zip(logical) {
                if point.is_none() {
                    continue;
                }
                let Some((group, mut remaining, before)) = *logical else {
                    return false;
                };
                let (Some(&start), Some(&end)) = (row_prefix.get(group), row_prefix.get(group + 1))
                else {
                    return false;
                };
                let mut mapped = None;
                for row in start..end {
                    let len = self.lines[row].len();
                    if remaining < len || row + 1 == end {
                        mapped = Some(SelectionAnchorCoordinate {
                            row: self.phys_to_stable_row_index(row),
                            column: if before {
                                remaining.checked_sub(1)
                            } else {
                                Some(remaining)
                            },
                        });
                        break;
                    }
                    remaining -= len;
                }
                let Some(mapped) = mapped else {
                    return false;
                };
                *point = Some(mapped);
            }
            true
        });

        // Prune unused trailing blanks before allowing scrollback to grow,
        // but retain the cursor's row even when it is an empty hard newline.
        // Removing that row would leave the cursor outside the retained lines.
        let capacity = physical_rows + self.hot_scrollback_size();
        while self.lines.len() > capacity
            && self.lines.len().saturating_sub(1) > adjusted_cursor.1
            && saved_cursor.is_none_or(|(_, row)| self.lines.len().saturating_sub(1) > row)
            && self.lines.back().map(Line::is_whitespace).unwrap_or(false)
        {
            self.lines.pop_back();
            pruned_rows += 1;
        }

        let cursor_map_elapsed = profile_start.map(|start| start.elapsed());
        if pruned_rows > 0 {
            self.rewrap_cache = None;
        } else {
            let key = WrapCacheKey {
                physical_cols,
                dpi: self.dpi,
            };
            let published_target = self
                .rewrap_cache
                .as_ref()
                .and_then(|cache| cache.wrapped_by_key.get(&key))
                .filter(|wrapped| !wrapped.has_images)
                .map(|wrapped| Arc::clone(&wrapped.lines));
            // Text rows retain the exact immutable chunks used for this
            // publication. The next lookup compares every ordered row against
            // them, ignoring only seqno and the existing no-match scan bit.
            // Mutable image payloads require a fresh complete content hash.
            let source_signature = published_target
                .is_none()
                .then(|| self.compute_layout_signature());
            if let Some(cache) = self.rewrap_cache.as_mut() {
                let cache = Arc::make_mut(cache);
                cache.source_signature = source_signature;
                cache.published_target = published_target;
            }
        }

        let signature_elapsed = profile_start.map(|start| start.elapsed());
        let final_cache_entries = self
            .rewrap_cache
            .as_ref()
            .map(|cache| cache.wrapped_by_key.len())
            .unwrap_or(0);

        debug!(
            "rewrap_lines cols={}→{} physical_lines={} logical_lines={} rewrapped_lines={} cache.logical={} cache.wrap={} cache.entries={} scratch.slot_capacity={} scratch.prefix_capacity={} pruned_rows={} elapsed_ms={}",
            old_cols,
            physical_cols,
            original_len,
            logical_count,
            wrapped_count,
            logical_cache_hit,
            wrap_cache_hit,
            final_cache_entries.max(cache_entries),
            self.rewrap_scratch_slots.capacity(),
            self.rewrap_row_prefix_scratch.capacity(),
            pruned_rows,
            started.elapsed().as_millis()
        );
        self.record_cursor_consistency_telemetry(seqno, adjusted_cursor.0, adjusted_cursor.1);
        if let (
            Some(start),
            Some(cursor),
            Some(wraps),
            Some(prefix),
            Some(materialize),
            Some(cursor_map),
            Some(signature),
        ) = (
            profile_start,
            cursor_elapsed,
            wraps_elapsed,
            prefix_elapsed,
            materialize_elapsed,
            cursor_map_elapsed,
            signature_elapsed,
        ) {
            // Emit once, after all measured work. The final bucket includes
            // cache bookkeeping and the existing summary log as well as the
            // cursor audit; it is deliberately labeled as a remainder.
            let total = start.elapsed();
            log::debug!(
                target: "frankenterm_term::screen::reflow_profile",
                "reflow_stages seq={} old_cols={} cols={} source_rows={} target_rows={} logical_lines={} cursor_us={} wraps_us={} prefix_us={} materialize_us={} cursor_map_prune_us={} signature_us={} remainder_us={} total_us={} wrap_cache_hit={}",
                seqno,
                old_cols,
                physical_cols,
                original_len,
                self.lines.len(),
                logical_count,
                cursor.as_micros(),
                wraps.saturating_sub(cursor).as_micros(),
                prefix.saturating_sub(wraps).as_micros(),
                materialize.saturating_sub(prefix).as_micros(),
                cursor_map.saturating_sub(materialize).as_micros(),
                signature.saturating_sub(cursor_map).as_micros(),
                total.saturating_sub(signature).as_micros(),
                total.as_micros(),
                wrap_cache_hit,
            );
        }

        adjusted_cursor
    }

    pub(crate) fn capture_reflow_preparation(
        &self,
        size: TerminalSize,
        cursor: CursorPosition,
    ) -> Option<ScreenReflowPreparation> {
        // Page-engine rows reflow synchronously, through legacy storage,
        // until page-wise reflow (B3.6).
        if self.lines.legacy().is_none()
            || !self.allow_scrollback
            || !self.needs_rewrap_for_width_change(size.cols.max(1))
        {
            return None;
        }
        let profile_start =
            log::log_enabled!(target: "frankenterm_term::screen::reflow_profile", log::Level::Debug)
                .then(Instant::now);
        // The empty constructor avoids allocating another full scrollback.
        // Copy only the inputs to wrapping, not recovery state, retained frames,
        // keyboard state, per-line caches or scratch buffers. The logical cache
        // is shared here and detaches on the worker, outside the terminal lock.
        let mut snapshot = Self::try_new(
            size,
            &self.config,
            true,
            cursor.seqno,
            BidiMode {
                enabled: false,
                hint: frankenterm_bidi::ParagraphDirectionHint::LeftToRight,
            },
            true,
        )
        .ok()?;
        snapshot.lines = self.lines.clone();
        snapshot.physical_cols = self.physical_cols;
        snapshot.physical_rows = self.physical_rows;
        snapshot.dpi = self.dpi;
        snapshot.stable_row_index_offset = self.stable_row_index_offset;
        snapshot.resize_wrap_policy = self.resize_wrap_policy;
        snapshot.rewrap_cache = self.rewrap_cache.clone();
        snapshot.saved_cursor = self.saved_cursor.clone();
        if let Some(start) = profile_start {
            log::debug!(
                target: "frankenterm_term::screen::reflow_profile",
                "reflow_capture seq={} source_rows={} cols={} capture_us={}",
                cursor.seqno,
                self.lines.len(),
                size.cols,
                start.elapsed().as_micros(),
            );
        }
        Some(ScreenReflowPreparation {
            snapshot,
            source_lines: VecDeque::new(),
            source_cursor: cursor,
            source_logical_cursor: None,
            source_dpi: self.dpi,
            target: size,
            ready: false,
            applied: false,
        })
    }

    fn matches_reflow_preparation(
        &self,
        prepared: &ScreenReflowPreparation,
        size: TerminalSize,
        cursor: CursorPosition,
    ) -> bool {
        let profile_start =
            log::log_enabled!(target: "frankenterm_term::screen::reflow_profile", log::Level::Debug)
                .then(Instant::now);
        let matches = prepared.ready
            && self.lines.legacy().is_some()
            && self.allow_scrollback
            && prepared.target == size
            && prepared.logical_cursor_for(cursor).is_some()
            && prepared.source_dpi == self.dpi
            && prepared.snapshot.physical_cols == self.physical_cols
            && prepared.snapshot.physical_rows == self.physical_rows
            && prepared.snapshot.stable_row_index_offset == self.stable_row_index_offset
            && prepared.snapshot.resize_wrap_policy == self.resize_wrap_policy
            && prepared
                .snapshot
                .saved_cursor
                .as_ref()
                .map(|saved| (saved.position, saved.wrap_next, saved.wrap_next_column))
                == self
                    .saved_cursor
                    .as_ref()
                    .map(|saved| (saved.position, saved.wrap_next, saved.wrap_next_column))
            && prepared.source_lines.len() == self.lines.len()
            && prepared
                .source_lines
                .iter()
                .zip(&self.lines)
                .all(|(source, live)| source.is_same_reflow_source(live));
        if let Some(start) = profile_start {
            log::debug!(
                target: "frankenterm_term::screen::reflow_profile",
                "reflow_validate seq={} source_rows={} cols={} matches={} validate_us={}",
                cursor.seqno,
                self.lines.len(),
                size.cols,
                matches,
                start.elapsed().as_micros(),
            );
        }
        matches
    }

    /// Only the live cursor holds rows here. A saved cursor (DECSC; vim's
    /// `?1049h` leaves one behind) in the blank rows below must not make a
    /// shorter screen scroll the output above the cursor away: it rests on
    /// the last row instead (see the end of `resize_with_prepared_reflow`).
    fn prune_resize_trailing_blanks(&mut self, cursor: CursorPosition) {
        let cursor_phys = self.phys_row(cursor.y);
        let mut retained = self.lines.len();
        while retained > cursor_phys.saturating_add(1)
            && self
                .lines
                .get(retained - 1)
                .is_some_and(Line::is_whitespace)
        {
            retained -= 1;
        }
        if retained < self.lines.len() {
            self.lines.truncate_for_resize(retained);
        }
    }

    /// Normalize a saved insertion point after resize resets the margins.
    fn set_resized_saved_cursor(
        &mut self,
        column: usize,
        row: PhysRowIndex,
        visible_row: VisibleRowIndex,
        seqno: SequenceNo,
    ) {
        let pending_wrap = column >= self.physical_cols
            && (self.allow_scrollback
                || self
                    .saved_cursor
                    .as_ref()
                    .is_some_and(|saved| saved.wrap_next));
        // A wide glyph's displayed cursor remains at its lead cell; the
        // insertion point remains the exclusive endpoint saved separately.
        let displayed_column = if column >= self.physical_cols {
            self.lines
                .get(row)
                .and_then(|line| {
                    line.visible_cells()
                        .filter(|cell| cell.cell_index() < self.physical_cols)
                        .last()
                        .map(|cell| cell.cell_index())
                })
                .unwrap_or(self.physical_cols - 1)
        } else {
            column
        };
        if let Some(saved) = self.saved_cursor.as_mut() {
            saved.position.x = displayed_column;
            saved.position.y = visible_row.max(0);
            saved.position.seqno = seqno;
            saved.wrap_next = pending_wrap;
            saved.wrap_next_column = pending_wrap.then_some(self.physical_cols);
        }
    }

    /// Resize the physical, viewable portion of the screen.
    pub fn resize(
        &mut self,
        size: TerminalSize,
        cursor: CursorPosition,
        seqno: SequenceNo,
        is_conpty: bool,
    ) -> CursorPosition {
        self.resize_with_prepared_reflow(size, cursor, seqno, is_conpty, None)
    }

    pub(crate) fn resize_with_prepared_reflow(
        &mut self,
        size: TerminalSize,
        cursor: CursorPosition,
        seqno: SequenceNo,
        is_conpty: bool,
        mut prepared: Option<&mut ScreenReflowPreparation>,
    ) -> CursorPosition {
        // A resize may return early or reuse cached wraps without recording a
        // fresh viewport batch. Never attribute an earlier resize's work to it.
        self.last_viewport_first_reflow_us = 0;
        let physical_rows = size.rows.max(1);
        let physical_cols = size.cols.max(1);
        let mut selection_anchors = self.take_selection_anchors_for_resize(seqno);

        if physical_rows == self.physical_rows
            && physical_cols == self.physical_cols
            && size.dpi == self.dpi
        {
            // TerminalState resets margins even when geometry is unchanged.
            // A former narrow-margin endpoint can now be an interior column.
            if let Some((column, row, y)) = self.saved_cursor.as_ref().map(|saved| {
                (
                    saved.wrap_next_column.unwrap_or(saved.position.x),
                    self.phys_row(saved.position.y),
                    saved.position.y,
                )
            }) {
                self.set_resized_saved_cursor(column, row, y, seqno);
            }
            self.finish_selection_anchor_resize(selection_anchors, seqno);
            return cursor;
        }
        // Height and DPI changes retain packed storage. Column changes still
        // use the legacy reflow path until page-wise wrapping (B3.6).
        if physical_cols != self.physical_cols {
            self.lines.legacy_mut();
        }
        log::debug!(
            "resize screen to {physical_cols}x{physical_rows} dpi={}",
            size.dpi
        );
        self.invalidate_layout_witnesses();
        self.retain_last_good_frame(seqno, LastGoodFrameTransition::ResizeBegin);
        let prepared_matches = prepared
            .as_ref()
            .is_some_and(|prepared| self.matches_reflow_preparation(prepared, size, cursor));
        let dpi_changed = self.dpi != size.dpi;
        self.dpi = size.dpi;
        if dpi_changed {
            if !prepared_matches {
                if let Some(cache) = self.rewrap_cache.as_mut() {
                    Arc::make_mut(cache).clear_wraps();
                }
            }
            self.clear_rewrap_line_cache();
        }

        if let Some(candidate) = prepared.as_deref_mut() {
            if candidate.ready
                && candidate.target == size
                && candidate.snapshot.resize_wrap_policy == self.resize_wrap_policy
                && !candidate.snapshot.rewrap_line_cache.is_empty()
            {
                // Output may invalidate the complete prepared layout while
                // leaving most logical lines unchanged. Retain its bounded,
                // content-keyed wraps: each live line still passes the normal
                // width/DPI/policy/shape lookup before reuse. Never install a
                // stale layout or cursor. Swap so displaced buffers retire on
                // the preparation's worker after terminal locks are released.
                std::mem::swap(
                    &mut self.rewrap_line_cache,
                    &mut candidate.snapshot.rewrap_line_cache,
                );
                std::mem::swap(
                    &mut self.rewrap_line_cache_order,
                    &mut candidate.snapshot.rewrap_line_cache_order,
                );
            }
        }
        let prepared = prepared.filter(|_| prepared_matches);

        // pre-prune blank lines that range from the cursor position to the end of the display;
        // this avoids growing the scrollback size when rapidly switching between normal and
        // maximized states.
        let cursor_phys = self.phys_row(cursor.y);
        let mut saved_cursor = self.saved_cursor.as_ref().map(|saved| {
            (
                saved.wrap_next_column.unwrap_or(saved.position.x),
                self.phys_row(saved.position.y),
            )
        });
        let old_saved_cursor = saved_cursor;
        self.prune_resize_trailing_blanks(cursor);
        let mut verified_wraps = None;
        if let Some(prepared) = prepared {
            // Only memoized wraps move into the live screen. Resize below still
            // owns cursor mapping, alternate-screen handling and state updates.
            // Retain the displaced cache in the preparation so its destruction
            // happens after the caller releases the terminal and queue locks.
            std::mem::swap(&mut self.rewrap_cache, &mut prepared.snapshot.rewrap_cache);
            if let Some(cache) = self.rewrap_cache.as_mut() {
                let cache = Arc::make_mut(cache);
                verified_wraps = cache
                    .get_wrapped(WrapCacheKey {
                        physical_cols,
                        dpi: size.dpi,
                    })
                    .map(|wrapped| VerifiedPreparedResize {
                        wrapped,
                        logical_count: cache.logical_lines.len(),
                        cache_entries: cache.wrapped_by_key.len(),
                        logical_cursor: prepared.logical_cursor_for(cursor).flatten(),
                    });
            }
            // The preparation owns only new counters, never a stale copy of
            // live telemetry. Add completed work without overwriting activity
            // that happened while the terminal lock was released.
            let work = &prepared.snapshot.cold_scrollback_worker;
            self.cold_scrollback_worker.peak_backlog_depth = self
                .cold_scrollback_worker
                .peak_backlog_depth
                .max(work.peak_backlog_depth);
            self.cold_scrollback_worker.completed_lines_total = self
                .cold_scrollback_worker
                .completed_lines_total
                .saturating_add(work.completed_lines_total);
            self.cold_scrollback_worker.completed_batches_total = self
                .cold_scrollback_worker
                .completed_batches_total
                .saturating_add(work.completed_batches_total);
            if work.completed_batches_total > 0 {
                self.cold_scrollback_worker
                    .completion_throughput_lines_per_sec = work.completion_throughput_lines_per_sec;
            }
            self.last_viewport_first_reflow_us = prepared.snapshot.last_viewport_first_reflow_us;
            prepared.ready = false;
            prepared.applied = verified_wraps.is_some();
        }

        let (cursor_x, cursor_y) = if physical_cols != self.physical_cols {
            // Check to see if we need to rewrap lines that were
            // wrapped due to reaching the right hand side of the terminal.
            // For each one that we find, we need to join it with its
            // successor and then re-split it.
            // We only do this for the primary, and not for the alternate
            // screen (hence the check for allow_scrollback), to avoid
            // conflicting screen updates with full screen apps.
            if self.allow_scrollback {
                if self.needs_rewrap_for_width_change(physical_cols) {
                    self.rewrap_lines(
                        (physical_cols, physical_rows),
                        (cursor.x, cursor_phys),
                        seqno,
                        verified_wraps,
                        &mut selection_anchors,
                        &mut saved_cursor,
                    )
                } else {
                    // Keep resize responsive for large scrollback histories
                    // when there is no logical wrapping work to perform.
                    self.mark_visible_lines_dirty(seqno);
                    (cursor.x, cursor_phys)
                }
            } else {
                for line in &mut self.lines {
                    if physical_cols < self.physical_cols {
                        // Do a simple prune of the lines instead
                        line.resize(physical_cols, seqno);
                    } else {
                        // otherwise: invalidate them
                        line.update_last_change_seqno(seqno);
                    }
                }
                (cursor.x, cursor_phys)
            }
        } else {
            (cursor.x, cursor_phys)
        };

        let capacity = physical_rows + self.hot_scrollback_size();
        if let Some(rows) = self.lines.page_mut() {
            rows.set_resize_geometry(physical_rows, capacity);
        }
        let current_capacity = self.lines.capacity();
        if capacity > current_capacity {
            self.lines.reserve(capacity - self.lines.len());
        }

        // If we resized wider and the rewrap resulted in fewer
        // lines than the viewport size, or we resized taller,
        // pad us back out to the viewport size
        while self.lines.len() < physical_rows {
            self.lines
                .push_for_resize(self.blank_line_borrowing_bidi(seqno));
        }

        let new_cursor_y;

        // true if a resize operation should consider rows that have
        // made it to scrollback as being immutable.
        // When immutable, the resize operation will pad out the screen height
        // with additional blank rows and due to implementation details means
        // that the user will need to scroll back the scrollbar post-resize
        // than they would otherwise.
        //
        // When mutable, resizing the window taller won't add extra rows;
        // instead the resize will tend to have "bottom gravity" meaning that
        // making the window taller will reveal more history than in the other
        // mode.
        //
        // mutable is generally speaking a nicer experience.
        //
        // On Windows, the PTY layer doesn't play well with a mutable scrollback,
        // frequently moving the cursor up to high and erasing portions of the
        // screen.
        //
        // This behavior only happens with the windows pty layer; it doesn't
        // manifest when using eg: ssh directly to a remote unix system.
        let resize_preserves_scrollback = is_conpty;

        if resize_preserves_scrollback {
            new_cursor_y = cursor
                .y
                .saturating_add(cursor_y as i64)
                .saturating_sub(cursor_phys as i64)
                .max(0);

            // We need to ensure that the bottom of the screen has sufficient lines;
            // we use simple subtraction of physical_rows from the bottom of the lines
            // array to define the visible region.  Our resize operation may have
            // temporarily violated that, which can result in the cursor unintentionally
            // moving up into the scrollback and damaging the output
            let required_num_rows_after_cursor =
                physical_rows.saturating_sub(new_cursor_y as usize);
            let actual_num_rows_after_cursor = self.lines.len().saturating_sub(cursor_y);
            for _ in actual_num_rows_after_cursor..required_num_rows_after_cursor {
                self.lines
                    .push_for_resize(self.blank_line_borrowing_bidi(seqno));
            }
        } else {
            // Compute the new cursor location; this is logically the inverse
            // of the phys_row() function, but given the revised cursor_y
            // (the rewrap adjusted physical row of the cursor).  This
            // computes its new VisibleRowIndex given the new viewport size.
            new_cursor_y = cursor_y as VisibleRowIndex
                - (self.lines.len() as VisibleRowIndex - physical_rows as VisibleRowIndex);
        }

        if self.lines.len() < physical_rows
            && self.rollback_to_last_good_frame(
                seqno,
                LastGoodFrameRollbackCause::ResizeCommitValidation,
            )
        {
            return cursor;
        }

        #[cfg(test)]
        if let Some(cause) = self.forced_rollback_cause.take() {
            if self.rollback_to_last_good_frame(seqno, cause) {
                return cursor;
            }
        }

        self.physical_rows = physical_rows;
        self.physical_cols = physical_cols;
        if let Some((column, row)) = saved_cursor {
            let saved_y = if resize_preserves_scrollback {
                self.saved_cursor
                    .as_ref()
                    .map_or(0, |saved| saved.position.y)
                    .saturating_add(row as i64)
                    .saturating_sub(old_saved_cursor.map_or(0, |(_, row)| row as i64))
            } else {
                row as i64 - (self.lines.len() as i64 - physical_rows as i64)
            };
            // A saved position in blank rows the shorter screen dropped from
            // the bottom rests on the last row, as xterm restores it.
            let last = physical_rows as i64 - 1;
            let (row, saved_y) = if saved_y > last {
                (self.lines.len() - 1, last)
            } else {
                (row, saved_y)
            };
            self.set_resized_saved_cursor(column, row, saved_y, seqno);
        }
        self.finish_selection_anchor_resize(selection_anchors, seqno);
        self.retain_last_good_frame(seqno, LastGoodFrameTransition::ResizeCommit);
        CursorPosition {
            x: cursor_x,
            y: new_cursor_y,
            shape: cursor.shape,
            visibility: cursor.visibility,
            seqno,
        }
    }

    /// Get mutable reference to a line, relative to start of scrollback.
    #[inline]
    pub fn line_mut(&mut self, idx: PhysRowIndex) -> &mut Line {
        &mut self.lines[idx]
    }

    /// Returns the number of rows currently retained in memory, including the
    /// visible viewport and any in-memory scrollback rows.
    pub fn scrollback_rows(&self) -> usize {
        self.lines.len()
    }

    /// Returns the oldest stable row reachable through either the hot in-memory
    /// buffer or the configured cold-spill sink.
    pub fn scrollback_top_stable_row(&self) -> StableRowIndex {
        self.oldest_reachable_stable_row()
    }

    /// Returns the number of rows reachable through hot memory plus cold spill
    /// hydration, including the visible viewport.
    pub fn reachable_scrollback_rows(&self) -> usize {
        let oldest = self.oldest_reachable_stable_row();
        let newest_exclusive = self.phys_to_stable_row_index(self.lines.len());
        usize::try_from(newest_exclusive.saturating_sub(oldest)).unwrap_or(0)
    }

    /// Derive both values from one metadata observation, not two potentially
    /// different asynchronous retention states.
    pub fn scrollback_geometry(&self) -> (StableRowIndex, usize) {
        let oldest = self.oldest_reachable_stable_row();
        let newest = self.phys_to_stable_row_index(self.lines.len());
        (
            oldest,
            usize::try_from(newest.saturating_sub(oldest)).unwrap_or(0),
        )
    }

    /// Returns the number of in-memory scrollback rows retained above the
    /// visible viewport.
    pub fn in_memory_scrollback_rows(&self) -> usize {
        self.lines.len().saturating_sub(self.physical_rows)
    }

    /// Microseconds spent reflowing viewport and near-viewport batches during
    /// the most recent resize before cold scrollback convergence began.
    /// Zero when that resize skipped fresh viewport batch reflow.
    pub fn last_viewport_first_reflow_us(&self) -> u64 {
        self.last_viewport_first_reflow_us
    }

    /// Returns a nonblocking snapshot of tiered scrollback state.
    ///
    /// If an external cold sink is present, its coherent usage is probed
    /// without blocking. Lock contention returns `Err(ColdReadMetadataBusy)`.
    /// Unsupported or untrustworthy usage returns `Ok(None)` instead of false
    /// zero counts; this telemetry is not cold-read or recovery authority.
    pub fn try_tiered_scrollback_status(
        &self,
    ) -> Result<Option<TieredScrollbackStatus>, ColdReadMetadataBusy> {
        let (cold_sink_retained_lines, cold_sink_retained_bytes) = if let Some(sink) =
            self.config.scrollback_spill_sink()
        {
            match sink.try_capture_scrollback_usage() {
                crate::config::ScrollbackUsageCapture::Ready(usage) => (usage.rows, usage.bytes),
                crate::config::ScrollbackUsageCapture::Busy => {
                    return Err(ColdReadMetadataBusy);
                }
                crate::config::ScrollbackUsageCapture::Unsupported
                | crate::config::ScrollbackUsageCapture::Unavailable => return Ok(None),
            }
        } else {
            (0, 0)
        };

        Ok(Some(self.tiered_scrollback_status_with_usage(
            cold_sink_retained_lines,
            cold_sink_retained_bytes,
        )))
    }

    /// Returns a stable snapshot of the tiered scrollback state for telemetry,
    /// diagnostics, and future GUI surfaces.
    pub fn tiered_scrollback_status(&self) -> TieredScrollbackStatus {
        self.tiered_scrollback_status_with_usage(
            self.cold_sink_retained_rows(),
            self.cold_sink_retained_bytes(),
        )
    }

    fn tiered_scrollback_status_with_usage(
        &self,
        cold_sink_retained_lines: usize,
        cold_sink_retained_bytes: usize,
    ) -> TieredScrollbackStatus {
        let tier = self.scrollback_policy.tier;
        let tiering_enabled = self.allow_scrollback && tier.enabled;
        let configured_scrollback_rows = if self.allow_scrollback {
            self.scrollback_policy.size
        } else {
            0
        };

        TieredScrollbackStatus {
            tiering_enabled,
            configured_scrollback_rows,
            configured_hot_lines: if tiering_enabled {
                self.hot_scrollback_size()
            } else {
                0
            },
            configured_warm_max_bytes: if tiering_enabled {
                self.tiered_scrollback_warm_max_bytes()
            } else {
                0
            },
            visible_rows: self.physical_rows,
            in_memory_scrollback_rows: self.in_memory_scrollback_rows(),
            warm_resident_lines: self.scrollback_tiering.warm_resident_lines(),
            warm_resident_bytes: self.scrollback_tiering.warm_bytes,
            warm_spill_lines_total: self.scrollback_tiering.warm_spill_lines_total,
            warm_spill_bytes_total: self.scrollback_tiering.warm_spill_bytes_total,
            cold_spill_lines_total: self.scrollback_tiering.cold_spill_lines_total,
            cold_spill_bytes_total: self.scrollback_tiering.cold_spill_bytes_total,
            cold_sink_retained_lines,
            cold_sink_retained_bytes,
            cold_worker_peak_backlog_depth: self.cold_scrollback_worker.peak_backlog_depth(),
            cold_worker_completion_throughput_lines_per_sec: self
                .cold_scrollback_worker
                .completion_throughput_lines_per_sec(),
            cold_worker_completed_lines_total: self.cold_scrollback_worker.completed_lines_total,
            cold_worker_completed_batches_total: self
                .cold_scrollback_worker
                .completed_batches_total,
            cold_worker_cancellation_count: self.cold_scrollback_worker.cancellation_count(),
        }
    }

    /// Sets a line dirty.  The line is relative to the visible origin.
    #[inline]
    pub fn dirty_line(&mut self, idx: VisibleRowIndex, seqno: SequenceNo) {
        let line_idx = self.phys_row(idx);
        if line_idx < self.lines.len() {
            if let Some((page, row)) = self.page_row(line_idx) {
                page.touch_row(row, seqno);
                return;
            }
            self.lines[line_idx].update_last_change_seqno(seqno);
        }
    }

    /// Returns a copy of the visible lines in the screen (no scrollback)
    #[cfg(test)]
    pub fn visible_lines(&self) -> Vec<Line> {
        let line_idx = self.lines.len() - self.physical_rows;
        let mut lines = Vec::new();
        for line in self.lines.iter().skip(line_idx) {
            if lines.len() >= self.physical_rows {
                break;
            }
            lines.push(line.clone());
        }
        lines
    }

    /// Returns a copy of the lines in the screen (including scrollback)
    #[cfg(test)]
    pub fn all_lines(&self) -> Vec<Line> {
        self.lines.iter().cloned().collect()
    }

    pub fn insert_cell(
        &mut self,
        x: usize,
        y: VisibleRowIndex,
        right_margin: usize,
        seqno: SequenceNo,
    ) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let phys_cols = self.physical_cols;

        let line_idx = self.phys_row(y);
        if let Some((page, row)) = self.page_row(line_idx) {
            if native::insert_blank(page, row, x, right_margin, phys_cols, seqno) {
                return;
            }
        }
        let line = self.line_mut(line_idx);
        line.update_last_change_seqno(seqno);
        line.insert_cell(x, Cell::default(), right_margin, seqno);
        if line.len() > phys_cols {
            // Don't allow the line width to grow beyond
            // the physical width
            line.resize(phys_cols, seqno);
        }
    }

    pub fn erase_cell(
        &mut self,
        x: usize,
        y: VisibleRowIndex,
        right_margin: usize,
        seqno: SequenceNo,
        blank_attr: CellAttributes,
    ) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let line_idx = self.phys_row(y);
        if let Some((page, row)) = self.page_row(line_idx) {
            if native::erase_cell(page, row, x, right_margin, &blank_attr, seqno) {
                return;
            }
        }
        let line = self.line_mut(line_idx);
        line.erase_cell_with_margin(x, right_margin, seqno, blank_attr);
    }

    /// `Line::update_last_change_seqno` on the row at `idx`, natively on a
    /// page-engine row (ft-yccm0.3.3.4), which also becomes dirty.
    pub fn touch_phys_row(&mut self, idx: PhysRowIndex, seqno: SequenceNo) {
        if let Some((page, row)) = self.page_row(idx) {
            page.touch_row(row, seqno);
            return;
        }
        self.line_mut(idx).update_last_change_seqno(seqno);
    }

    /// DECSWL, DECDWL and DECDHL, and erasing in display: the size of the
    /// row at `idx`, natively on a page-engine row (ft-yccm0.3.3.4).
    pub fn set_line_size(&mut self, idx: PhysRowIndex, size: LineSize, seqno: SequenceNo) {
        if let Some((page, row)) = self.page_row(idx) {
            native::set_line_size(page, row, size, seqno);
            return;
        }
        size.apply_to_line(self.line_mut(idx), seqno);
    }

    /// How many page-engine rows an edit left in their views: rows a legacy
    /// operation edited through a `Line` and no native write has stored
    /// back yet (ft-yccm0.3.3.4).
    #[cfg(test)]
    pub(crate) fn rows_held_by_views(&self) -> usize {
        self.lines.page().map_or(0, |rows| {
            (0..rows.len())
                .filter(|&index| rows.is_edited(index))
                .count()
        })
    }

    /// The row at `idx` as a legacy `Line`, for reading. A page-engine row's
    /// view is built on first read and nothing is marked edited
    /// (ft-yccm0.3.3.4).
    pub fn phys_line(&self, idx: PhysRowIndex) -> &Line {
        &self.lines[idx]
    }

    /// A row for snapshot capture and change inspection. Native page rows
    /// stay packed; an edited legacy view remains the authoritative content
    /// until a native write has stored it back into its page.
    pub fn render_row(&self, idx: PhysRowIndex) -> Option<crate::render::RenderRowRef<'_>> {
        if idx >= self.lines.len() {
            return None;
        }
        if let Some(rows) = self.lines.page() {
            if let Some((page, row)) = rows.page_row_ref(idx) {
                return Some(crate::render::RenderRowRef::Page {
                    page,
                    row,
                    seqno: rows
                        .effective_seqno(idx)
                        .expect("a retained row has a sequence"),
                    compress: idx + rows.list().viewport_rows() < self.lines.len()
                        && scrollback_compression_enabled(),
                });
            }
        }
        Some(crate::render::RenderRowRef::Line(&self.lines[idx]))
    }

    #[cfg(test)]
    pub(crate) fn cached_page_views(&self) -> usize {
        self.lines.page().map_or(0, PageRows::cached_view_count)
    }

    /// Raises every row's seqno to at least `seqno`, as a selection redraw
    /// does. On page-engine rows this is one floor for the whole list
    /// (ft-yccm0.3.3.4).
    pub fn touch_all_rows(&mut self, seqno: SequenceNo) {
        if let Some(rows) = self.lines.page_mut() {
            rows.mark_all_changed(seqno);
            return;
        }
        self.for_each_phys_line_mut(|_, line| line.update_last_change_seqno(seqno));
    }

    /// Every row's semantic zone ranges (`Line::semantic_zone_ranges`),
    /// oldest row first, as `(row, type, columns)`. A page-engine row is
    /// read natively, with no view built or marked edited
    /// (ft-yccm0.3.3.4).
    pub fn for_each_semantic_zone_range<F>(&mut self, mut f: F)
    where
        F: FnMut(PhysRowIndex, SemanticType, Range<u16>),
    {
        for idx in 0..self.lines.len() {
            if let Some((page, row)) = self.lines.page().and_then(|rows| rows.page_row_ref(idx)) {
                for (semantic, range) in native::semantic_zone_ranges(page, row) {
                    f(idx, semantic, range);
                }
                continue;
            }
            for zone in self.lines[idx].semantic_zone_ranges() {
                f(idx, zone.semantic_type, zone.range.clone());
            }
        }
    }

    /// What the performer's grapheme merge reads (ft-yccm0.2.14): the
    /// visible cell of row `phys` that a grapheme at `cursor_x` may
    /// continue, the one at the cursor when a wrap is pending, otherwise the
    /// last one before it. `f` borrows it, from the row's `Line` for legacy
    /// rows and from the page for page-engine rows, which builds no view
    /// (ft-yccm0.3.3.4).
    pub fn with_merge_candidate<R>(
        &mut self,
        phys: PhysRowIndex,
        cursor_x: usize,
        pending_wrap: bool,
        f: impl FnOnce(Option<MergeCandidate<'_>>) -> R,
    ) -> R {
        if let Some((page, row)) = self.page_row(phys) {
            let page: &Page = page;
            let Some(idx) = native::merge_candidate(page, row, cursor_x, pending_wrap) else {
                return f(None);
            };
            let mut utf8 = [0_u8; 4];
            let text: &str = match page.glyph(row, idx) {
                Glyph::Blank => " ",
                Glyph::Char(ch) => ch.encode_utf8(&mut utf8),
                Glyph::Cluster(text) => text,
            };
            let width = if page.cell(row, idx).is_wide() { 2 } else { 1 };
            return f(Some(MergeCandidate {
                idx,
                width,
                text,
                attrs: CandidateAttrs::Page(page, row),
            }));
        }
        let line = self.line_mut(phys);
        let mut candidate = None;
        for cell in line.visible_cells() {
            let cell_index = cell.cell_index();
            if pending_wrap && cell_index == cursor_x {
                candidate = Some(cell);
                break;
            }
            if cell_index < cursor_x {
                candidate = Some(cell);
            } else {
                break;
            }
        }
        match &candidate {
            None => f(None),
            Some(cell) => f(Some(MergeCandidate {
                idx: cell.cell_index(),
                width: cell.width(),
                text: cell.str(),
                attrs: CandidateAttrs::Line(cell.attrs()),
            })),
        }
    }

    /// What the performer's grapheme merge writes: `Line::set_cell_grapheme`
    /// on row `phys`, natively on a page-engine row (ft-yccm0.3.3.4). Like
    /// the merge's legacy write, it leaves the last good frame alone.
    pub fn merge_grapheme(
        &mut self,
        phys: PhysRowIndex,
        idx: usize,
        text: &str,
        width: usize,
        attr: CellAttributes,
        seqno: SequenceNo,
    ) {
        if let Some((page, row)) = self.page_row(phys) {
            if native::set_cell_grapheme(page, row, idx, text, width, &attr, seqno) {
                return;
            }
        }
        self.line_mut(phys)
            .set_cell_grapheme(idx, text, width, attr, seqno);
    }

    /// REP's source: the stored cell at column `x` of row `phys` and the one
    /// before it, as legacy reads them through `Line::cells_mut`, which makes
    /// the row a vector row (on a page-engine row natively, without a view;
    /// ft-yccm0.3.3.4).
    pub fn repeat_source(&mut self, phys: PhysRowIndex, x: usize) -> (Option<Cell>, Option<Cell>) {
        if let Some((page, row)) = self.page_row(phys) {
            native::make_vector(page, row);
            let page: &Page = page;
            let len = page.row_len(row);
            let at = |col: usize| (col < len).then(|| page.legacy_cell(row, col));
            return (at(x), x.checked_sub(1).and_then(at));
        }
        let cells = self.line_mut(phys).cells_mut();
        (
            cells.get(x).cloned(),
            x.checked_sub(1).and_then(|prior| cells.get(prior).cloned()),
        )
    }

    /// REP's write: `Line::set_cell` on row `phys`, natively on a
    /// page-engine row (ft-yccm0.3.3.4). Like REP's legacy write, it leaves
    /// the last good frame alone.
    pub fn repeat_cell(&mut self, phys: PhysRowIndex, x: usize, cell: &Cell, seqno: SequenceNo) {
        if let Some((page, row)) = self.page_row(phys) {
            if native::set_cell(page, row, x, cell, false, seqno) {
                return;
            }
        }
        self.line_mut(phys).set_cell(x, cell.clone(), seqno);
    }

    /// DECALN on the row at `idx`: the screen's width of plain `E` cells,
    /// natively on a page-engine row (ft-yccm0.3.3.4).
    pub fn fill_alignment_row(&mut self, idx: PhysRowIndex, seqno: SequenceNo) {
        let cols = self.physical_cols;
        if let Some((page, row)) = self.page_row(idx) {
            if native::fill_alignment(page, row, cols, seqno) {
                return;
            }
        }
        let line = self.line_mut(idx);
        line.resize(cols, seqno);
        line.fill_range(0..cols, &Cell::new('E', CellAttributes::default()), seqno);
    }

    /// Set a cell.  the x and y coordinates are relative to the visible screeen
    /// origin.  0,0 is the top left.
    pub fn set_cell(&mut self, x: usize, y: VisibleRowIndex, cell: &Cell, seqno: SequenceNo) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let line_idx = self.phys_row(y);
        //debug!("set_cell x={} y={} phys={} {:?}", x, y, line_idx, cell);
        if let Some((page, row)) = self.page_row(line_idx) {
            if native::set_cell(page, row, x, cell, false, seqno) {
                return;
            }
        }

        let line = self.line_mut(line_idx);
        line.set_cell(x, cell.clone(), seqno);
    }

    pub fn set_cell_grapheme(
        &mut self,
        x: usize,
        y: VisibleRowIndex,
        text: &str,
        width: usize,
        attr: CellAttributes,
        seqno: SequenceNo,
    ) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let line_idx = self.phys_row(y);
        if let Some((page, row)) = self.page_row(line_idx) {
            if native::set_cell_grapheme(page, row, x, text, width, &attr, seqno) {
                return;
            }
        }
        let line = self.line_mut(line_idx);
        line.set_cell_grapheme(x, text, width, attr, seqno);
    }

    /// [`Self::set_cell_grapheme`] of each `(text, width)` in `cells`, one
    /// after the other from column `x` of row `y`, each `width` (1 or 2)
    /// columns past the one before: the print path's run of graphemes on
    /// one row. A page-engine row that the run appends to takes it in one
    /// write (ft-yccm0.3.2.6).
    pub fn set_cell_grapheme_run(
        &mut self,
        x: usize,
        y: VisibleRowIndex,
        cells: &[crate::pagegrid::RunGrapheme<'_>],
        attr: &CellAttributes,
        seqno: SequenceNo,
    ) {
        if cells.is_empty() {
            return;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let line_idx = self.phys_row(y);
        let mut col = x;
        if self.lines.page_mut().is_none() {
            let line = self.line_mut(line_idx);
            for run in cells {
                let width = usize::from(run.width);
                line.set_cell_grapheme(col, run.text, width, attr.clone(), seqno);
                col += width;
            }
            return;
        }
        if let Some((page, row)) = self.page_row(line_idx) {
            if native::set_grapheme_run(page, row, x, cells, attr, seqno) {
                return;
            }
        }
        // Declined: cell by cell, as `set_cell_grapheme` writes each (a
        // cell the page declines goes through the row's `Line` view, and
        // the next one back to the page).
        for run in cells {
            let width = usize::from(run.width);
            self.set_cell_grapheme(col, y, run.text, width, attr.clone(), seqno);
            col += width;
        }
    }

    pub fn set_ascii_cell_run(
        &mut self,
        x: usize,
        y: VisibleRowIndex,
        text: &str,
        attr: &CellAttributes,
        seqno: SequenceNo,
    ) {
        debug_assert!(text.is_ascii());
        if text.is_empty() || x.checked_add(text.len()).is_none() {
            return;
        }

        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let line_idx = self.phys_row(y);
        if let Some((page, row)) = self.page_row(line_idx) {
            if native::set_ascii_run(page, row, x, text, attr, seqno) {
                return;
            }
        }
        self.set_ascii_cell_run_in_line(line_idx, x, text, attr, seqno);
    }

    /// [`Self::set_ascii_cell_run`] for a line-feed flood's run (ft-wd6cy),
    /// its pen classified once for the flood: what that writes, where the
    /// run appends to a page-engine row. Returns false, having written
    /// nothing, wherever [`Self::set_ascii_cell_run`] must decide.
    pub(crate) fn flood_ascii_cell_run(
        &mut self,
        x: usize,
        y: VisibleRowIndex,
        text: &[u8],
        pen: &native::FloodPen,
        seqno: SequenceNo,
    ) -> bool {
        debug_assert!(text.iter().all(|byte| matches!(byte, 0x20..=0x7e)));
        let line_idx = self.phys_row(y);
        let Some((page, row)) = self.page_row(line_idx) else {
            return false;
        };
        if !native::append_ascii_run(page, row, x, text, pen, seqno) {
            return false;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        true
    }

    /// [`Self::set_ascii_cell_run`] on a legacy `Line`, out of line: inline,
    /// it made the frame of every page-engine run.
    #[inline(never)]
    fn set_ascii_cell_run_in_line(
        &mut self,
        line_idx: PhysRowIndex,
        x: usize,
        text: &str,
        attr: &CellAttributes,
        seqno: SequenceNo,
    ) {
        let line = self.line_mut(line_idx);
        if ascii_cluster_run_append_enabled()
            && line.append_ascii_cell_run(x, text, attr.clone(), seqno)
        {
            #[cfg(test)]
            ASCII_CLUSTER_RUN_APPEND_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        for (offset, byte) in text.bytes().enumerate() {
            line.set_cell(x + offset, Cell::new(char::from(byte), attr.clone()), seqno);
        }
    }

    pub fn cell_mut(&mut self, x: usize, y: VisibleRowIndex) -> Option<&mut Cell> {
        let line_idx = self.phys_row(y);
        let line = self.lines.get_mut(line_idx)?;
        line.cells_mut().get_mut(x)
    }

    pub fn get_cell(&mut self, x: usize, y: VisibleRowIndex) -> Option<&Cell> {
        let line_idx = self.phys_row(y);
        let line = self.lines.get_mut(line_idx)?;
        line.cells_mut().get(x)
    }

    pub fn clear_line(
        &mut self,
        y: VisibleRowIndex,
        cols: Range<usize>,
        attr: &CellAttributes,
        seqno: SequenceNo,
        bidi_mode: BidiMode,
    ) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let line_idx = self.phys_row(y);
        if y == 0 && cols.start == 0 && cols.end >= self.physical_cols {
            // Erasing the entire first viewport row destroys the continuation
            // of any retained soft-wrapped history. Keep that history's text,
            // but do not let a later repaint join it during resize/reflow.
            // Tiered scrollback retains at least one hot history row whenever
            // history is enabled, so this boundary never needs cold sink I/O.
            if let Some(previous) = line_idx.checked_sub(1) {
                self.set_last_cell_was_wrapped(previous, false, seqno);
            }
        }
        if let Some((page, row)) = self.page_row(line_idx) {
            if cols.start == 0 {
                native::apply_bidi(page, row, &bidi_mode, seqno);
            }
            if native::fill_blank(page, row, cols.clone(), attr, seqno) {
                return;
            }
            // Declined: the row's `Line` takes the fill. Applying the bidi
            // mode again there changes nothing.
        }
        let line = self.line_mut(line_idx);
        if cols.start == 0 {
            bidi_mode.apply_to_line(line, seqno);
        }
        line.fill_range(cols, &Cell::blank_with_attrs(attr.clone()), seqno);
    }

    /// `Line::set_last_cell_was_wrapped` on row `index`, natively for
    /// page-engine rows (ft-yccm0.3.3.4).
    pub fn set_last_cell_was_wrapped(
        &mut self,
        index: PhysRowIndex,
        wrapped: bool,
        seqno: SequenceNo,
    ) {
        if let Some((page, row)) = self.page_row(index) {
            native::set_last_cell_was_wrapped(page, row, wrapped, seqno);
            return;
        }
        self.line_mut(index)
            .set_last_cell_was_wrapped(wrapped, seqno);
    }

    /// Ensure that row is within the range of the physical portion of
    /// the screen; 0 .. physical_rows by clamping it to the nearest
    /// boundary.
    #[inline]
    fn clamp_visible_row(&self, row: VisibleRowIndex) -> VisibleRowIndex {
        (row.max(0) as usize).min(self.physical_rows) as VisibleRowIndex
    }

    /// Translate a VisibleRowIndex into a PhysRowIndex.  The resultant index
    /// will be invalidated by inserting or removing rows!
    #[inline]
    pub fn phys_row(&self, row: VisibleRowIndex) -> PhysRowIndex {
        let row = self.clamp_visible_row(row);
        self.lines
            .len()
            .saturating_sub(self.physical_rows)
            .saturating_add(row as PhysRowIndex)
    }

    /// Given a possibly negative row number, return the corresponding physical
    /// row.  This is similar to phys_row() but allows indexing backwards into
    /// the scrollback.
    #[inline]
    pub fn scrollback_or_visible_row(&self, row: ScrollbackOrVisibleRowIndex) -> PhysRowIndex {
        (self.lines.len().saturating_sub(self.physical_rows) as ScrollbackOrVisibleRowIndex + row)
            .max(0) as usize
    }

    #[inline]
    pub fn scrollback_or_visible_range(
        &self,
        range: &Range<ScrollbackOrVisibleRowIndex>,
    ) -> Range<PhysRowIndex> {
        self.scrollback_or_visible_row(range.start)..self.scrollback_or_visible_row(range.end)
    }

    /// Converts a StableRowIndex range to the current effective
    /// physical row index range.  If the StableRowIndex goes off the top
    /// of the scrollback, we'll return the top n rows, but if it goes off
    /// the bottom we'll return the bottom n rows.
    pub fn stable_range(&self, range: &Range<StableRowIndex>) -> Range<PhysRowIndex> {
        if range.start >= range.end {
            return 0..0;
        }

        let range_len =
            usize::try_from(range.end.saturating_sub(range.start)).unwrap_or(usize::MAX);
        let oldest = self.phys_to_stable_row_index(0);
        let newest_exclusive = self.phys_to_stable_row_index(self.lines.len());
        // Saturated stable coordinates do not make unrepresentable rows
        // addressable. Match the half-open interval used by get_lines.
        let addressable_len = usize::try_from(newest_exclusive.saturating_sub(oldest))
            .unwrap_or(0)
            .min(self.lines.len());
        let resolved_len = range_len.min(addressable_len);
        let first = if range.end > newest_exclusive {
            // Use the exclusive endpoint: subtracting from the last row
            // instead would return one more row than the caller requested.
            addressable_len.saturating_sub(resolved_len)
        } else {
            self.stable_row_to_phys(range.start).unwrap_or(0)
        };

        first..first.saturating_add(resolved_len).min(addressable_len)
    }

    /// Translate a range of VisibleRowIndex to a range of PhysRowIndex.
    /// The resultant range will be invalidated by inserting or removing rows!
    #[inline]
    pub fn phys_range(&self, range: &Range<VisibleRowIndex>) -> Range<PhysRowIndex> {
        self.phys_row(range.start)..self.phys_row(range.end)
    }

    #[inline]
    pub fn phys_to_stable_row_index(&self, phys: PhysRowIndex) -> StableRowIndex {
        phys.checked_add(self.stable_row_index_offset)
            .and_then(|idx| StableRowIndex::try_from(idx).ok())
            .unwrap_or(StableRowIndex::MAX)
    }

    fn stable_row_index_for_removed_top(&self, removed_from_top: usize) -> StableRowIndex {
        self.stable_row_index_offset
            .checked_add(removed_from_top)
            .and_then(|idx| StableRowIndex::try_from(idx).ok())
            .unwrap_or(StableRowIndex::MAX)
    }

    fn advance_stable_row_index_offset(&mut self, delta: usize) {
        self.stable_row_index_offset = self.stable_row_index_offset.saturating_add(delta);
    }

    #[inline]
    pub fn stable_row_to_phys(&self, stable: StableRowIndex) -> Option<PhysRowIndex> {
        let offset = StableRowIndex::try_from(self.stable_row_index_offset).ok()?;
        let idx = stable.checked_sub(offset)?;
        let idx = usize::try_from(idx).ok()?;
        if idx >= self.lines.len() {
            // Index is no longer valid
            None
        } else {
            Some(idx)
        }
    }

    #[inline]
    pub fn visible_row_to_stable_row(&self, vis: VisibleRowIndex) -> StableRowIndex {
        self.phys_to_stable_row_index(self.phys_row(vis))
    }

    /// Scroll the scroll_region up by num_rows, respecting left and right margins.
    /// Text outside the left and right margins is left untouched.
    /// Any rows that would be scrolled beyond the top get removed from the screen.
    /// Blank rows are added at the bottom.
    /// If left and right margins are set smaller than the screen width, scrolled rows
    /// will not be placed into scrollback, because they are not complete rows.
    /// [`Self::scroll_up_within_margins`] of one row with the default blank
    /// (a pen whose `clone_sgr_only` is blank), when the region and margins
    /// are the whole screen and the page engine's line feed path
    /// ([`Self::page_scroll_up_line`]) applies: the line feed at the bottom
    /// of the screen, without the general path's blank and region
    /// arguments (ft-yccm0.3.2.6). Returns false, having changed nothing,
    /// otherwise.
    pub fn scroll_up_line(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        left_and_right_margins: &Range<usize>,
        seqno: SequenceNo,
        bidi_mode: &BidiMode,
    ) -> bool {
        match self.flood_scroll_plan(scroll_region, left_and_right_margins) {
            Some(plan) => self.flood_scroll_line(&plan, seqno, bidi_mode),
            None => false,
        }
    }

    /// What [`Self::scroll_up_line`] checks and derives before it scrolls,
    /// for a line-feed flood to do once (ft-wd6cy): nothing in a flood
    /// changes the margins, the screen or the scrollback policy. `None`
    /// where [`Self::scroll_up_line`] declines.
    pub(crate) fn flood_scroll_plan(
        &self,
        scroll_region: &Range<VisibleRowIndex>,
        left_and_right_margins: &Range<usize>,
    ) -> Option<FloodScroll> {
        if self.lines.page().is_none()
            || self.physical_rows == 0
            || scroll_region.start != 0
            || scroll_region.end as usize != self.physical_rows
            || left_and_right_margins.start != 0
            || left_and_right_margins.end != self.physical_cols
            || !self.allow_scrollback
            || self.recovery_scrollback.is_some()
            || self.scrollback_policy.tier.enabled
        {
            return None;
        }
        Some(FloodScroll {
            max_allowed: self.physical_rows + self.hot_scrollback_size(),
            compress: scrollback_compression_enabled(),
        })
    }

    /// [`Self::scroll_up_line`] under a plan [`Self::flood_scroll_plan`]
    /// made for this screen as it still is.
    pub(crate) fn flood_scroll_line(
        &mut self,
        plan: &FloodScroll,
        seqno: SequenceNo,
        bidi_mode: &BidiMode,
    ) -> bool {
        self.page_scroll_up_line_within(seqno, None, bidi_mode, plan.max_allowed, plan.compress)
    }

    /// [`Self::flood_scroll_line`], then [`Self::flood_ascii_cell_run`] of
    /// `text` at `x` on the bottom row, which is the row the scroll added.
    /// Where the list appended that row itself (a row left the hot cap), it
    /// is empty, clustered and has no view, so the run goes straight into
    /// it, without finding it again or checking it against a previous cell.
    /// `None`: the scroll declined, and nothing changed. `Some(written)`:
    /// it scrolled; when the run was not written, the caller writes it as
    /// it would have.
    pub(crate) fn flood_scroll_line_with_run(
        &mut self,
        plan: &FloodScroll,
        seqno: SequenceNo,
        bidi_mode: &BidiMode,
        x: usize,
        text: &[u8],
        pen: &native::FloodPen,
    ) -> Option<bool> {
        let rows_before = self.lines.len();
        if !self.flood_scroll_line(plan, seqno, bidi_mode) {
            return None;
        }
        // `page_scroll_up_line_within` built the row itself below the cap.
        if rows_before < plan.max_allowed {
            return Some(false);
        }
        debug_assert_eq!(
            self.phys_row(self.physical_rows as VisibleRowIndex - 1),
            self.lines.len() - 1
        );
        let written = self
            .lines
            .page_mut()
            .and_then(PageRows::fresh_tail_row_mut)
            .is_some_and(|(page, row)| {
                native::append_ascii_run_to_fresh_row(page, row, x, text, pen, seqno)
            });
        if written {
            self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        }
        Some(written)
    }

    pub fn scroll_up_within_margins(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        left_and_right_margins: &Range<usize>,
        num_rows: usize,
        seqno: SequenceNo,
        blank_attr: CellAttributes,
        bidi_mode: BidiMode,
    ) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        log::debug!(
            target: "frankenterm_term::screen::scroll",
            "scroll_up_within_margins region:{:?} margins:{:?} rows={}",
            scroll_region,
            left_and_right_margins,
            num_rows
        );

        if left_and_right_margins.start == 0 && left_and_right_margins.end == self.physical_cols {
            return self.scroll_up(scroll_region, num_rows, seqno, blank_attr, bidi_mode);
        }

        // Need to do the slower, more complex left and right bounded scroll
        let phys_scroll = self.phys_range(scroll_region);

        // The scroll is really a copy + a clear operation
        let region_height = phys_scroll.end - phys_scroll.start;
        let num_rows = num_rows.min(region_height);
        let rows_to_copy = region_height - num_rows;

        if rows_to_copy > 0 {
            for dest_row in phys_scroll.start..phys_scroll.start + rows_to_copy {
                let src_row = dest_row + num_rows;
                self.copy_margin_band(
                    src_row,
                    dest_row,
                    left_and_right_margins,
                    &blank_attr,
                    seqno,
                );
            }
        }

        // and blank out rows at the bottom
        for n in phys_scroll.start + rows_to_copy..phys_scroll.end {
            self.blank_margin_band(n, left_and_right_margins, &blank_attr, seqno);
        }
    }

    /// One row of the scroll within left and right margins: the band
    /// `margins` of row `src` copied raw into row `dest`, and the rest of
    /// the destination's band erased with `blank_attr`. On page-engine rows
    /// natively (ft-yccm0.3.3.4).
    fn copy_margin_band(
        &mut self,
        src: PhysRowIndex,
        dest: PhysRowIndex,
        margins: &Range<usize>,
        blank_attr: &CellAttributes,
        seqno: SequenceNo,
    ) {
        // Copy the source cells first
        let cells = match self.page_row(src) {
            Some((page, row)) => native::take_band(page, row, margins.clone()),
            None => self.lines[src]
                .cells_mut()
                .iter()
                .skip(margins.start)
                .take(margins.end - margins.start)
                .cloned()
                .collect::<Vec<_>>(),
        };

        // and place them into the dest
        if let Some((page, row)) = self.page_row(dest) {
            if native::put_band(
                page,
                row,
                margins.start,
                &cells,
                margins.end,
                blank_attr,
                seqno,
            ) {
                return;
            }
        }
        let dest_row = self.line_mut(dest);
        dest_row.update_last_change_seqno(seqno);
        let dest_range = margins.start..margins.start + cells.len();
        if dest_row.len() < dest_range.end {
            dest_row.resize(dest_range.end, seqno);
        }

        let tail_range = dest_range.end..margins.end;

        for (src_cell, dest_cell) in cells.into_iter().zip(&mut dest_row.cells_mut()[dest_range]) {
            *dest_cell = src_cell.clone();
        }

        dest_row.fill_range(
            tail_range,
            &Cell::blank_with_attrs(blank_attr.clone()),
            seqno,
        );
    }

    /// A row the scroll within left and right margins vacates: its stored
    /// cells in the band `margins` become blanks with `blank_attr`. On
    /// page-engine rows natively (ft-yccm0.3.3.4).
    fn blank_margin_band(
        &mut self,
        n: PhysRowIndex,
        margins: &Range<usize>,
        blank_attr: &CellAttributes,
        seqno: SequenceNo,
    ) {
        if let Some((page, row)) = self.page_row(n) {
            native::blank_band(page, row, margins.clone(), blank_attr, seqno);
            return;
        }
        let dest_row = self.line_mut(n);
        dest_row.update_last_change_seqno(seqno);
        for cell in dest_row
            .cells_mut()
            .iter_mut()
            .skip(margins.start)
            .take(margins.end - margins.start)
        {
            *cell = Cell::blank_with_attrs(blank_attr.clone());
        }
    }

    /// ```text
    /// ---------
    /// |
    /// |--- top
    /// |
    /// |--- bottom
    /// ```
    ///
    /// scroll the region up by num_rows.  Any rows that would be scrolled
    /// beyond the top get removed from the screen.
    /// In other words, we remove (top..top+num_rows) and then insert num_rows
    /// at bottom.
    /// If the top of the region is the top of the visible display, rather than
    /// removing the lines we let them go into the scrollback.
    pub fn scroll_up(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        num_rows: usize,
        seqno: SequenceNo,
        blank_attr: CellAttributes,
        bidi_mode: BidiMode,
    ) {
        if self.page_scroll_up(scroll_region, num_rows, seqno, &blank_attr, bidi_mode) {
            return;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let phys_scroll = self.phys_range(scroll_region);
        let num_rows = num_rows.min(phys_scroll.end - phys_scroll.start);
        let scrollback_ok = scroll_region.start == 0 && self.allow_scrollback;
        let insert_at_end = scroll_region.end as usize == self.physical_rows;
        if num_rows != 0 && (!scrollback_ok || !insert_at_end) {
            self.invalidate_coordinate_witnesses();
        }

        debug!(
            target: "frankenterm_term::screen::scroll",
            "scroll_up {:?} num_rows={} phys_scroll={:?}",
            scroll_region, num_rows, phys_scroll
        );
        // Invalidate the lines that will move before they move so that
        // the indices of the lines are stable (we may remove lines below)
        // We only need invalidate if the StableRowIndex of the row would be
        // changed by the scroll operation.  For normal newline at the bottom
        // of the screen based scrolling, the StableRowIndex does not change,
        // so we use the scroll region bounds to gate the invalidation.
        if !scrollback_ok {
            for y in phys_scroll.clone() {
                self.line_mut(y).update_last_change_seqno(seqno);
            }
        }

        // if we're going to remove lines due to lack of scrollback capacity,
        // remember how many so that we can adjust our insertion point later.
        let lines_removed = if !scrollback_ok {
            // No scrollback available for these;
            // Remove the scrolled lines
            num_rows
        } else {
            // A replay's model has no tier, so its hot size is the whole
            // retention, which restore requires to equal the live terminal's.
            // A row it lets go is one the live terminal would have dropped,
            // and a failed replay leaves the checkpoint and the journal to
            // replay from. Holding every row made one chatty pane's restore
            // fail at the checkpoint limits, and with it the whole mux's.
            let max_allowed = self.physical_rows + self.hot_scrollback_size();
            if self.lines.len() + num_rows >= max_allowed {
                (self.lines.len() + num_rows) - max_allowed
            } else {
                0
            }
        };

        if scroll_region.start == 0 && scrollback_compression_enabled() {
            for y in self.phys_range(&(0..num_rows as VisibleRowIndex)) {
                self.line_mut(y).compress_for_scrollback();
            }
        }

        let remove_idx = if scroll_region.start == 0 {
            0
        } else {
            phys_scroll.start
        };

        let default_blank = CellAttributes::blank();
        // To avoid thrashing the heap, prefer to move lines that were
        // scrolled off the top and re-use them at the bottom.
        let to_move = lines_removed.min(num_rows);
        let mut removed_from_top = 0usize;
        let mut spill_blocked = false;
        let mut lines_moved = 0usize;
        let (to_remove, to_add) = {
            for _ in 0..to_move {
                let mut line = match self.lines.remove(remove_idx) {
                    Some(line) => line,
                    None => break,
                };
                if remove_idx == 0 && scrollback_ok {
                    let stable_row = self.stable_row_index_for_removed_top(removed_from_top);
                    if !self.record_scrollback_spill(stable_row, &line, seqno) {
                        self.lines.insert(remove_idx, line);
                        spill_blocked = true;
                        if self
                            .config
                            .scrollback_spill_sink()
                            .is_some_and(|sink| !sink.requires_scrollback_flush())
                        {
                            warn!(
                                "cold scrollback persistence failed at stable row {}; retaining the row in memory",
                                stable_row
                            );
                        }
                        break;
                    }
                    removed_from_top = removed_from_top.saturating_add(1);
                }
                let line = if default_blank == blank_attr {
                    line.recycle_as_new(seqno)
                } else {
                    // Make the line like a new one of the appropriate width
                    line.resize_and_clear(self.physical_cols, seqno, blank_attr.clone());
                    line.update_last_change_seqno(seqno);
                    line
                };
                if insert_at_end {
                    self.lines.push_back(line);
                } else {
                    self.lines.insert(phys_scroll.end.saturating_sub(1), line);
                }
                lines_moved = lines_moved.saturating_add(1);
            }
            // We may still have some lines to add at the bottom, so
            // return revised counts for remove/add
            (
                if spill_blocked {
                    0
                } else {
                    lines_removed.saturating_sub(lines_moved)
                },
                num_rows.saturating_sub(lines_moved),
            )
        };

        // Perform the removal
        for _ in 0..to_remove {
            if let Some(removed) = self.lines.remove(remove_idx) {
                if remove_idx == 0 && scrollback_ok {
                    let stable_row = self.stable_row_index_for_removed_top(removed_from_top);
                    let rows_left = self.lines.len();
                    if !self.record_scrollback_spill_leaving(stable_row, &removed, seqno, rows_left)
                    {
                        self.lines.insert(remove_idx, removed);
                        if self
                            .config
                            .scrollback_spill_sink()
                            .is_some_and(|sink| !sink.requires_scrollback_flush())
                        {
                            warn!(
                                "cold scrollback persistence failed at stable row {}; retaining the row in memory",
                                stable_row
                            );
                        }
                        break;
                    }
                    removed_from_top = removed_from_top.saturating_add(1);
                }
            }
        }

        if remove_idx == 0 && scrollback_ok {
            self.advance_stable_row_index_offset(removed_from_top);
            self.raise_recovery_boundary_to_oldest_row();
        }

        for _ in 0..to_add {
            let mut line = if default_blank == blank_attr {
                Line::new(seqno)
            } else {
                Line::with_width_and_cell(
                    self.physical_cols,
                    Cell::blank_with_attrs(blank_attr.clone()),
                    seqno,
                )
            };
            bidi_mode.apply_to_line(&mut line, seqno);
            if insert_at_end {
                self.lines.push_back(line);
            } else {
                self.lines.insert(phys_scroll.end, line);
            }
        }

        // If we have invalidated the StableRowIndex, mark all subsequent lines as dirty
        if to_remove > 0 || (to_add > 0 && !insert_at_end) {
            for y in self.phys_range(&(scroll_region.end..self.physical_rows as VisibleRowIndex)) {
                self.line_mut(y).update_last_change_seqno(seqno);
            }
        }

        // Reclaim excess VecDeque capacity after bulk removal.
        // Only shrink when capacity exceeds 2x the actual length to avoid
        // thrashing on every scroll-off. This prevents the ring buffer from
        // retaining peak capacity indefinitely in long-lived sessions.
        if lines_removed > 0 {
            let cap = self.lines.capacity();
            let len = self.lines.len();
            if cap > 1024 && cap > len * 2 {
                self.lines.shrink_to_fit();
            }
        }
    }

    /// Legacy [`Self::scroll_up`] on page-engine rows (ft-yccm0.3.3.4), with
    /// the page list doing the moving (ADR D5):
    /// - the full-screen scroll appends rows;
    /// - a region with top margin 0 appends them too and then rotates its
    ///   footer down;
    /// - any other region, and the alternate screen, rotates its rows.
    ///
    /// Everything else is legacy's: rows entering scrollback are compressed,
    /// rows leaving the hot cap are offered to the cold sink one at a time
    /// (a refusal keeps the row), the stable offset advances by the rows
    /// admitted, new rows are built the same way (the reused ones without the
    /// bidi mode), and the footer is dirtied in the same cases.
    ///
    /// Returns false, having changed nothing, for legacy rows and when more
    /// rows would leave than are retained; the legacy code then runs.
    fn page_scroll_up(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        num_rows: usize,
        seqno: SequenceNo,
        blank_attr: &CellAttributes,
        bidi_mode: BidiMode,
    ) -> bool {
        if self.lines.page().is_none() {
            return false;
        }
        if num_rows == 1
            && self.physical_rows > 0
            && scroll_region.start == 0
            && scroll_region.end as usize == self.physical_rows
            && self.allow_scrollback
            && self.recovery_scrollback.is_none()
            && !self.scrollback_policy.tier.enabled
        {
            let custom_blank = (*blank_attr != CellAttributes::blank()).then_some(blank_attr);
            return self.page_scroll_up_line(seqno, custom_blank, &bidi_mode);
        }
        let phys_scroll = self.phys_range(scroll_region);
        let num_rows = num_rows.min(phys_scroll.end - phys_scroll.start);
        let scrollback_ok = scroll_region.start == 0 && self.allow_scrollback;
        let insert_at_end = scroll_region.end as usize == self.physical_rows;
        let max_allowed = self.physical_rows + self.hot_scrollback_size();
        let lines_removed = if !scrollback_ok {
            num_rows
        } else if self.recovery_scrollback.is_some() {
            0
        } else {
            (self.lines.len() + num_rows).saturating_sub(max_allowed)
        };
        if scrollback_ok && lines_removed > self.lines.len() {
            return false;
        }

        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        if num_rows != 0 && (!scrollback_ok || !insert_at_end) {
            self.invalidate_coordinate_witnesses();
        }
        if !scrollback_ok {
            for index in phys_scroll.clone() {
                self.touch_phys_row(index, seqno);
            }
        }
        if scroll_region.start == 0 && scrollback_compression_enabled() {
            for index in self.phys_range(&(0..num_rows as VisibleRowIndex)) {
                self.page_compress_for_scrollback(index);
            }
        }
        let cols = self.physical_cols;

        if !scrollback_ok {
            // No scrollback: the region's top rows are reused at its bottom,
            // as legacy's eviction path reuses them, without the bidi mode.
            let rows = self.lines.page_mut().expect("page rows");
            rows.rotate_up(phys_scroll.clone(), num_rows, seqno);
            for index in phys_scroll.end - num_rows..phys_scroll.end {
                if let Some((page, row)) = rows.page_row(index) {
                    native::new_row(page, row, cols, blank_attr, None, seqno);
                }
            }
            return true;
        }

        // Rows leaving the hot cap are offered to the sink, oldest first.
        let reads_spill = self.allow_scrollback
            && self.hot_scrollback_size() != 0
            && self.scrollback_policy.tier.enabled;
        let mut admitted = 0;
        let mut refused = false;
        for removed_from_top in 0..lines_removed {
            if reads_spill {
                let stable_row = self.stable_row_index_for_removed_top(removed_from_top);
                let accepted = if self.cold_sink_retention_rows() > 0 {
                    let line = self.lines[removed_from_top].clone();
                    // Rows are trimmed only after this loop: count the ones
                    // already admitted and the rows the scroll appends.
                    let rows_left = self
                        .lines
                        .len()
                        .saturating_sub(removed_from_top + 1)
                        .saturating_add(num_rows);
                    self.record_scrollback_spill_leaving(stable_row, &line, seqno, rows_left)
                } else {
                    // Without a cold sink only the row's length is read.
                    let len = self
                        .lines
                        .page()
                        .map_or(0, |rows| rows.row_len(removed_from_top));
                    self.record_warm_spill(Self::estimate_row_bytes(len), seqno);
                    true
                };
                if !accepted {
                    refused = true;
                    break;
                }
            }
            admitted += 1;
        }
        // As in legacy scroll_up: only a store that writes synchronously
        // failed. A deferred store refuses while its queue is full, and a
        // pane without a store refuses rows it keeps by design (ft-qvt9l).
        if refused
            && self
                .config
                .scrollback_spill_sink()
                .is_some_and(|sink| !sink.requires_scrollback_flush())
        {
            warn!(
                "cold scrollback persistence failed at stable row {}; retaining the row in memory",
                self.stable_row_index_for_removed_top(admitted)
            );
        }

        let hold = self.recovery_scrollback.is_some();
        let footer = self.physical_rows - scroll_region.end as usize;
        let rows = self.lines.page_mut().expect("page rows");
        rows.set_hot_cap(max_allowed);
        // A new row under the default blank needs only legacy's clustered
        // storage form from `native::new_row`; the list sets it as it appends
        // the row, so the loop below looks that row up only for a bidi mode.
        let appended_flags = if insert_at_end && *blank_attr == CellAttributes::blank() {
            crate::pagegrid::RowHeader::LEGACY_FORM_C
        } else {
            0
        };
        let scrolled = if insert_at_end {
            rows.scroll_with_row_flags(num_rows, seqno, hold, admitted, appended_flags)
        } else {
            rows.scroll_above_footer(num_rows, footer, seqno, hold, admitted)
        };
        debug_assert_eq!(scrolled.trimmed, admitted);
        self.advance_stable_row_index_offset(admitted);

        // Legacy reuses an evicted row for each of the first rows it adds,
        // and builds the rest new, with the bidi mode.
        let to_move = lines_removed.min(num_rows);
        let lines_moved = admitted.min(to_move);
        let spill_blocked = refused && admitted < to_move;
        let to_remove = if spill_blocked {
            0
        } else {
            lines_removed - lines_moved
        };
        let to_add = num_rows - lines_moved;
        let first_new = self.lines.len() - footer - num_rows;
        for added in 0..num_rows {
            let bidi = (added >= lines_moved).then_some(&bidi_mode);
            if appended_flags != 0 && bidi.is_none() {
                continue;
            }
            if let Some((page, row)) = self.page_row(first_new + added) {
                native::new_row(page, row, cols, blank_attr, bidi, seqno);
            }
        }

        if to_remove > 0 || (to_add > 0 && !insert_at_end) {
            for index in
                self.phys_range(&(scroll_region.end..self.physical_rows as VisibleRowIndex))
            {
                self.touch_phys_row(index, seqno);
            }
        }
        true
    }

    /// [`Self::page_scroll_up`] of one row of the full screen with
    /// scrollback, no recovery hold and no warm tier: the line feed at the
    /// bottom of the screen, once per line of a `cat` flood (ft-yccm0.3.2.6).
    /// It runs the general path's steps for exactly those arguments (the row
    /// entering scrollback compressed, at most one row leaving the hot cap
    /// with nothing read back for a spill, one row appended, and built as
    /// the general path builds it) without the general path's region
    /// arithmetic, which was a quarter of a line feed's cost. `custom_blank`
    /// is the new row's blank unless it is the default one, which the line
    /// feed path knows without comparing attributes (a tenth of this
    /// function's cost).
    fn page_scroll_up_line(
        &mut self,
        seqno: SequenceNo,
        custom_blank: Option<&CellAttributes>,
        bidi_mode: &BidiMode,
    ) -> bool {
        let max_allowed = self.physical_rows + self.hot_scrollback_size();
        self.page_scroll_up_line_within(
            seqno,
            custom_blank,
            bidi_mode,
            max_allowed,
            scrollback_compression_enabled(),
        )
    }

    /// [`Self::page_scroll_up_line`] with the rows the screen keeps
    /// (`max_allowed`) and whether rows entering scrollback are compressed
    /// given, as a line-feed flood derives them once (ft-wd6cy).
    fn page_scroll_up_line_within(
        &mut self,
        seqno: SequenceNo,
        custom_blank: Option<&CellAttributes>,
        bidi_mode: &BidiMode,
        max_allowed: usize,
        compress: bool,
    ) -> bool {
        let lines_removed = (self.lines.len() + 1).saturating_sub(max_allowed);
        if lines_removed > self.lines.len() {
            return false;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        if compress {
            for index in self.phys_range(&(0..1)) {
                self.page_compress_for_scrollback(index);
            }
        }
        // Without a warm tier no row is offered to a sink: each one leaving
        // the hot cap is admitted.
        let admitted = lines_removed;
        // Under the default blank the list appends the row in legacy's
        // clustered form, all `native::new_row` would give it.
        let default_blank = custom_blank.is_none();
        let rows = self.lines.page_mut().expect("page rows");
        rows.set_hot_cap(max_allowed);
        // Every row leaving the cap is admitted, so the list's own count
        // of them is `admitted`.
        let scrolled = rows.scroll_line(
            seqno,
            if default_blank {
                crate::pagegrid::RowHeader::LEGACY_FORM_C
            } else {
                0
            },
        );
        debug_assert_eq!(scrolled.trimmed, admitted);
        self.advance_stable_row_index_offset(admitted);
        // A row that replaced one leaving the cap is legacy's reused row,
        // which keeps no bidi mode; a row added below the cap is built new,
        // with it. The region ends at the screen's bottom: no footer moves.
        let bidi = (lines_removed == 0).then_some(bidi_mode);
        if !default_blank || bidi.is_some() {
            self.build_scrolled_in_row(custom_blank, bidi, seqno);
        }
        true
    }

    /// [`Self::page_scroll_up_line`]'s new row under a custom blank, or below
    /// the hot cap: built as the general path builds it. Out of line: once
    /// scrollback is full under the default pen, neither happens.
    #[cold]
    #[inline(never)]
    fn build_scrolled_in_row(
        &mut self,
        custom_blank: Option<&CellAttributes>,
        bidi: Option<&BidiMode>,
        seqno: SequenceNo,
    ) {
        let default_blank = CellAttributes::blank();
        let blank_attr = custom_blank.unwrap_or(&default_blank);
        let cols = self.physical_cols;
        let first_new = self.lines.len() - 1;
        if let Some((page, row)) = self.page_row(first_new) {
            native::new_row(page, row, cols, blank_attr, bidi, seqno);
        }
    }

    /// Legacy [`Self::scroll_down`] on page-engine rows (ft-yccm0.3.3.4): the
    /// region's bottom rows are cleared and move to its top as new rows, and
    /// the rows they pass are dirtied. Returns false for legacy rows.
    fn page_scroll_down(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        num_rows: usize,
        seqno: SequenceNo,
        blank_attr: &CellAttributes,
        bidi_mode: BidiMode,
    ) -> bool {
        if self.lines.page().is_none() {
            return false;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        let phys_scroll = self.phys_range(scroll_region);
        let num_rows = num_rows.min(phys_scroll.end.saturating_sub(phys_scroll.start));
        if num_rows != 0 {
            self.invalidate_coordinate_witnesses();
        }
        let middle = phys_scroll.end.saturating_sub(num_rows);
        for index in phys_scroll.start..middle {
            self.touch_phys_row(index, seqno);
        }
        let cols = self.physical_cols;
        let rows = self.lines.page_mut().expect("page rows");
        rows.rotate_down(phys_scroll.clone(), num_rows, seqno);
        for index in phys_scroll.start..phys_scroll.start + num_rows {
            if let Some((page, row)) = rows.page_row(index) {
                native::new_row(page, row, cols, blank_attr, Some(&bidi_mode), seqno);
            }
        }
        true
    }

    /// `Line::compress_for_scrollback` on row `index`, natively when the
    /// page-engine row allows it.
    /// Legacy's `compress_for_scrollback` on the page-engine row about to
    /// enter scrollback. A row a legacy edit left in its view is that view,
    /// compressed in place as legacy does. A page row is compressed lazily,
    /// when its view is built (`PageRows::build_view`): nothing writes a
    /// scrollback row, so the view built later is the `Line` legacy holds,
    /// and the rows nobody reads (most of a flood) never pay for the
    /// segmentation check, about a third of a unicode flood's ingest. A view
    /// cached while the row was visible is dropped, so the next read builds
    /// the compressed one.
    fn page_compress_for_scrollback(&mut self, index: PhysRowIndex) {
        if let Some(rows) = self.lines.page_mut() {
            if !rows.is_edited(index) {
                rows.drop_view(index);
                return;
            }
        }
        self.lines[index].compress_for_scrollback();
    }

    pub fn erase_scrollback(&mut self) -> Result<(), ScrollbackSpillError> {
        let len = self.lines.len();
        let to_clear = len.saturating_sub(self.physical_rows);
        let recovery_boundary_after_clear = if self.recovery_scrollback.is_some() {
            let new_oldest = self
                .stable_row_index_offset
                .checked_add(to_clear)
                .ok_or(ScrollbackSpillError::ArithmeticOverflow("stable_row_range"))?;
            Some(
                StableRowIndex::try_from(new_oldest)
                    .map_err(|_| ScrollbackSpillError::ArithmeticOverflow("stable_row_range"))?,
            )
        } else {
            None
        };
        // The durable logical clear is the commit point. Keep every hot row and
        // all accounting untouched when it fails so callers can retry without
        // having created a split-brain history between memory and the sink.
        let next_coordinate_identity = ScreenCoordinateIdentity::default();
        let next_layout_identity = ScreenLayoutIdentity::default();
        if let Some(sink) = self.config.scrollback_spill_sink() {
            let _commit = sink.clear_scrollback()?;
        }
        self.coordinate_identity = next_coordinate_identity;
        self.layout_identity = next_layout_identity;
        #[cfg(feature = "use_serde")]
        {
            self.cold_row_fragments = None;
            self.cold_source_observation = None;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ScrollbackErase, None);
        self.lines.discard_prefix(to_clear);
        if self.allow_scrollback {
            self.advance_stable_row_index_offset(to_clear);
        }
        if let (Some(recovery), Some(boundary)) = (
            self.recovery_scrollback.as_mut(),
            recovery_boundary_after_clear,
        ) {
            recovery.original_cold_prefix_newest_exclusive = boundary;
            recovery.cleared_since_checkpoint = true;
        }
        self.scrollback_tiering.reset();
        self.cold_scrollback_worker.reset();
        // Reclaim memory from the VecDeque after bulk removal.
        // Without this, the ring buffer retains capacity for the
        // evicted scrollback lines indefinitely.
        self.lines.shrink_to_fit();
        Ok(())
    }

    /// Drops, now rather than on the next scroll, the oldest history rows
    /// beyond the installed scrollback policy: the rows the next line feed
    /// would drop, with stable row indices advancing as scrolling advances
    /// them. A terminal that shrinks its history to fit a larger grid must be
    /// within its memory budget when the resize returns. Only plain in-memory
    /// history is trimmed; tiered, spilled and recovery history has somewhere
    /// to go and is left to scrolling. Returns the number of rows dropped.
    pub(crate) fn trim_scrollback_to_policy(&mut self, seqno: SequenceNo) -> usize {
        if !self.allow_scrollback
            || self.recovery_scrollback.is_some()
            || self.scrollback_policy.tier.enabled
            || self.config.scrollback_spill_sink().is_some()
        {
            return 0;
        }
        let limit = self
            .physical_rows
            .saturating_add(self.hot_scrollback_size());
        let excess = self.lines.len().saturating_sub(limit);
        if excess == 0 {
            return 0;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        self.lines.discard_prefix(excess);
        self.advance_stable_row_index_offset(excess);
        self.lines.shrink_to_fit();
        excess
    }

    /// ```text
    /// ---------
    /// |
    /// |--- top
    /// |
    /// |--- bottom
    /// ```
    ///
    /// scroll the region down by num_rows.  Any rows that would be scrolled
    /// beyond the bottom get removed from the screen.
    /// In other words, we remove (bottom-num_rows..bottom) and then insert
    /// num_rows at scroll_top.
    pub fn scroll_down(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        num_rows: usize,
        seqno: SequenceNo,
        blank_attr: CellAttributes,
        bidi_mode: BidiMode,
    ) {
        if self.page_scroll_down(scroll_region, num_rows, seqno, &blank_attr, bidi_mode) {
            return;
        }
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        debug!("scroll_down {:?} {}", scroll_region, num_rows);
        let phys_scroll = self.phys_range(scroll_region);
        let num_rows = num_rows.min(phys_scroll.end.saturating_sub(phys_scroll.start));
        if num_rows != 0 {
            self.invalidate_coordinate_witnesses();
        }

        let middle = phys_scroll.end.saturating_sub(num_rows);

        // dirty the rows in the region
        for y in phys_scroll.start..middle {
            self.line_mut(y).update_last_change_seqno(seqno);
        }

        for _ in 0..num_rows {
            self.lines.remove(middle);
        }

        let default_blank = CellAttributes::blank();

        for _ in 0..num_rows {
            let mut line = if blank_attr == default_blank {
                Line::new(seqno)
            } else {
                Line::with_width_and_cell(
                    self.physical_cols,
                    Cell::blank_with_attrs(blank_attr.clone()),
                    seqno,
                )
            };
            bidi_mode.apply_to_line(&mut line, seqno);
            self.lines.insert(phys_scroll.start, line);
        }
    }

    pub fn scroll_down_within_margins(
        &mut self,
        scroll_region: &Range<VisibleRowIndex>,
        left_and_right_margins: &Range<usize>,
        num_rows: usize,
        seqno: SequenceNo,
        blank_attr: CellAttributes,
        bidi_mode: BidiMode,
    ) {
        self.invalidate_last_good_frame(LastGoodFrameTransition::ContentMutation, Some(seqno));
        if left_and_right_margins.start == 0 && left_and_right_margins.end == self.physical_cols {
            return self.scroll_down(scroll_region, num_rows, seqno, blank_attr, bidi_mode);
        }

        // Need to do the slower, more complex left and right bounded scroll
        let phys_scroll = self.phys_range(scroll_region);

        // The scroll is really a copy + a clear operation
        let region_height = phys_scroll.end - phys_scroll.start;
        let num_rows = num_rows.min(region_height);
        let rows_to_copy = region_height - num_rows;

        if rows_to_copy > 0 {
            for src_row in (phys_scroll.start..phys_scroll.start + rows_to_copy).rev() {
                let dest_row = src_row + num_rows;
                self.copy_margin_band(
                    src_row,
                    dest_row,
                    left_and_right_margins,
                    &blank_attr,
                    seqno,
                );
            }
        }

        // and blank out rows at the top
        for n in phys_scroll.start..phys_scroll.start + num_rows {
            self.blank_margin_band(n, left_and_right_margins, &blank_attr, seqno);
        }
    }

    pub fn lines_in_phys_range(&self, phys_range: Range<PhysRowIndex>) -> Vec<Line> {
        self.lines
            .iter()
            .skip(phys_range.start)
            .take(phys_range.end - phys_range.start)
            .cloned()
            .collect()
    }

    pub fn lines_in_stable_range(
        &mut self,
        stable_range: Range<StableRowIndex>,
    ) -> (StableRowIndex, Vec<Line>) {
        if stable_range.start >= stable_range.end {
            return (stable_range.start, Vec::new());
        }

        #[cfg(feature = "use_serde")]
        if stable_range.start < self.phys_to_stable_row_index(0)
            && self.cold_visual_layout.as_ref().is_some_and(|layout| {
                self.matches_coordinate_witness(&layout.witness)
                    && layout.resident_frontier < self.phys_to_stable_row_index(0)
                    && (!layout.stored_physical()
                        || matches!(
                            layout.kind,
                            ColdVisualLayoutKind::StoredPhysical { open_tail: true }
                        ))
            })
        {
            // A spill can shift the canonical origin and extend its last
            // logical group. Rejecting the old map then falling back to raw
            // source rows would mix coordinate systems. Resolve the complete
            // request through the same bounded reader used off-lock instead.
            // Do not publish here: the caller owns layout sequence authority.
            let read = self
                .capture_line_read(stable_range.clone())
                .and_then(|mut read| {
                    read.wait_for_shared_geometry = false;
                    read.hydrate(|| false)
                });
            return match read {
                Ok(read) if self.validates_line_read(&read) => {
                    (read.first_row(), read.lines().cloned().collect())
                }
                _ => (stable_range.start, Vec::new()),
            };
        }

        let requested_len = stable_range.end.saturating_sub(stable_range.start) as usize;
        let sink = self.config.scrollback_spill_sink();
        // This is the synchronous semantic API, not the paint/dimensions
        // probe. Metadata contention must not silently rebase persisted text
        // onto the resident frontier.
        let source_oldest = sink
            .as_ref()
            .and_then(|sink| sink.oldest_scrollback_row())
            .unwrap_or_else(|| self.phys_to_stable_row_index(0))
            .min(self.phys_to_stable_row_index(0));
        #[cfg(feature = "use_serde")]
        let interval = if self.cold_visual_layout.is_some() || self.cold_row_fragments.is_some() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match sink
                    .as_ref()
                    .map(|sink| sink.try_capture_scrollback_interval())
                {
                    Some(crate::config::ScrollbackIntervalCapture::Ready(now)) => break Some(now),
                    Some(crate::config::ScrollbackIntervalCapture::Busy)
                        if std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    _ => return (stable_range.start, Vec::new()),
                }
            }
        } else {
            None
        };
        #[cfg(feature = "use_serde")]
        let layout = self
            .cold_visual_layout
            .as_ref()
            .filter(|layout| {
                self.matches_coordinate_witness(&layout.witness)
                    && layout.resident_frontier <= self.phys_to_stable_row_index(0)
                    && interval.as_ref().is_some_and(|now| {
                        now.rows()
                            .is_some_and(|rows| rows.start == layout.source.start)
                            && now.retains(&layout.interval, layout.source.clone())
                    })
            })
            .cloned();
        #[cfg(feature = "use_serde")]
        let oldest = layout
            .as_ref()
            .map_or(source_oldest, |layout| layout.visual.start);
        #[cfg(not(feature = "use_serde"))]
        let oldest = source_oldest;
        let newest_exclusive = self.phys_to_stable_row_index(self.lines.len());
        if oldest >= newest_exclusive {
            return (newest_exclusive, Vec::new());
        }

        let available_len = usize::try_from(newest_exclusive.saturating_sub(oldest)).unwrap_or(0);
        let resolved_len = requested_len.min(available_len);
        let mut first = stable_range.start.max(oldest);
        if stable_range.end > newest_exclusive {
            first = newest_exclusive.saturating_sub(resolved_len as StableRowIndex);
        }
        first = first.max(oldest);

        #[cfg(feature = "use_serde")]
        if let (Some(fragments), Some(sink)) = (&self.cold_row_fragments, &sink) {
            if !interval
                .as_ref()
                .is_some_and(|now| Self::fragments_match_interval(fragments, sink, now))
            {
                return (first, Vec::new());
            }
        }
        let mut lines = Vec::with_capacity(resolved_len);
        let end = first + resolved_len as StableRowIndex;
        let mut stable_row = first;
        // Share one bounded authenticated batch across adjacent logical groups.
        // A group is often only one or two source rows; restarting the sink
        // for every group repeats its filesystem and key authority checks.
        #[cfg(feature = "use_serde")]
        let mut cold_batch = Vec::new().into_iter();
        #[cfg(feature = "use_serde")]
        let mut cold_batch_next = 0;
        while stable_row < end {
            if let Some(phys) = self.stable_row_to_phys(stable_row) {
                if let Some(line) = self.lines.get(phys) {
                    lines.push(line.clone());
                    stable_row += 1;
                } else {
                    break;
                }
                continue;
            }

            let Some(sink) = sink.as_ref() else {
                break;
            };
            #[cfg(feature = "use_serde")]
            if let Some(layout) = layout
                .as_ref()
                .filter(|layout| !layout.stored_physical() && layout.visual.contains(&stable_row))
            {
                let group_index = layout
                    .groups
                    .partition_point(|(_, visual)| visual.end <= stable_row);
                let Some((source, visual)) = layout.groups.get(group_index) else {
                    break;
                };
                if !visual.contains(&stable_row) {
                    break;
                }
                let mut source_row = source.start;
                let mut logical: Option<Line> = None;
                let mut tail_wrapped = false;
                while source_row < source.end {
                    if cold_batch.len() == 0 {
                        let limit = source_row.saturating_add(32);
                        let mut batch_end = source.end.min(limit);
                        for (next_source, next_visual) in &layout.groups[group_index + 1..] {
                            if batch_end == limit
                                || next_visual.start >= end
                                || next_source.start != batch_end
                            {
                                break;
                            }
                            batch_end = next_source.end.min(limit);
                        }
                        let batch = sink.load_scrollback_lines(source_row..batch_end);
                        if batch.is_empty() || batch.len() > (batch_end - source_row) as usize {
                            return (first, lines);
                        }
                        cold_batch = batch.into_iter();
                        cold_batch_next = source_row;
                    }
                    while source_row < source.end && cold_batch.len() != 0 {
                        if cold_batch_next != source_row {
                            return (first, lines);
                        }
                        let line = cold_batch.next().expect("nonempty cold batch");
                        let mut line = cold_row_with_fragment(
                            self.cold_row_fragments.as_deref(),
                            source_row,
                            line,
                        );
                        tail_wrapped = line.last_cell_was_wrapped();
                        let seqno = line.current_seqno();
                        line.set_last_cell_was_wrapped(false, seqno);
                        if let Some(logical) = &mut logical {
                            let seqno = logical.current_seqno().max(seqno);
                            logical.append_line(line, seqno);
                        } else {
                            logical = Some(line);
                        }
                        source_row += 1;
                        cold_batch_next += 1;
                    }
                }
                let Some(logical) = logical else {
                    break;
                };
                let seqno = logical.current_seqno();
                let Some(wrapped) = Self::wrap_cold_logical_line(
                    logical,
                    self.physical_cols,
                    seqno,
                    self.resize_wrap_policy,
                    tail_wrapped
                        && self.cold_row_fragments.as_ref().is_some_and(|fragments| {
                            fragments.aligned_at(
                                source.end,
                                self.physical_cols,
                                self.dpi,
                                self.resize_wrap_policy,
                            )
                        }),
                    (visual.end - visual.start) as usize,
                ) else {
                    break;
                };
                if wrapped.len() != (visual.end - visual.start) as usize {
                    break;
                }
                let count = (end.min(visual.end) - stable_row) as usize;
                lines.extend(
                    wrapped
                        .into_iter()
                        .skip((stable_row - visual.start) as usize)
                        .take(count),
                );
                stable_row += count as StableRowIndex;
                continue;
            }
            let cold_end = end.min(self.phys_to_stable_row_index(0));
            let batch_end = cold_end.min(stable_row.saturating_add(32));
            let batch = sink.load_scrollback_lines(stable_row..batch_end);
            if batch.is_empty() || batch.len() > (batch_end - stable_row) as usize {
                break;
            }
            for line in batch {
                #[cfg(feature = "use_serde")]
                let line =
                    cold_row_with_fragment(self.cold_row_fragments.as_deref(), stable_row, line);
                lines.push(line);
                stable_row += 1;
            }
        }

        (first, lines)
    }

    pub fn get_changed_stable_rows(
        &self,
        stable_lines: Range<StableRowIndex>,
        seqno: SequenceNo,
    ) -> Vec<StableRowIndex> {
        // Unlike a text fetch, a dirty query must never substitute nearby rows
        // for an unavailable interval. Intersect before stable_range applies
        // its deliberate top/bottom clamping semantics.
        let resident = stable_lines.start.max(self.phys_to_stable_row_index(0))
            ..stable_lines
                .end
                .min(self.phys_to_stable_row_index(self.lines.len()));
        let phys = self.stable_range(&resident);
        let mut set = vec![];
        #[cfg(feature = "use_serde")]
        if self.cold_visual_seqno > seqno {
            if let Some(layout) = self.current_cold_visual_layout() {
                set.extend(
                    stable_lines.start.max(layout.visual.start)
                        ..stable_lines.end.min(layout.visual.end),
                );
            }
        }
        // Damage queries are frequent, including for viewport-only mux
        // updates. Inspect packed metadata directly: iterating legacy views
        // here would allocate and retain every requested PageGrid row.
        for idx in phys {
            if self.lines.row_changed_since(idx, seqno) == Some(true) {
                set.push(self.phys_to_stable_row_index(idx))
            }
        }
        set
    }

    pub fn with_phys_lines<F>(&self, phys_range: Range<PhysRowIndex>, mut func: F)
    where
        F: FnMut(&[&Line]),
    {
        let range = phys_intersection(&(0..self.lines.len()), &phys_range);
        let lines: Vec<&Line> = self.lines.range(range).collect();
        func(&lines)
    }

    pub fn with_phys_lines_mut<F>(&mut self, phys_range: Range<PhysRowIndex>, mut func: F)
    where
        F: FnMut(&mut [&mut Line]),
    {
        let range = phys_intersection(&(0..self.lines.len()), &phys_range);
        let mut lines: Vec<&mut Line> = self.lines.range_mut(range).collect();
        func(&mut lines)
    }

    pub fn for_each_phys_line<F>(&self, mut f: F)
    where
        F: FnMut(usize, &Line),
    {
        for (idx, line) in self.lines.iter().enumerate() {
            f(idx, line);
        }
    }

    pub fn for_each_phys_line_mut<F>(&mut self, mut f: F)
    where
        F: FnMut(usize, &mut Line),
    {
        for (idx, line) in self.lines.iter_mut().enumerate() {
            f(idx, line);
        }
    }

    pub fn for_each_logical_line_in_stable_range_mut<F>(
        &mut self,
        stable_range: Range<StableRowIndex>,
        mut f: F,
    ) where
        F: FnMut(Range<StableRowIndex>, &mut [&mut Line]) -> bool,
    {
        let mut phys_range = self.stable_range(&stable_range);

        // Avoid pathological cases where we have eg: a really long logical line
        // (such as 1.5MB of json) that we previously wrapped.  We don't want to
        // un-wrap, scan, and re-wrap that thing.
        // This is an imperfect length constraint to partially manage the cost.
        const MAX_LOGICAL_LINE_LEN: usize = 1024;

        // Look backwards to find the start of the first logical line
        let mut back_len = 0;
        while phys_range.start > 0 {
            let prior = &mut self.lines[phys_range.start - 1];
            if !prior.last_cell_was_wrapped() {
                break;
            }
            if logical_len_exceeds_limit(back_len, prior.len(), MAX_LOGICAL_LINE_LEN) {
                break;
            }
            back_len = back_len.saturating_add(prior.len());
            phys_range.start -= 1
        }

        let mut phys_row = phys_range.start;
        while phys_row < phys_range.end {
            // Look forwards until we find the end of this logical line
            let mut total_len = 0;
            let mut end_inclusive = phys_row;

            // First pass to measure number of lines
            for idx in phys_row.. {
                if let Some(line) = self.lines.get(idx) {
                    if total_len > 0
                        && logical_len_exceeds_limit(total_len, line.len(), MAX_LOGICAL_LINE_LEN)
                    {
                        break;
                    }
                    end_inclusive = idx;
                    total_len = total_len.saturating_add(line.len());
                    if !line.last_cell_was_wrapped() {
                        break;
                    }
                } else if idx == phys_row {
                    // No more rows exist
                    return;
                } else {
                    break;
                }
            }

            let phys_range = phys_row..end_inclusive + 1;

            let logical_stable_range = self.phys_to_stable_row_index(phys_row)
                ..self.phys_to_stable_row_index(end_inclusive + 1);

            phys_row = end_inclusive + 1;

            if logical_stable_range.end < stable_range.start {
                continue;
            }
            if logical_stable_range.start > stable_range.end {
                break;
            }

            let mut continue_iteration = false;
            self.with_phys_lines_mut(phys_range, |lines| {
                continue_iteration = f(logical_stable_range.clone(), lines);
            });

            if !continue_iteration {
                break;
            }
        }
    }

    pub fn for_each_logical_line_in_stable_range<F>(
        &self,
        stable_range: Range<StableRowIndex>,
        mut f: F,
    ) where
        F: FnMut(Range<StableRowIndex>, &[&Line]) -> bool,
    {
        let mut phys_range = self.stable_range(&stable_range);

        // Avoid pathological cases where we have eg: a really long logical line
        // (such as 1.5MB of json) that we previously wrapped.  We don't want to
        // un-wrap, scan, and re-wrap that thing.
        // This is an imperfect length constraint to partially manage the cost.
        const MAX_LOGICAL_LINE_LEN: usize = 1024;

        // Look backwards to find the start of the first logical line
        let mut back_len = 0;
        while phys_range.start > 0 {
            let prior = &self.lines[phys_range.start - 1];
            if !prior.last_cell_was_wrapped() {
                break;
            }
            if logical_len_exceeds_limit(back_len, prior.len(), MAX_LOGICAL_LINE_LEN) {
                break;
            }
            back_len = back_len.saturating_add(prior.len());
            phys_range.start -= 1
        }

        let mut phys_row = phys_range.start;
        let mut line_vec: Vec<&Line> = vec![];
        while phys_row < phys_range.end {
            // Look forwards until we find the end of this logical line
            let mut total_len = 0;
            let mut end_inclusive = phys_row;
            line_vec.clear();

            for idx in phys_row.. {
                if let Some(line) = self.lines.get(idx) {
                    if total_len > 0
                        && logical_len_exceeds_limit(total_len, line.len(), MAX_LOGICAL_LINE_LEN)
                    {
                        break;
                    }
                    end_inclusive = idx;
                    total_len = total_len.saturating_add(line.len());
                    line_vec.push(line);
                    if !line.last_cell_was_wrapped() {
                        break;
                    }
                } else if idx == phys_row {
                    // No more rows exist
                    return;
                } else {
                    break;
                }
            }

            let logical_stable_range = self.phys_to_stable_row_index(phys_row)
                ..self.phys_to_stable_row_index(end_inclusive + 1);

            phys_row = end_inclusive + 1;

            if logical_stable_range.end < stable_range.start {
                continue;
            }
            if logical_stable_range.start > stable_range.end {
                break;
            }

            let continue_iteration = f(logical_stable_range, &line_vec);

            if !continue_iteration {
                break;
            }
        }
    }
}

fn phys_intersection(r1: &Range<PhysRowIndex>, r2: &Range<PhysRowIndex>) -> Range<PhysRowIndex> {
    let start = r1.start.max(r2.start);
    let end = r1.end.min(r2.end);
    if end > start {
        start..end
    } else {
        0..0
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::color::ColorPalette;
    use crate::config::ScrollbackSpillSink;
    use frankenterm_bidi::ParagraphDirectionHint;
    use frankenterm_cell::{Cell, CellAttributes};
    use frankenterm_surface::{CursorShape, CursorVisibility};

    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// ft-yccm0.6: the scrollback A/B switches are on unless set to exactly
    /// 0.
    #[test]
    fn scrollback_switches_are_on_unless_set_to_zero() {
        use std::ffi::OsStr;

        assert!(scrollback_switch_on(None));
        assert!(!scrollback_switch_on(Some(OsStr::new("0"))));
        for value in ["1", "", "off", "00"] {
            assert!(scrollback_switch_on(Some(OsStr::new(value))), "{}", value);
        }
    }

    #[test]
    fn logical_len_limit_check_treats_overflow_as_exceeded() {
        assert!(!logical_len_exceeds_limit(10, 5, 20));
        assert!(logical_len_exceeds_limit(10, 11, 20));
        assert!(logical_len_exceeds_limit(usize::MAX, 1, usize::MAX));
    }

    #[derive(Debug, Clone)]
    struct TestTermConfig {
        scrollback: usize,
        scrollback_tier: crate::config::ScrollbackTierConfig,
        cold_sink: Option<Arc<dyn crate::config::ScrollbackSpillSink>>,
        kp_cost_model: MonospaceKpCostModel,
        scorecard_enabled: bool,
        readability_gate: ResizeReadabilityGatePolicy,
        /// `None` keeps the trait's choice (FT_GRID_ENGINE, else legacy).
        grid_engine: Option<GridEngine>,
    }

    impl Default for TestTermConfig {
        fn default() -> Self {
            Self {
                scrollback: 32,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: false,
                    hot_lines: 32,
                    warm_max_bytes: 0,
                },
                cold_sink: None,
                kp_cost_model: MonospaceKpCostModel::terminal_default(),
                scorecard_enabled: false,
                readability_gate: ResizeReadabilityGatePolicy {
                    enabled: false,
                    max_line_badness_delta: 0,
                    max_total_badness_delta: 0,
                    max_fallback_ratio_percent: 100,
                },
                grid_engine: None,
            }
        }
    }

    impl TerminalConfiguration for TestTermConfig {
        fn scrollback_size(&self) -> usize {
            self.scrollback
        }

        fn scrollback_tier_config(&self) -> crate::config::ScrollbackTierConfig {
            self.scrollback_tier
        }

        fn grid_engine(&self) -> GridEngine {
            self.grid_engine.unwrap_or_else(GridEngine::from_env)
        }

        fn scrollback_spill_sink(&self) -> Option<Arc<dyn crate::config::ScrollbackSpillSink>> {
            self.cold_sink.clone()
        }

        fn color_palette(&self) -> ColorPalette {
            ColorPalette::default()
        }

        fn resize_wrap_kp_cost_model(&self) -> MonospaceKpCostModel {
            self.kp_cost_model
        }

        fn resize_wrap_scorecard_enabled(&self) -> bool {
            self.scorecard_enabled
        }

        fn resize_wrap_readability_gate_enabled(&self) -> bool {
            self.readability_gate.enabled
        }

        fn resize_wrap_readability_max_line_badness_delta(&self) -> i64 {
            self.readability_gate.max_line_badness_delta
        }

        fn resize_wrap_readability_max_total_badness_delta(&self) -> i64 {
            self.readability_gate.max_total_badness_delta
        }

        fn resize_wrap_readability_max_fallback_ratio_percent(&self) -> u8 {
            self.readability_gate.max_fallback_ratio_percent
        }
    }

    fn test_size(rows: usize, cols: usize, dpi: u32) -> TerminalSize {
        TerminalSize {
            rows,
            cols,
            pixel_width: cols * 8,
            pixel_height: rows * 16,
            dpi,
        }
    }

    fn test_cursor(x: usize, y: VisibleRowIndex, seqno: SequenceNo) -> CursorPosition {
        CursorPosition {
            x,
            y,
            shape: CursorShape::Default,
            visibility: CursorVisibility::Visible,
            seqno,
        }
    }

    fn bidi_mode() -> BidiMode {
        BidiMode {
            enabled: false,
            hint: ParagraphDirectionHint::LeftToRight,
        }
    }

    fn rtl_bidi_mode() -> BidiMode {
        BidiMode {
            enabled: true,
            hint: ParagraphDirectionHint::RightToLeft,
        }
    }

    fn test_screen_with_config(
        rows: usize,
        cols: usize,
        dpi: u32,
        config: TestTermConfig,
    ) -> Screen {
        let config: Arc<dyn TerminalConfiguration> = Arc::new(config);
        Screen::new(test_size(rows, cols, dpi), &config, true, 0, bidi_mode())
    }

    fn test_screen(rows: usize, cols: usize, dpi: u32) -> Screen {
        test_screen_with_config(rows, cols, dpi, TestTermConfig::default())
    }

    fn test_screen_with_history(engine: GridEngine) -> Screen {
        let mut screen = test_screen_with_config(
            4,
            8,
            96,
            TestTermConfig {
                scrollback: 8,
                grid_engine: Some(engine),
                ..TestTermConfig::default()
            },
        );
        for seqno in 1..=20 {
            screen.scroll_up(&(0..4), 1, seqno, CellAttributes::blank(), bidi_mode());
        }
        screen.touch_all_rows(20);
        assert_eq!(screen.grid_engine(), engine);
        assert!(screen.stable_row_index_offset > 0);
        assert_eq!(screen.lines.len(), 12);
        assert_eq!(screen.cached_page_views(), 0);
        screen
    }

    fn anchor_point(column: usize, row: StableRowIndex) -> Option<SelectionAnchorCoordinate> {
        Some(SelectionAnchorCoordinate {
            column: Some(column),
            row,
        })
    }

    #[test]
    fn page_selection_checks_inspect_history_without_materializing_views() {
        for engine in [GridEngine::Legacy, GridEngine::Page] {
            let mut screen = test_screen_with_history(engine);
            let first = screen.phys_to_stable_row_index(0);
            let last = screen.phys_to_stable_row_index(screen.lines.len() - 1);
            let points = [
                anchor_point(0, first),
                anchor_point(0, first),
                anchor_point(2, last),
            ];
            assert!(screen.selection_anchor_rows_unchanged_since(&points, 20));
            #[cfg(feature = "use_serde")]
            let mixed = [
                anchor_point(0, first - 1),
                anchor_point(0, first - 1),
                points[2],
            ];
            #[cfg(feature = "use_serde")]
            assert!(screen.selection_points_resident_span_unchanged_since(&mixed, 20));
            assert_eq!(screen.cached_page_views(), 0);

            // A resident interior mutation invalidates the complete selection,
            // including one whose endpoints begin in cold history.
            screen.touch_phys_row(5, 21);
            assert!(!screen.selection_anchor_rows_unchanged_since(&points, 20));
            assert!(screen.selection_anchor_rows_unchanged_since(&points, 21));
            assert!(screen.selection_anchor_rows_unchanged_since(&[points[0]; 3], 20));
            assert!(!screen.selection_anchor_rows_unchanged_since(&[None; 3], 20));
            assert!(
                !screen.selection_anchor_rows_unchanged_since(&[anchor_point(0, first - 1); 3], 20)
            );
            #[cfg(feature = "use_serde")]
            {
                assert!(!screen.selection_points_resident_span_unchanged_since(&mixed, 20));
                assert!(screen.selection_points_resident_span_unchanged_since(&mixed, 21));
                assert!(screen.selection_points_resident_span_unchanged_since(
                    &[anchor_point(0, first - 1); 3],
                    20
                ));
                assert!(!screen.selection_points_resident_span_unchanged_since(
                    &[anchor_point(0, last + 1); 3],
                    20
                ));
            }
            assert_eq!(screen.cached_page_views(), 0);
        }
    }

    #[test]
    fn selection_anchor_survives_unrelated_output_but_not_selected_row_mutation() {
        for change_selected_row in [false, true] {
            let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig::default());
            let mut term = crate::Terminal::new(
                test_size(4, 12, 96),
                config,
                "anchor-source",
                "test",
                Box::new(Vec::<u8>::new()),
            );
            term.advance_bytes("A界BCDEF\r\nother".as_bytes());
            let sequence = term.current_seqno();
            let points = [anchor_point(3, 0); 3];
            let token = term
                .screen_mut()
                .capture_selection_anchor(sequence, points)
                .unwrap();
            term.advance_bytes(if change_selected_row {
                b"\x1b[1;1HZ"
            } else {
                b"\x1b[2;1HZ"
            });
            let after_output = term.current_seqno();
            assert!(after_output > sequence);
            assert_eq!(
                term.screen().resolve_selection_anchor(&token, after_output),
                (!change_selected_row).then_some(points)
            );
            term.resize(test_size(4, 2, 96));
            let mapped = term
                .screen()
                .resolve_selection_anchor(&token, term.current_seqno());
            if change_selected_row {
                assert!(
                    mapped.is_none(),
                    "selected-row mutation must reject anchor transport"
                );
            } else {
                let point =
                    mapped.expect("unrelated output must preserve held selection")[0].unwrap();
                let row = term.screen().stable_row_to_phys(point.row).unwrap();
                assert_eq!(
                    term.screen().lines[row]
                        .get_cell(point.column.unwrap())
                        .unwrap()
                        .str(),
                    "B"
                );
            }
        }
    }

    #[test]
    fn selection_anchor_rejects_mutation_inside_selected_span() {
        let mut screen = test_screen(3, 12, 96);
        for row in 0..3 {
            screen.lines[row] = Line::from_text("selected", &CellAttributes::blank(), 1, None);
        }
        let points = [anchor_point(0, 0), anchor_point(0, 0), anchor_point(3, 2)];
        let token = screen.capture_selection_anchor(1, points).unwrap();
        assert!(screen.resolve_selection_anchor(&token, 0).is_none());
        screen.lines[1].set_cell(0, Cell::new('Z', CellAttributes::blank()), 2);
        assert!(screen.resolve_selection_anchor(&token, 2).is_none());
        screen.resize(test_size(3, 6, 96), test_cursor(3, 2, 2), 3, false);
        assert!(screen.resolve_selection_anchor(&token, 3).is_none());
    }

    #[test]
    fn selection_anchor_projects_actual_wide_rows_and_repeated_widths() {
        let mut screen = test_screen(1, 12, 96);
        screen.lines[0] = Line::from_text("A界BCDEF", &CellAttributes::blank(), 1, None);
        let points = [anchor_point(0, 0), anchor_point(3, 0), anchor_point(7, 0)];
        let token = screen.capture_selection_anchor(1, points).unwrap();
        let after_last = screen
            .capture_selection_anchor(1, [anchor_point(8, 0); 3])
            .unwrap();
        let mut cursor = test_cursor(8, 0, 1);
        for (seqno, cols) in [(2, 2), (3, 5), (4, 12)] {
            cursor = screen.resize(test_size(1, cols, 96), cursor, seqno, false);
            let mapped = screen.resolve_selection_anchor(&token, seqno).unwrap();
            assert_eq!(
                screen.resolve_selection_anchor(&after_last, seqno),
                Some([anchor_point(cursor.x, screen.visible_row_to_stable_row(cursor.y)); 3])
            );
            for (point, text) in [
                (mapped[0].unwrap(), "A"),
                (mapped[1].unwrap(), "B"),
                (mapped[2].unwrap(), "F"),
            ] {
                let row = screen.stable_row_to_phys(point.row).unwrap();
                assert_eq!(
                    screen.lines[row]
                        .get_cell(point.column.unwrap())
                        .unwrap()
                        .str(),
                    text
                );
            }
            if cols == 2 {
                assert_eq!(
                    mapped[1],
                    anchor_point(0, 2),
                    "division by width would select the wide glyph instead of B"
                );
            }
        }
        screen.lines[0].set_cell(0, Cell::new('Z', CellAttributes::blank()), 5);
        assert!(
            screen.resolve_selection_anchor(&token, 5).is_none(),
            "later selected-row content is not the committed source"
        );
    }

    #[test]
    fn selection_anchor_preserves_before_zero_boundary_across_soft_wrap() {
        let mut screen = test_screen(1, 12, 96);
        screen.lines[0] = Line::from_text("A界BCDEF", &CellAttributes::blank(), 1, None);
        let cursor = screen.resize(test_size(1, 2, 96), test_cursor(8, 0, 1), 2, false);
        let before_b = [
            anchor_point(0, 0),
            anchor_point(0, 0),
            Some(SelectionAnchorCoordinate {
                row: 2,
                column: None,
            }),
        ];
        let token = screen.capture_selection_anchor(2, before_b).unwrap();
        screen.resize(test_size(1, 12, 96), cursor, 3, false);
        assert_eq!(
            screen.resolve_selection_anchor(&token, 3),
            Some([anchor_point(0, 0), anchor_point(0, 0), anchor_point(2, 0)])
        );
    }

    #[test]
    fn selection_anchor_preparation_does_not_publish_or_overwrite_live_points() {
        let mut screen = test_screen(1, 12, 96);
        screen.lines[0] = Line::from_text("A界BCDEF", &CellAttributes::blank(), 1, None);
        let first = screen
            .capture_selection_anchor(1, [anchor_point(0, 0); 3])
            .unwrap();
        let cursor = test_cursor(8, 0, 1);
        let size = test_size(1, 2, 96);
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        assert!(prepared.snapshot.selection_anchors.0.is_empty());
        assert!(prepared.prepare(|| false));
        assert_eq!(
            screen.resolve_selection_anchor(&first, 1),
            Some([anchor_point(0, 0); 3])
        );
        let latest = screen
            .capture_selection_anchor(1, [anchor_point(3, 0); 3])
            .unwrap();
        screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
        assert!(prepared.was_applied());
        assert_eq!(
            screen.resolve_selection_anchor(&latest, 2),
            Some([anchor_point(0, 2); 3])
        );
        assert_eq!(
            screen.resolve_selection_anchor(&first, 2),
            Some([anchor_point(0, 0); 3])
        );
    }

    #[test]
    fn selection_anchor_rejects_changed_source_pruned_rows_and_replaced_screen() {
        let mut screen = test_screen(3, 12, 96);
        screen.lines[0] = Line::from_text("A界BCDEF", &CellAttributes::blank(), 1, None);
        let points = [anchor_point(0, 0); 3];
        let old = screen.capture_selection_anchor(1, points).unwrap();
        assert!(screen.clone().resolve_selection_anchor(&old, 1).is_none());
        assert!(screen
            .capture_selection_anchor(SequenceNo::MAX, points)
            .is_none());
        assert!(screen
            .capture_selection_anchor(1, [anchor_point(0, -1); 3])
            .is_none());
        screen.lines[0].set_cell(0, Cell::new('Z', CellAttributes::blank()), 2);
        screen.resize(test_size(3, 5, 96), test_cursor(8, 0, 2), 3, false);
        assert!(
            screen.resolve_selection_anchor(&old, 3).is_none(),
            "a source change between capture and resize must reject transport"
        );

        let pruned = screen
            .capture_selection_anchor(3, [anchor_point(0, 2); 3])
            .unwrap();
        screen.resize(test_size(1, 12, 96), test_cursor(3, 1, 3), 4, false);
        assert!(screen.resolve_selection_anchor(&pruned, 4).is_none());
        let current = screen.capture_selection_anchor(4, points).unwrap();
        screen.invalidate_coordinate_witnesses();
        assert!(screen.resolve_selection_anchor(&current, 4).is_none());
        screen.publish_selection_anchor_sequence(4, 5);
        assert!(
            screen.resolve_selection_anchor(&current, 5).is_none(),
            "publication cannot bless a replaced coordinate domain"
        );
    }

    #[test]
    fn selection_anchor_registry_is_bounded_and_reclaims_retired_tokens() {
        let mut screen = test_screen(1, 12, 96);
        // Use real retained text: reflow can discard an all-blank logical row,
        // which is not a valid fixture for proving selection transport.
        screen.lines[0] = Line::from_text("ABCDEFGHIJKL", &CellAttributes::blank(), 1, None);
        let points = [anchor_point(0, 0); 3];
        for malformed in [
            [points[0], points[1], None],
            [points[0], None, points[2]],
            [
                None,
                Some(SelectionAnchorCoordinate {
                    row: 0,
                    column: None,
                }),
                None,
            ],
        ] {
            assert!(screen.capture_selection_anchor(1, malformed).is_none());
        }
        assert!(
            screen.selection_anchors.0.is_empty(),
            "malformed tuples must not consume registry capacity"
        );
        let tokens: Vec<_> = (0..16)
            .map(|_| screen.capture_selection_anchor(1, points).unwrap())
            .collect();
        assert!(screen.capture_selection_anchor(1, points).is_none());
        assert_eq!(screen.selection_anchors.0.len(), 16);
        #[cfg(feature = "use_serde")]
        let mut tokens = tokens;
        #[cfg(feature = "use_serde")]
        {
            assert_eq!(
                screen.capture_selection_anchor_with_reads(1, points, &[]),
                Err(ColdReadMetadataBusy),
                "temporary token capacity must not downgrade a valid selection to unremappable"
            );
            // Invalid coordinates remain terminal even while the registry is
            // full; capacity must not authorize a stale or malformed gesture.
            for invalid in [[anchor_point(0, -1); 3], [points[0], points[1], None]] {
                assert_eq!(
                    screen.capture_selection_anchor_with_reads(1, invalid, &[]),
                    Ok(None)
                );
            }
            drop(tokens.pop().unwrap());
            let recovered = screen
                .capture_selection_anchor_with_reads(1, points, &[])
                .unwrap()
                .expect("one retired token makes the same supported gesture admissible");
            assert_eq!(screen.selection_anchors.0.len(), 16);
            screen.resize(test_size(2, 10, 96), test_cursor(0, 0, 1), 2, false);
            assert_eq!(screen.lines[0].as_str(), "ABCDEFGHIJ");
            assert_eq!(screen.lines[1].as_str(), "KL");
            assert_eq!(
                screen.resolve_selection_anchor_with_reads(&recovered, 2, &[]),
                Ok(Some(points))
            );
        }
        drop(tokens);
        assert!(screen.capture_selection_anchor(1, points).is_some());
        assert_eq!(screen.selection_anchors.0.len(), 1);
    }

    #[test]
    fn compute_pool_matches_scalar_wraps_and_bounded_cancellation() {
        let pool = ReflowComputePool {
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap(),
            admission: std::sync::Mutex::new(()),
        };
        let logical: Vec<_> = (0..257)
            .map(|idx| {
                Line::from_text(
                    &format!("{idx}:{}", "界👩‍💻e\u{301}אב abcdefghijklmnop".repeat(8)),
                    &CellAttributes::blank(),
                    1,
                    None,
                )
            })
            .collect();
        let mut scalar = test_screen_with_scorecard(4, 120);
        let mut parallel = scalar.clone();
        for cols in [61, 200, 79, 61] {
            assert!(scalar.wrap_logical_lines_with_compute_pool(
                &logical,
                cols,
                2,
                None,
                &|| false,
                None,
            ));
            assert!(parallel.wrap_logical_lines_with_compute_pool(
                &logical,
                cols,
                2,
                None,
                &|| false,
                Some(&pool),
            ));
            let expected = scalar.clone_wrapped_from_scratch(logical.len());
            let actual = parallel.clone_wrapped_from_scratch(logical.len());
            assert_eq!(actual, expected);
            assert_eq!(
                parallel.rewrap_line_cache_hits,
                scalar.rewrap_line_cache_hits
            );
            assert_eq!(
                parallel.last_resize_wrap_scorecard,
                scalar.last_resize_wrap_scorecard
            );
            assert_eq!(
                Screen::compute_layout_signature_for_lines(
                    actual.iter().flat_map(|rows| rows.iter())
                ),
                Screen::compute_layout_signature_for_lines(
                    expected.iter().flat_map(|rows| rows.iter())
                ),
            );
        }
        // A busy pool must not wait (including recursively on the same thread).
        let guard = pool.admission.lock().unwrap();
        assert!(parallel.wrap_logical_lines_with_compute_pool(
            &logical,
            79,
            3,
            None,
            &|| false,
            Some(&pool),
        ));
        drop(guard);
        for selected_pool in [None, Some(&pool)] {
            let polls = std::cell::Cell::new(0);
            let mut screen = test_screen(4, 120, 96);
            assert!(!screen.wrap_logical_lines_with_compute_pool(
                &logical,
                61,
                4,
                None,
                &|| {
                    polls.set(polls.get() + 1);
                    polls.get() == 2
                },
                selected_pool,
            ));
            assert_eq!(polls.get(), 2);
            assert_eq!(
                screen
                    .rewrap_scratch_slots
                    .iter()
                    .filter(|slot| slot.is_some())
                    .count(),
                MAX_REFLOW_BATCH_LOGICAL_LINES
            );
        }
    }

    #[cfg(feature = "use_serde")]
    pub(crate) fn cold_seam_test_terminal() -> (crate::Terminal, Arc<TestColdScrollbackSink>) {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            scrollback: 32,
            scrollback_tier: crate::config::ScrollbackTierConfig {
                enabled: true,
                hot_lines: 1,
                warm_max_bytes: 0,
            },
            cold_sink: Some(sink.clone()),
            ..TestTermConfig::default()
        });
        let mut terminal = crate::Terminal::new(
            test_size(2, 4, 96),
            config,
            "FrankenTerm",
            "cold-seam-test",
            Box::new(std::io::sink()),
        );
        terminal.advance_bytes(b"abcdefgh\r\none\r\n");
        terminal.resize(test_size(2, 3, 96));
        (terminal, sink)
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_alignment_survives_spilling_a_wrapped_resident_row() {
        let (mut terminal, _) = cold_seam_test_terminal();
        let mut seam = terminal
            .screen()
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let screen = terminal.screen_mut();
        assert!(screen.install_cold_seam_reflow(&mut seam, 20).unwrap());
        let end = screen.phys_to_stable_row_index(screen.lines.len());
        let before = screen
            .capture_line_read(0..end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let expected: String = before
            .lines()
            .map(|line| line.as_str().into_owned())
            .collect();
        let frontier = screen.phys_to_stable_row_index(0);
        let head = screen.lines.front().unwrap().clone();
        assert!(
            head.last_cell_was_wrapped(),
            "fixture must spill an open logical group"
        );
        assert!(screen.record_scrollback_spill(frontier, &head, 21));
        assert_eq!(
            before.fragments.as_ref().unwrap().aligned_frontier,
            frontier
        );
        assert_eq!(
            screen.cold_row_fragments.as_ref().unwrap().aligned_frontier,
            frontier + 1
        );
        assert!(Arc::ptr_eq(
            &before.fragments.as_ref().unwrap().rows,
            &screen.cold_row_fragments.as_ref().unwrap().rows,
        ));
        screen.lines.pop_front().unwrap();
        screen.advance_stable_row_index_offset(1);
        screen.lines.push_back(Line::new(21));
        let end = screen.phys_to_stable_row_index(screen.lines.len());
        let after = screen
            .capture_line_read(0..end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&after));
        let actual: String = after
            .lines()
            .map(|line| line.as_str().into_owned())
            .collect();
        assert_eq!(
            actual, expected,
            "moving a wrapped row to cold storage must preserve every cell"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_spilling_hard_line_end_preserves_newline() {
        for blank_tail in [false, true] {
            let (mut terminal, _) = cold_seam_test_terminal();
            let mut seam = terminal
                .screen()
                .capture_cold_seam_reflow()
                .unwrap()
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            let screen = terminal.screen_mut();
            assert!(screen.install_cold_seam_reflow(&mut seam, 20).unwrap());
            let mut spilled_hard_end = false;
            for _ in 0..screen.lines.len() + 2 {
                let frontier = screen.phys_to_stable_row_index(0);
                let head = screen.lines.front().unwrap().clone();
                let wrapped = head.last_cell_was_wrapped();
                assert!(screen.record_scrollback_spill(frontier, &head, 21));
                screen.lines.pop_front().unwrap();
                screen.advance_stable_row_index_offset(1);
                screen.lines.push_back(Line::new(21));
                if !wrapped && (!blank_tail || head.len() == 0) {
                    spilled_hard_end = true;
                    break;
                }
            }
            assert!(
                spilled_hard_end,
                "fixture must spill the requested hard end"
            );
            let frontier = screen.phys_to_stable_row_index(0);
            let captured = screen.capture_line_read(frontier - 1..frontier).unwrap();
            let geometry = captured
                .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
                .unwrap()
                .unwrap()
                .0;
            let streamed = captured
                .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
                .unwrap()
                .0;
            assert_eq!(geometry.source, streamed.source);
            assert_eq!(geometry.visual, streamed.visual);
            assert_eq!(geometry.groups, streamed.groups);
            let read = captured.hydrate(|| false).unwrap();
            assert!(screen.validates_line_read(&read));
            assert_eq!(read.row_count(), 1);
            let row = read.lines().next().unwrap();
            assert!(
                !row.last_cell_was_wrapped(),
                "hard newline became a soft wrap"
            );
            if blank_tail {
                assert_eq!(row.len(), 0, "empty hard line must remain present");
            }
            screen.install_line_read_layout(&read, 22);
            let (first, rows) = screen.lines_in_stable_range(frontier - 1..frontier);
            assert_eq!(first, frontier - 1);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].as_str(), row.as_str());
            assert!(!rows[0].last_cell_was_wrapped());
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_line_layout_parser_spill_preserves_exact_corpus() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            // This test must not confuse intentional retention eviction with
            // corruption when the narrow Unicode record and probe spill.
            scrollback: 1024,
            scrollback_tier: crate::config::ScrollbackTierConfig {
                enabled: true,
                hot_lines: 1,
                warm_max_bytes: 0,
            },
            cold_sink: Some(sink),
            ..TestTermConfig::default()
        });
        let mut terminal = crate::Terminal::new(
            test_size(2, 4, 96),
            config,
            "FrankenTerm",
            "cold-line-layout-corpus",
            Box::new(std::io::sink()),
        );
        terminal.advance_bytes(b"abcdefgh\r\none\r\n");
        terminal.resize(test_size(2, 3, 96));
        if let Some(seam) = terminal.screen().capture_cold_seam_reflow().unwrap() {
            let mut seam = seam.hydrate(|| false).unwrap();
            assert!(terminal
                .screen_mut()
                .install_cold_seam_reflow(&mut seam, 20)
                .unwrap());
        }
        let record = format!(
            "FT_RECORD_00000 A  B\u{00a0}C\u{2003}D e\u{0301} 界面 🚀 {}FT_END_00000\r\n",
            "0123456789 abcdefghijklmnopqrstuvwxyz ".repeat(3),
        );
        terminal.advance_bytes(record.as_bytes());
        terminal.resize(test_size(2, 3, 96));
        if let Some(seam) = terminal.screen().capture_cold_seam_reflow().unwrap() {
            let mut seam = seam.hydrate(|| false).unwrap();
            assert!(terminal
                .screen_mut()
                .install_cold_seam_reflow(&mut seam, 20)
                .unwrap());
        }
        let end = terminal
            .screen()
            .phys_to_stable_row_index(terminal.screen().lines.len());
        let before = terminal
            .screen()
            .capture_line_read(0..end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        terminal.screen_mut().install_line_read_layout(&before, 20);
        // Hydration establishes the visual origin, which can move below zero
        // when narrower wrapping adds rows above the resident frontier.
        let first = terminal.screen().scrollback_top_stable_row();
        let before = terminal
            .screen()
            .capture_line_read(first..end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let expected: String = before
            .lines()
            .map(|line| line.as_str().into_owned())
            .collect();
        assert_eq!(
            expected,
            format!("abcdefghone{}", record.trim_end_matches("\r\n"))
        );

        terminal.advance_bytes(b"FT_PROBE warmup 2 3\r\n");

        let new_end = terminal
            .screen()
            .phys_to_stable_row_index(terminal.screen().lines.len());
        let after = terminal
            .screen()
            .capture_line_read(0..new_end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(terminal.screen().validates_line_read(&after));
        // The synchronous reader must not use an older canonical map after
        // the probe advances the resident frontier. Compare before publishing
        // the new off-lock layout so this exercises the stale-cache boundary.
        let (sync_first, sync_rows) = terminal.screen_mut().lines_in_stable_range(0..new_end);
        assert_eq!(sync_first, after.first_row());
        assert_eq!(
            sync_rows
                .iter()
                .map(|line| (line.as_str().into_owned(), line.last_cell_was_wrapped()))
                .collect::<Vec<_>>(),
            after
                .lines()
                .map(|line| (line.as_str().into_owned(), line.last_cell_was_wrapped()))
                .collect::<Vec<_>>(),
            "synchronous read after spill must agree with fresh canonical geometry"
        );
        terminal.screen_mut().install_line_read_layout(&after, 21);
        let first = terminal.screen().scrollback_top_stable_row();
        let after = terminal
            .screen()
            .capture_line_read(first..new_end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(terminal.screen().validates_line_read(&after));
        let actual: String = after
            .lines()
            .map(|line| line.as_str().into_owned())
            .collect();
        assert!(
            actual.starts_with(&expected),
            "parser output after installed cold line layout must preserve exact corpus: \
             expected={:?} actual={:?}",
            expected,
            actual,
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_alignment_does_not_advance_without_current_geometry_and_receipt() {
        for change in 0..5 {
            let (mut terminal, sink) = cold_seam_test_terminal();
            let mut seam = terminal
                .screen()
                .capture_cold_seam_reflow()
                .unwrap()
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            let screen = terminal.screen_mut();
            assert!(screen.install_cold_seam_reflow(&mut seam, 20).unwrap());
            let frontier = screen.phys_to_stable_row_index(0);
            let head = screen.lines.front().unwrap().clone();
            match change {
                0 => screen.physical_cols += 1,
                1 => screen.dpi += 1,
                2 => sink.omit_admission_receipt.store(true, Ordering::Relaxed),
                3 => sink.refuse_admission.store(true, Ordering::Relaxed),
                4 => *sink.interval_identity.lock().unwrap() = Default::default(),
                _ => unreachable!(),
            }
            assert_eq!(
                screen.record_scrollback_spill(frontier, &head, 21),
                change != 3
            );
            assert_eq!(
                screen.cold_row_fragments.as_ref().unwrap().aligned_frontier,
                frontier,
                "unqualified spill must not advance the certificate: case {}",
                change
            );
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_metadata_busy_retains_exact_prepared_transaction() {
        let (mut terminal, sink) = cold_seam_test_terminal();
        let mut plan = terminal
            .screen()
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(plan.is_ready());
        let before = terminal.screen().lines.clone();
        sink.force_busy_probe.store(true, Ordering::Release);
        let capture = terminal.screen().capture_cold_seam_reflow();
        assert!(capture.err().unwrap().is::<ColdReadMetadataBusy>());
        let installation = terminal
            .screen_mut()
            .install_cold_seam_reflow(&mut plan, 20);
        assert!(installation.unwrap_err().is::<ColdReadMetadataBusy>());
        assert_eq!(terminal.screen().lines, before);
        assert!(
            plan.is_ready(),
            "busy metadata does not consume the prepared cells"
        );
        sink.force_busy_probe.store(false, Ordering::Release);
        assert!(terminal
            .screen_mut()
            .install_cold_seam_reflow(&mut plan, 20)
            .unwrap());
        assert!(
            !terminal
                .screen_mut()
                .install_cold_seam_reflow(&mut plan, 21)
                .unwrap(),
            "a consumed or stale transaction remains a definitive rejection"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_transaction_preserves_keys_and_moves_real_cells_atomically() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut cold = Line::from_text("abcd", &CellAttributes::blank(), 1, None);
        cold.set_last_cell_was_wrapped(true, 1);
        assert!(sink.store_scrollback_line(0, &cold, 32));
        let mut screen = test_screen_with_config(
            2,
            3,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 1;
        let mut head = Line::from_text("efg", &CellAttributes::blank(), 1, None);
        head.set_last_cell_was_wrapped(true, 1);
        screen.lines = Rows::Legacy(
            [
                head,
                Line::from_text("h", &CellAttributes::blank(), 1, None),
                Line::new(1),
                Line::new(1),
            ]
            .into(),
        );
        let before = screen.lines.clone();
        let plan = screen.capture_cold_seam_reflow().unwrap().unwrap();
        assert!(plan.hydrate(|| true).is_err());
        assert_eq!(screen.lines, before);
        let mut stale = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        screen.lines[0].update_last_change_seqno(2);
        assert!(!screen.install_cold_seam_reflow(&mut stale, 3).unwrap());
        screen.lines[0].update_last_change_seqno(1);
        let mut plan = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(plan.is_ready());
        assert!(screen.install_cold_seam_reflow(&mut plan, 2).unwrap());
        assert_eq!(screen.lines[0].as_str(), "def");
        assert_eq!(screen.lines[1].as_str(), "gh");
        assert_eq!(screen.stable_row_index_offset, 1);
        assert_eq!(
            sink.load_scrollback_line(0).unwrap(),
            cold,
            "immutable source unchanged"
        );
        assert!(
            screen.capture_cold_seam_reflow().unwrap().is_none(),
            "same-width transaction is idempotent"
        );
        let read = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        assert_eq!(
            read.lines()
                .map(|line| line.as_str().into_owned())
                .collect::<Vec<_>>(),
            ["abc", "def", "gh"]
        );
        screen.install_line_read_layout(&read, 3);
        assert_eq!(
            screen
                .lines_in_stable_range(0..3)
                .1
                .iter()
                .map(|line| line.as_str().into_owned())
                .collect::<Vec<_>>(),
            ["abc", "def", "gh"]
        );
        assert!(
            !screen.install_cold_seam_reflow(&mut plan, 4).unwrap(),
            "old authority cannot publish twice"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn page_cold_seam_reflows_only_its_resident_prefix() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let attrs = CellAttributes::blank();
        let mut cold = Line::from_text("abcd", &attrs, 1, None);
        cold.set_last_cell_was_wrapped(true, 1);
        assert!(sink.store_scrollback_line(0, &cold, 32));

        let mut screen = test_screen_with_config(
            2,
            3,
            96,
            TestTermConfig {
                grid_engine: Some(GridEngine::Page),
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 1;
        screen.lines.truncate_for_resize(0);
        let mut head = Line::from_text("efg", &attrs, 1, None);
        head.set_last_cell_was_wrapped(true, 1);
        screen.lines.push_for_resize(head);
        screen
            .lines
            .push_for_resize(Line::from_text("h", &attrs, 1, None));
        for _ in 0..16 {
            screen.lines.push_for_resize(Line::new(1));
        }

        // Refuse the whole range before populating the first packed row's view.
        let mut budget = LineReadCaptureBudget {
            bytes_left: usize::MAX,
            work_left: 3,
        };
        assert!(screen
            .capture_line_read_with_budget(1..3, &mut budget)
            .is_err());
        assert_eq!(screen.cached_page_views(), 0);
        let mut budget = LineReadCaptureBudget {
            // Enough for the bare Cell array, not its decoded metadata.
            bytes_left: 4 * size_of::<Cell>(),
            work_left: usize::MAX,
        };
        assert!(screen
            .capture_line_read_with_budget(1..3, &mut budget)
            .is_err());
        assert_eq!(screen.cached_page_views(), 0);
        let mut stale = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        // An edited view is authoritative even when the packed row is older.
        screen.lines[1] = Line::from_text("i", &attrs, 2, None);
        assert!(!screen.install_cold_seam_reflow(&mut stale, 3).unwrap());
        let mut current = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.install_cold_seam_reflow(&mut current, 3).unwrap());
        assert_eq!(screen.grid_engine(), GridEngine::Page);
        assert_eq!(screen.cached_page_views(), 2);
        assert_eq!(screen.rows_held_by_views(), 2);
        let read = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        assert_eq!(
            read.lines()
                .map(|line| line.as_str().into_owned())
                .collect::<Vec<_>>(),
            ["abc", "def", "gi"]
        );
        assert!(screen.capture_cold_seam_reflow().unwrap().is_none());
        assert_eq!(sink.load_scrollback_line(0).unwrap(), cold);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_reuses_retained_fragments_across_width_changes_without_payload_reads() {
        for (cold_text, head_text, tail_text) in [
            ("abcd", "efg", "h"),
            ("界ab", "cde", "f"),
            ("e\u{301}abc", "def", "g"),
            ("🚀ab", "cde", "f"),
        ] {
            let sink = Arc::new(TestColdScrollbackSink::default());
            let mut cold = Line::from_text(cold_text, &CellAttributes::blank(), 1, None);
            cold.set_last_cell_was_wrapped(true, 1);
            assert!(sink.store_scrollback_line(0, &cold, 32));
            let mut screen = test_screen_with_config(
                2,
                3,
                96,
                TestTermConfig {
                    cold_sink: Some(sink.clone()),
                    ..TestTermConfig::default()
                },
            );
            screen.stable_row_index_offset = 1;
            let mut head = Line::from_text(head_text, &CellAttributes::blank(), 1, None);
            head.set_last_cell_was_wrapped(true, 1);
            screen.lines = Rows::Legacy(
                [
                    head,
                    Line::from_text(tail_text, &CellAttributes::blank(), 1, None),
                    Line::new(1),
                    Line::new(1),
                ]
                .into(),
            );
            let mut initial = screen
                .capture_cold_seam_reflow()
                .unwrap()
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.install_cold_seam_reflow(&mut initial, 2).unwrap());
            let mut cursor = test_cursor(0, 1, 2);
            for (index, cols) in [2, 3, 2, 3].iter().copied().enumerate() {
                let seqno = 3 + index * 2;
                cursor = screen.resize(test_size(2, cols, 96), cursor, seqno, false);
                let capture = screen.capture_cold_seam_reflow().unwrap().unwrap();
                let before = screen.lines.clone();
                sink.batch_reads.store(0, Ordering::Relaxed);
                sink.single_reads.store(0, Ordering::Relaxed);
                let mut ready = capture.hydrate(|| false).unwrap();
                assert!(ready.is_ready());
                assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0, "cols={cols}");
                assert_eq!(sink.single_reads.load(Ordering::Relaxed), 0);
                assert_eq!(screen.lines, before, "preparation cannot publish");

                // Force the established storage path without changing the
                // retained replacement rows: only invalidate its optional
                // boundary certificate in this independent preparation.
                let mut reference = screen.capture_cold_seam_reflow().unwrap().unwrap();
                let mut fragments = reference.previous.as_deref().unwrap().clone();
                fragments.aligned_frontier += 1;
                reference.previous = Some(Arc::new(fragments));
                let reference = reference.hydrate(|| false).unwrap();
                assert!(sink.batch_reads.load(Ordering::Relaxed) > 0);
                let (actual_fragments, actual_rows) = ready.replacement.as_ref().unwrap();
                let (expected_fragments, expected_rows) = reference.replacement.as_ref().unwrap();
                assert_eq!(actual_fragments.rows, expected_fragments.rows);
                assert_eq!(actual_rows, expected_rows);
                assert_eq!(ready.source, reference.source);
                assert!(screen
                    .install_cold_seam_reflow(&mut ready, seqno + 1)
                    .unwrap());
                assert_eq!(screen.phys_to_stable_row_index(0), 1);
                let fragments = screen.cold_row_fragments.as_ref().unwrap();
                let actual = fragments.rows[&0].as_str().into_owned()
                    + &screen
                        .lines
                        .iter()
                        .map(|line| line.as_str().into_owned())
                        .collect::<String>();
                assert_eq!(
                    actual.trim_end(),
                    format!("{cold_text}{head_text}{tail_text}")
                );
            }
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_fragment_reuse_rejects_cancelled_and_replaced_sources() {
        for replace_before_capture in [false, true] {
            let (mut terminal, sink) = cold_seam_test_terminal();
            let mut initial = terminal
                .screen()
                .capture_cold_seam_reflow()
                .unwrap()
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(terminal
                .screen_mut()
                .install_cold_seam_reflow(&mut initial, 20)
                .unwrap());
            terminal.resize(test_size(2, 2, 96));
            let before = terminal.screen().lines.clone();
            let cancelled = terminal
                .screen()
                .capture_cold_seam_reflow()
                .unwrap()
                .unwrap();
            sink.batch_reads.store(0, Ordering::Relaxed);
            assert!(cancelled.hydrate(|| true).is_err());
            assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
            let mut prepared = if replace_before_capture {
                None
            } else {
                Some(
                    terminal
                        .screen()
                        .capture_cold_seam_reflow()
                        .unwrap()
                        .unwrap()
                        .hydrate(|| false)
                        .unwrap(),
                )
            };
            let key = *sink.rows.lock().unwrap().first_key_value().unwrap().0;
            assert!(sink.store_scrollback_line(
                key,
                &Line::from_text("new", &CellAttributes::blank(), 21, None),
                32,
            ));
            if let Some(prepared) = prepared.as_mut() {
                assert!(!terminal
                    .screen_mut()
                    .install_cold_seam_reflow(prepared, 22)
                    .unwrap());
            } else {
                assert!(terminal.screen().capture_cold_seam_reflow().is_err());
            }
            assert_eq!(terminal.screen().lines, before);
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_refuses_empty_continuation_and_visible_head_without_mutation() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut cold = Line::from_text("a", &CellAttributes::blank(), 1, None);
        cold.set_last_cell_was_wrapped(true, 1);
        assert!(sink.store_scrollback_line(0, &cold, 32));
        let mut screen = test_screen_with_config(
            2,
            3,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 1;
        let mut head = Line::from_text("bcd", &CellAttributes::blank(), 1, None);
        head.set_last_cell_was_wrapped(true, 1);
        screen.lines = Rows::Legacy(
            [
                head,
                Line::from_text("ef", &CellAttributes::blank(), 1, None),
                Line::new(1),
                Line::new(1),
            ]
            .into(),
        );
        let before = screen.lines.clone();
        let error = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .err()
            .unwrap();
        assert!(error.to_string().contains("zero-cell continuation"));
        assert_eq!(screen.lines, before);
        assert_eq!(sink.load_scrollback_line(0).unwrap(), cold);
        assert!(screen.cold_row_fragments.is_none());
        screen.physical_rows = 3;
        assert!(
            screen.capture_cold_seam_reflow().unwrap().is_none(),
            "never modify a logical head crossing into the live viewport"
        );
        screen.physical_rows = 2;
        screen.lines[0] = Line::from_text(&"x".repeat(65_537), &CellAttributes::blank(), 1, None);
        screen.lines[0].compress_for_scrollback();
        assert!(screen
            .capture_cold_seam_reflow()
            .err()
            .unwrap()
            .to_string()
            .contains("boundary work limit"));
        assert_eq!(
            screen.lines[0].len(),
            65_537,
            "bounded refusal preserves source"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_seam_partial_retention_invalidates_alignment_without_reusing_keys() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        for (key, text) in [(0, "abcd"), (1, "efg")] {
            let mut line = Line::from_text(text, &CellAttributes::blank(), 1, None);
            line.set_last_cell_was_wrapped(true, 1);
            assert!(sink.store_scrollback_line(key, &line, 32));
        }
        let mut screen = test_screen_with_config(
            2,
            3,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 2;
        screen.lines = Rows::Legacy(
            [
                Line::from_text("h", &CellAttributes::blank(), 1, None),
                Line::new(1),
                Line::new(1),
            ]
            .into(),
        );
        let mut plan = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.install_cold_seam_reflow(&mut plan, 2).unwrap());
        assert_eq!(screen.lines[0].as_str(), "gh");
        sink.rows.lock().unwrap().remove(&0);
        sink.batch_reads.store(0, Ordering::Relaxed);
        let mut after_trim = screen
            .capture_cold_seam_reflow()
            .unwrap()
            .expect("partial trim must not reuse old alignment")
            .hydrate(|| false)
            .unwrap();
        assert!(
            sink.batch_reads.load(Ordering::Relaxed) > 0,
            "partial retention must use the storage path, not the old seam boundary"
        );
        assert!(screen.install_cold_seam_reflow(&mut after_trim, 3).unwrap());
        assert_eq!(screen.lines[0].as_str(), "h");
        assert_eq!(screen.stable_row_index_offset, 2);
        assert_eq!(sink.load_scrollback_line(1).unwrap().as_str(), "efg");
        let read = screen
            .capture_line_read(1..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        assert_eq!(
            read.lines()
                .map(|line| line.as_str().into_owned())
                .collect::<Vec<_>>(),
            ["efg", "h"]
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn synchronous_cold_read_does_not_rebase_when_metadata_probe_is_busy() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let stored = Line::from_text("disk", &CellAttributes::blank(), 1, None);
        assert!(sink.store_scrollback_line(0, &stored, 10));
        let mut screen = test_screen_with_config(
            3,
            4,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 1;
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        let (first, lines) = screen.lines_in_stable_range(0..4);
        assert_eq!(first, 0);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].as_str(), "disk");
    }

    #[cfg(feature = "use_serde")]
    fn streamed_cold_fragment_fixture(
        originals: &[Line],
        replacements: BTreeMap<StableRowIndex, Line>,
        cols: usize,
    ) -> (Screen, Arc<TestColdScrollbackSink>) {
        let sink = Arc::new(TestColdScrollbackSink::default());
        for (row, line) in originals.iter().enumerate() {
            assert!(sink.store_scrollback_line(row as StableRowIndex, line, originals.len()));
        }
        let mut screen = test_screen_with_config(
            3,
            cols,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = originals.len();
        let crate::config::ScrollbackIntervalCapture::Ready(interval) =
            sink.try_capture_scrollback_interval()
        else {
            panic!("fixture interval must be ready");
        };
        screen.cold_row_fragments = Some(Arc::new(ColdRowFragments {
            sink: sink.clone(),
            interval,
            rows: Arc::new(replacements),
            aligned_frontier: originals.len() as StableRowIndex,
            aligned_source_start: 0,
            cols,
            dpi: 96,
            policy: screen.resize_wrap_policy,
        }));
        (screen, sink)
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn streamed_cold_index_unchanged_rows_have_one_exact_charge_with_fragments() {
        use std::cell::Cell as Counter;

        let originals = [
            Line::from_text(&"x".repeat(128), &CellAttributes::blank(), 1, None),
            Line::from_text("abc", &CellAttributes::blank(), 1, None),
        ];
        let replacement = Line::from_text("xy", &CellAttributes::blank(), 1, None);
        let (screen, sink) =
            streamed_cold_fragment_fixture(&originals, [(1, replacement.clone())].into(), 256);
        // The first closed group sets the exact peak source budget. The next
        // group must still pay for its real replacement and retained metadata.
        let exact = serde_json::to_vec(&originals[0]).unwrap().len();
        let plan = screen.capture_line_read(0..1).unwrap();
        let (layout, metadata_bytes) = plan.streamed_cold_layout(exact, &|| false).unwrap();
        assert_eq!(layout.groups, vec![(0..1, 0..1), (1..2, 1..2)]);
        assert!(
            serde_json::to_vec(&originals[1]).unwrap().len()
                + serde_json::to_vec(&replacement).unwrap().len()
                + metadata_bytes
                < exact
        );
        assert!(!plan.index_budget_exhausted.load(Ordering::Acquire));

        // Cancel between the unchanged group and the actual fragment, after
        // real decoding/accounting work. No index is published or poisoned.
        sink.batch_reads.store(0, Ordering::Relaxed);
        let checks = Counter::new(0);
        let cancelled = plan
            .streamed_cold_layout(exact, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 3
            })
            .unwrap_err();
        assert!(cancelled.to_string().contains("cold index cancelled"));
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 1);
        assert!(screen.cold_visual_layout.is_none());
        assert!(!plan.index_budget_exhausted.load(Ordering::Acquire));

        let refused = plan.streamed_cold_layout(exact - 1, &|| false).unwrap_err();
        assert!(refused.downcast_ref::<ColdReadPayloadLimit>().is_some());
        assert_eq!(sink.load_scrollback_line(0).unwrap(), originals[0]);
        assert_eq!(sink.load_scrollback_line(1).unwrap(), originals[1]);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn streamed_cold_index_actual_fragment_charges_original_and_replacement() {
        let mut original =
            Line::from_text(&"original ".repeat(8), &CellAttributes::blank(), 1, None);
        original.set_last_cell_was_wrapped(true, 1);
        let originals = [
            original,
            Line::from_text("end", &CellAttributes::blank(), 1, None),
        ];
        let mut attrs = CellAttributes::blank();
        attrs.set_hyperlink(Some(Arc::new(termwiz::hyperlink::Hyperlink::new(format!(
            "https://example.invalid/{}",
            "a".repeat(8_192)
        )))));
        let mut replacement = Line::from_text("xy", &attrs, 1, None);
        replacement.set_last_cell_was_wrapped(true, 1);
        let (screen, sink) =
            streamed_cold_fragment_fixture(&originals, [(0, replacement.clone())].into(), 8);
        let original_bytes = serde_json::to_vec(&originals[0]).unwrap().len();
        let tail_bytes = serde_json::to_vec(&originals[1]).unwrap().len();
        let replacement_bytes = serde_json::to_vec(&replacement).unwrap().len();
        assert!(replacement_bytes > 8_192, "attributes consume the budget");
        let exact = original_bytes + replacement_bytes + tail_bytes;
        let plan = screen.capture_line_read(0..1).unwrap();
        let (layout, metadata_bytes) = plan.streamed_cold_layout(exact, &|| false).unwrap();
        assert!(metadata_bytes < exact);
        // The replacement's five-cell joined group fits one row; wrapping the
        // original source instead would produce multiple rows at this width.
        assert_eq!(layout.groups, vec![(0..2, 1..2)]);
        for limit in [
            exact - 1,
            replacement_bytes + tail_bytes,
            original_bytes + tail_bytes,
        ] {
            let refused = plan.streamed_cold_layout(limit, &|| false).unwrap_err();
            assert!(refused.downcast_ref::<ColdReadPayloadLimit>().is_some());
        }
        assert!(screen.cold_visual_layout.is_none());
        assert_eq!(sink.load_scrollback_line(0).unwrap(), originals[0]);
        assert_eq!(sink.load_scrollback_line(1).unwrap(), originals[1]);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_viewport_anchor_preserves_unicode_offset_and_rejects_replaced_source() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut prefix = Line::from_text(
            "abcde\u{301}fghij界klmnopqr",
            &CellAttributes::blank(),
            1,
            None,
        );
        prefix.set_last_cell_was_wrapped(true, 1);
        for (row, line) in [
            prefix,
            Line::from_text("UVWXYZ10", &CellAttributes::blank(), 1, None),
            Line::from_text("other", &CellAttributes::blank(), 1, None),
        ]
        .iter()
        .enumerate()
        {
            assert!(sink.store_scrollback_line(row as StableRowIndex, line, 100));
        }
        let mut screen = test_screen_with_config(
            3,
            20,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 3;
        let initial = screen
            .capture_line_read(0..2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&initial));
        screen.install_line_read_layout(&initial, 1);
        let anchor = initial.capture_viewport_anchor(1).unwrap();
        assert_eq!(initial.resolve_viewport_anchor(&anchor), Some(1));
        let mut cursor = test_cursor(0, 0, 1);
        for (index, (cols, expected)) in [
            (11, "界klmnopqrU"),
            (13, "lmnopqrUVWXYZ"),
            (40, "abcde\u{301}fghij界klmnopqrUVWXYZ10"),
            (20, "UVWXYZ10"),
        ]
        .iter()
        .copied()
        .enumerate()
        {
            let seqno = index as SequenceNo + 2;
            cursor = screen.resize(test_size(3, cols, 96), cursor, seqno, false);
            assert!(!screen.validates_line_read(&initial));
            let refresh = screen
                .cold_viewport_anchor_read_range(&anchor)
                .unwrap()
                .unwrap();
            assert_eq!(refresh, StableRowIndex::MIN..StableRowIndex::MIN + 1);
            let layout = screen
                .capture_line_read(refresh)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&layout));
            screen.install_line_read_layout(&layout, seqno);
            let group = screen
                .cold_viewport_anchor_read_range(&anchor)
                .unwrap()
                .unwrap();
            let ready = screen
                .capture_line_read(group)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&ready));
            let row = ready.resolve_viewport_anchor(&anchor).unwrap();
            assert_eq!(
                ready.cached_lines(row..row + 1).unwrap().1[0].as_str(),
                expected
            );
            // An empty final continuation row can anchor the insertion point
            // after the final cell. Widening may absorb that row, but the
            // endpoint still belongs to the last visual row of the group.
            let mut endpoint = anchor.clone();
            endpoint.cells = 28;
            let row = ready.resolve_viewport_anchor(&endpoint).unwrap();
            let group = screen
                .cold_viewport_anchor_read_range(&endpoint)
                .unwrap()
                .unwrap();
            assert_eq!(row, group.end - 1);
            endpoint.cells += 1;
            assert!(ready.resolve_viewport_anchor(&endpoint).is_none());
        }
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        assert_eq!(
            screen.cold_viewport_anchor_read_range(&anchor),
            Err(ColdReadMetadataBusy)
        );
        sink.force_busy_probe.store(false, Ordering::Relaxed);
        *sink.interval_identity.lock().unwrap() =
            crate::config::ScrollbackIntervalIdentity::default();
        assert_eq!(screen.cold_viewport_anchor_read_range(&anchor), Ok(None));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_selection_points_preserve_endpoint_affinity_through_real_reflow() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut prefix = Line::from_text(
            "abcde\u{301}fghij界klmnopqr",
            &CellAttributes::blank(),
            1,
            None,
        );
        prefix.set_last_cell_was_wrapped(true, 1);
        let prefix_len = prefix.len();
        for (row, line) in [
            prefix,
            Line::from_text("UVWXYZ10", &CellAttributes::blank(), 1, None),
            Line::from_text("other", &CellAttributes::blank(), 1, None),
        ]
        .iter()
        .enumerate()
        {
            assert!(sink.store_scrollback_line(row as StableRowIndex, line, 100));
        }
        let mut screen = test_screen_with_config(
            3,
            20,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 3;
        let initial = screen
            .capture_line_read(0..2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&initial));
        screen.install_line_read_layout(&initial, 1);
        let origin = initial
            .capture_cold_selection_point(
                SelectionAnchorCoordinate {
                    row: 0,
                    column: Some(3),
                },
                false,
            )
            .unwrap();
        let start = initial
            .capture_cold_selection_point(
                SelectionAnchorCoordinate {
                    row: 1,
                    column: None,
                },
                false,
            )
            .unwrap();
        let end = initial
            .capture_cold_selection_point(
                SelectionAnchorCoordinate {
                    row: 1,
                    column: None,
                },
                true,
            )
            .unwrap();
        let inclusive_end = initial
            .capture_cold_selection_point(
                SelectionAnchorCoordinate {
                    row: 1,
                    column: Some(2),
                },
                true,
            )
            .unwrap();
        let virtual_end = initial
            .capture_cold_selection_point(
                SelectionAnchorCoordinate {
                    row: 1,
                    column: Some(12),
                },
                true,
            )
            .unwrap();
        let forward = [
            Some(SelectionAnchorCoordinate {
                row: 0,
                column: Some(3),
            }),
            Some(SelectionAnchorCoordinate {
                row: 0,
                column: Some(3),
            }),
            Some(SelectionAnchorCoordinate {
                row: 1,
                column: None,
            }),
        ];
        let reverse = [forward[0], forward[2], forward[1]];
        let tokens = [forward, reverse].map(|points| {
            screen
                .capture_selection_anchor_with_reads(1, points, &[&initial])
                .unwrap()
                .unwrap()
        });
        let mixed_points = [
            forward[0],
            forward[1],
            Some(SelectionAnchorCoordinate {
                row: 5,
                column: Some(0),
            }),
        ];
        let mixed = screen
            .capture_selection_anchor_with_reads(1, mixed_points, &[&initial])
            .unwrap()
            .unwrap();
        screen.lines[1].update_last_change_seqno(2);
        assert!(!screen.selection_points_resident_span_unchanged_since(&mixed_points, 1));
        assert!(screen.selection_anchor_read_ranges(&mixed, 2).unwrap().is_none(),
            "a changed resident interior revokes a mixed selection even when endpoints are unchanged");
        assert!(
            initial
                .capture_cold_selection_point(
                    SelectionAnchorCoordinate {
                        row: 0,
                        column: Some(prefix_len)
                    },
                    false,
                )
                .is_none(),
            "a virtual column in a wrapped row is ambiguous"
        );
        drop(initial);
        let mut cursor = test_cursor(0, 0, 1);
        for (index, cols) in [11, 13, 40, 20].iter().copied().enumerate() {
            let sequence = index as SequenceNo + 2;
            cursor = screen.resize(test_size(3, cols, 96), cursor, sequence, false);
            let refresh = screen
                .cold_selection_anchor_read_range(&origin)
                .unwrap()
                .unwrap();
            let layout = screen
                .capture_line_read(refresh)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&layout));
            screen.install_line_read_layout(&layout, sequence);
            let group = screen
                .cold_selection_anchor_read_range(&origin)
                .unwrap()
                .unwrap();
            let ready = screen
                .capture_line_read(group.clone())
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&ready));
            let (_, rows) = ready.cached_lines(group.clone()).unwrap();
            for token in &tokens {
                let points = screen
                    .resolve_selection_anchor_with_reads(token, sequence, &[&ready])
                    .unwrap()
                    .unwrap();
                let (mut start, mut end) = (points[1].unwrap(), points[2].unwrap());
                if (start.row, start.column) > (end.row, end.column) {
                    std::mem::swap(&mut start, &mut end);
                }
                let mut selected = String::new();
                for (offset, line) in rows.iter().enumerate() {
                    let row = group.start + offset as StableRowIndex;
                    if row < start.row || row > end.row {
                        continue;
                    }
                    for cell in line.visible_cells() {
                        if (row != start.row || cell.cell_index() >= start.column.unwrap_or(0))
                            && (row != end.row
                                || end.column.is_some_and(|end| cell.cell_index() <= end))
                        {
                            selected.push_str(cell.str());
                        }
                    }
                }
                assert_eq!(selected, "de\u{301}fghij界klmnopqr");
                assert_eq!(
                    points[0],
                    Some(ready.resolve_cold_selection_point(&origin).unwrap())
                );
            }
            let point_offset = |point: SelectionAnchorCoordinate, exclusive: bool| {
                let row = usize::try_from(point.row - group.start).unwrap();
                let prefix: usize = rows[..row].iter().map(Line::len).sum();
                prefix
                    + point
                        .column
                        .map_or(0, |column| column + usize::from(exclusive))
            };
            // Check all original endpoint roles independently; swapping drag
            // slots must not change normalized start/end affinity.
            for order in [[&origin, &start, &end], [&origin, &end, &start]] {
                let mapped =
                    order.map(|anchor| ready.resolve_cold_selection_point(anchor).unwrap());
                assert_eq!(point_offset(mapped[0], false), 3);
                assert_eq!(
                    point_offset(mapped[1], std::ptr::eq(order[1], &end)),
                    prefix_len
                );
                assert_eq!(
                    point_offset(mapped[2], std::ptr::eq(order[2], &end)),
                    prefix_len
                );
            }
            assert_eq!(
                point_offset(
                    ready.resolve_cold_selection_point(&inclusive_end).unwrap(),
                    false
                ),
                prefix_len + 2
            );
            assert_eq!(
                point_offset(
                    ready.resolve_cold_selection_point(&virtual_end).unwrap(),
                    false
                ),
                prefix_len + 12
            );
        }
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        assert_eq!(
            screen.cold_selection_anchor_read_range(&origin),
            Err(ColdReadMetadataBusy)
        );
        sink.force_busy_probe.store(false, Ordering::Relaxed);
        let pruned = sink.rows.lock().unwrap().remove(&0).unwrap();
        assert_eq!(screen.cold_selection_anchor_read_range(&origin), Ok(None));
        sink.rows.lock().unwrap().insert(0, pruned);
        *sink.interval_identity.lock().unwrap() =
            crate::config::ScrollbackIntervalIdentity::default();
        assert_eq!(screen.cold_selection_anchor_read_range(&origin), Ok(None));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_selection_three_groups_and_mixed_span_keep_exact_bytes() {
        fn resolve(
            screen: &mut Screen,
            token: &ScreenSelectionAnchor,
            sequence: SequenceNo,
        ) -> [Option<SelectionAnchorCoordinate>; 3] {
            let refresh = screen
                .selection_anchor_read_ranges(token, sequence)
                .unwrap()
                .unwrap();
            for range in refresh {
                let read = screen
                    .capture_line_read(range)
                    .unwrap()
                    .hydrate(|| false)
                    .unwrap();
                assert!(screen.validates_line_read(&read));
                screen.install_line_read_layout(&read, sequence);
            }
            let ranges = screen
                .selection_anchor_read_ranges(token, sequence)
                .unwrap()
                .unwrap();
            assert!(ranges.len() <= 3);
            let reads: Vec<_> = ranges
                .into_iter()
                .map(|range| {
                    screen
                        .capture_line_read(range)
                        .unwrap()
                        .hydrate(|| false)
                        .unwrap()
                })
                .collect();
            screen
                .resolve_selection_anchor_with_reads(
                    token,
                    sequence,
                    &reads.iter().collect::<Vec<_>>(),
                )
                .unwrap()
                .unwrap()
        }
        fn selected_bytes(
            screen: &Screen,
            points: [Option<SelectionAnchorCoordinate>; 3],
        ) -> String {
            let (mut start, mut end) = (points[1].unwrap(), points[2].unwrap());
            if (start.row, start.column) > (end.row, end.column) {
                std::mem::swap(&mut start, &mut end);
            }
            // Full-span hydration is an independent small-fixture oracle,
            // never the production endpoint capture implementation.
            let read = screen
                .capture_line_read(start.row..end.row + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&read));
            let mut selected = String::new();
            for (offset, line) in read.lines().enumerate() {
                let row = start.row + offset as StableRowIndex;
                for cell in line.visible_cells() {
                    if (row != start.row || cell.cell_index() >= start.column.unwrap_or(0))
                        && (row != end.row
                            || end.column.is_some_and(|end| cell.cell_index() <= end))
                    {
                        selected.push_str(cell.str());
                    }
                }
                if row < end.row && !line.last_cell_was_wrapped() {
                    selected.push('\n');
                }
            }
            selected
        }
        let sink = Arc::new(TestColdScrollbackSink::default());
        for (row, text) in ["alpha-one", "bravo-two", "charlie-three"]
            .iter()
            .enumerate()
        {
            assert!(sink.store_scrollback_line(
                row as StableRowIndex,
                &Line::from_text(text, &CellAttributes::blank(), 1, None),
                100
            ));
        }
        let mut screen = test_screen_with_config(
            3,
            20,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 3;
        for (row, text) in ["resident-four", "resident-five", "resident-six"]
            .iter()
            .enumerate()
        {
            screen.lines[row] = Line::from_text(text, &CellAttributes::blank(), 1, None);
        }
        let layout = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&layout));
        screen.install_line_read_layout(&layout, 1);
        drop(layout);
        let point = |row, column| {
            Some(SelectionAnchorCoordinate {
                row,
                column: Some(column),
            })
        };
        let all_cold = [point(1, 2), point(0, 3), point(2, 4)];
        let mixed = [point(1, 2), point(0, 3), point(4, 6)];
        let ranges = screen.selection_points_read_ranges(&all_cold).unwrap();
        assert_eq!(
            ranges,
            [1..2, 0..1, 2..3],
            "origin and endpoints occupy three distinct groups"
        );
        let reads: Vec<_> = ranges
            .into_iter()
            .map(|range| {
                screen
                    .capture_line_read(range)
                    .unwrap()
                    .hydrate(|| false)
                    .unwrap()
            })
            .collect();
        let refs: Vec<_> = reads.iter().collect();
        assert!(
            screen
                .capture_selection_anchor_with_reads(1, all_cold, &refs[..2])
                .unwrap()
                .is_none(),
            "two groups cannot authorize an omitted third endpoint"
        );
        let cold = screen
            .capture_selection_anchor_with_reads(1, all_cold, &refs)
            .unwrap()
            .unwrap();
        let mixed_token = screen
            .capture_selection_anchor_with_reads(1, mixed, &refs)
            .unwrap()
            .unwrap();
        drop(reads);
        let mut cursor = test_cursor(0, 0, 1);
        let mut sequence = 1;
        for cols in [7, 12, 20].iter().copied() {
            sequence += 1;
            cursor = screen.resize(test_size(3, cols, 96), cursor, sequence, false);
            let cold_points = resolve(&mut screen, &cold, sequence);
            let mixed_points = resolve(&mut screen, &mixed_token, sequence);
            assert_eq!(
                selected_bytes(&screen, cold_points),
                "ha-one\nbravo-two\ncharl"
            );
            assert_eq!(
                selected_bytes(&screen, mixed_points),
                "ha-one\nbravo-two\ncharlie-three\nresident-four\nresiden"
            );
            assert_eq!(
                cold_points[0], mixed_points[0],
                "origin identity must travel independently of either range"
            );
            let origin = cold_points[0].unwrap();
            let row = screen
                .capture_line_read(origin.row..origin.row + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(
                row.lines()
                    .next()
                    .unwrap()
                    .visible_cells()
                    .find(|cell| cell.cell_index() == origin.column.unwrap())
                    .unwrap()
                    .str(),
                "a"
            );
        }
        // The final width restores one row per resident record. Change only
        // an interior record: neither origin nor either endpoint is touched.
        assert_eq!(screen.lines[0].as_str(), "resident-four");
        screen.lines[0] =
            Line::from_text("mutated-four", &CellAttributes::blank(), sequence + 1, None);
        assert!(screen
            .selection_anchor_read_ranges(&mixed_token, sequence + 1)
            .unwrap()
            .is_none());
        let cold_points = resolve(&mut screen, &cold, sequence + 1);
        assert_eq!(
            selected_bytes(&screen, cold_points),
            "ha-one\nbravo-two\ncharl",
            "unrelated resident mutation must not revoke an all-cold selection"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_selection_fragment_identity_follows_unrelated_spill() {
        let original = Line::from_text("original", &CellAttributes::blank(), 1, None);
        let replacement = Line::from_text("kept-fragment", &CellAttributes::blank(), 1, None);
        let (mut screen, sink) = streamed_cold_fragment_fixture(
            &[
                original,
                Line::from_text("other", &CellAttributes::blank(), 1, None),
            ],
            [(0, replacement)].into(),
            20,
        );
        screen.config = Arc::new(TestTermConfig {
            scrollback: 100,
            scrollback_tier: crate::config::ScrollbackTierConfig {
                enabled: true,
                hot_lines: 1,
                warm_max_bytes: 0,
            },
            cold_sink: Some(sink.clone()),
            ..TestTermConfig::default()
        });
        // The direct install keeps the fixture's coordinate identity, but
        // Screen caches the scrollback size and tier per configuration
        // (9b987f57d). Re-read them as the next parse batch would, or the
        // spill below still runs under the fixture's tier-disabled policy and
        // never reaches the sink or the fragment republication (ft-4w698
        // follow-up).
        screen.refresh_scrollback_policy();
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        screen.install_line_read_layout(&read, 1);
        let point = |column| {
            Some(SelectionAnchorCoordinate {
                row: 0,
                column: Some(column),
            })
        };
        let token = screen
            .capture_selection_anchor_with_reads(1, [point(2), point(0), point(4)], &[&read])
            .unwrap()
            .unwrap();
        let previous = screen.cold_row_fragments.as_ref().unwrap().clone();
        drop(read);
        // Exercise the successful spill receipt path while the retained
        // selection refers to a different source row with a real fragment.
        screen.lines[0] = Line::from_text("fresh", &CellAttributes::blank(), 1, None);
        screen.lines.push_back(Line::new(1));
        let spilled = screen.lines.pop_front().unwrap();
        assert!(screen.record_scrollback_spill(2, &spilled, 2));
        screen.advance_stable_row_index_offset(1);
        let current = screen.cold_row_fragments.as_ref().unwrap();
        assert!(!Arc::ptr_eq(&previous, current));
        assert!(
            Arc::ptr_eq(&previous.rows, &current.rows),
            "only frontier metadata changed"
        );
        assert_eq!(current.aligned_frontier, 3);
        assert_eq!(sink.load_scrollback_line(2).unwrap().as_str(), "fresh");
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        screen.install_line_read_layout(&read, 2);
        let mapped = screen
            .resolve_selection_anchor_with_reads(&token, 2, &[&read])
            .unwrap()
            .unwrap();
        assert_eq!(mapped, [point(2), point(0), point(4)]);
        let mut selected = String::new();
        for cell in read.lines().next().unwrap().visible_cells() {
            if cell.cell_index() <= 4 {
                selected.push_str(cell.str());
            }
        }
        assert_eq!(selected, "kept-");
        // An unrelated identity must not be blessed merely because row
        // numbers still exist; replacement retains the old payload fixture.
        *sink.interval_identity.lock().unwrap() =
            crate::config::ScrollbackIntervalIdentity::default();
        assert!(screen
            .selection_anchor_read_ranges(&token, 2)
            .unwrap()
            .is_none());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_selection_registry_survives_native_spill_and_reflow() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(3, 8, 96),
            Arc::new(TestTermConfig {
                scrollback: 100,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "selection-spill-test",
            Box::new(std::io::sink()),
        );
        terminal.advance_bytes(b"abcdefghijklmno\r\n");
        let sequence = terminal.current_seqno();
        let points = [
            Some(SelectionAnchorCoordinate {
                row: 0,
                column: Some(3),
            }),
            Some(SelectionAnchorCoordinate {
                row: 0,
                column: Some(2),
            }),
            Some(SelectionAnchorCoordinate {
                row: 1,
                column: Some(3),
            }),
        ];
        let token = terminal
            .screen_mut()
            .capture_selection_anchor(sequence, points)
            .unwrap();
        terminal.advance_bytes("tail\r\n".repeat(8));
        assert!(terminal.screen().phys_to_stable_row_index(0) > 1);
        assert!(sink.rows.lock().unwrap().contains_key(&0));
        for cols in [5, 11, 8].iter().copied() {
            terminal.resize(test_size(3, cols, 96));
            let sequence = terminal.current_seqno();
            let refresh = terminal
                .screen()
                .selection_anchor_read_ranges(&token, sequence)
                .unwrap()
                .unwrap();
            for range in refresh {
                let read = terminal
                    .screen()
                    .capture_line_read(range)
                    .unwrap()
                    .hydrate(|| false)
                    .unwrap();
                assert!(terminal.screen().validates_line_read(&read));
                terminal
                    .screen_mut()
                    .install_line_read_layout(&read, sequence);
            }
            let reads: Vec<_> = terminal
                .screen()
                .selection_anchor_read_ranges(&token, sequence)
                .unwrap()
                .unwrap()
                .into_iter()
                .map(|range| {
                    terminal
                        .screen()
                        .capture_line_read(range)
                        .unwrap()
                        .hydrate(|| false)
                        .unwrap()
                })
                .collect();
            let refs: Vec<_> = reads.iter().collect();
            let mapped = terminal
                .screen()
                .resolve_selection_anchor_with_reads(&token, sequence, &refs)
                .unwrap()
                .unwrap();
            let start = mapped[1].unwrap();
            let end = mapped[2].unwrap();
            let read = terminal
                .screen()
                .capture_line_read(start.row..end.row + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            let mut selected = String::new();
            for (offset, line) in read.lines().enumerate() {
                let row = start.row + offset as StableRowIndex;
                for cell in line.visible_cells() {
                    if (row != start.row || cell.cell_index() >= start.column.unwrap())
                        && (row != end.row || cell.cell_index() <= end.column.unwrap())
                    {
                        selected.push_str(cell.str());
                    }
                }
            }
            assert_eq!(selected, "cdefghijkl");
            let origin = mapped[0].unwrap();
            let origin_read = terminal
                .screen()
                .capture_line_read(origin.row..origin.row + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(
                origin_read
                    .lines()
                    .next()
                    .unwrap()
                    .visible_cells()
                    .find(|cell| cell.cell_index() == origin.column.unwrap())
                    .unwrap()
                    .str(),
                "d"
            );
        }
        assert!(sink.rows.lock().unwrap().remove(&0).is_some());
        assert!(
            terminal
                .screen()
                .selection_anchor_read_ranges(&token, terminal.current_seqno())
                .unwrap()
                .is_none(),
            "pruning still revokes the source identity"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_viewport_anchor_does_not_retain_payload_or_depend_on_unrelated_fragments() {
        let originals = [
            Line::from_text(
                "abcdefghijklmnopqrstUVWXYZ10",
                &CellAttributes::blank(),
                1,
                None,
            ),
            Line::from_text("other", &CellAttributes::blank(), 1, None),
        ];
        for replaced in [0usize, 1] {
            let (screen, sink) = streamed_cold_fragment_fixture(
                &originals,
                [(replaced as StableRowIndex, originals[replaced].clone())].into(),
                20,
            );
            let read = screen
                .capture_line_read(0..1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&read));
            let fragments = screen.cold_row_fragments.as_ref().unwrap();
            let sink_owners = Arc::strong_count(&sink);
            let fragment_owners = Arc::strong_count(fragments);
            let anchor = read.capture_viewport_anchor(0).unwrap();
            assert_eq!(anchor.source, 0..1);
            assert_eq!(Arc::strong_count(&sink), sink_owners);
            assert_eq!(Arc::strong_count(fragments), fragment_owners);
            assert!(anchor.matches_fragments(&screen.cold_row_fragments));
            let mut changed = (**fragments).clone();
            changed.rows = Arc::new([(1, originals[1].clone())].into());
            assert_eq!(
                anchor.matches_fragments(&Some(Arc::new(changed.clone()))),
                replaced == 1
            );
            changed.rows = Arc::new([(0, originals[0].clone())].into());
            assert!(!anchor.matches_fragments(&Some(Arc::new(changed))));
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn canonical_context_charges_only_actual_fragment_replacements() {
        let originals = [
            Line::from_text(&"x".repeat(128), &CellAttributes::blank(), 1, None),
            Line::from_text("original", &CellAttributes::blank(), 1, None),
        ];
        let mut attrs = CellAttributes::blank();
        attrs.set_hyperlink(Some(Arc::new(termwiz::hyperlink::Hyperlink::new(format!(
            "https://example.invalid/{}",
            "a".repeat(8_192)
        )))));
        let replacement = Line::from_text("xy", &attrs, 1, None);
        let (screen, _) =
            streamed_cold_fragment_fixture(&originals, [(1, replacement.clone())].into(), 256);
        let plan = screen.capture_line_read(0..1).unwrap();
        let (layout, _) = plan
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap();
        for row in 0..2 {
            let source = if row == 1 {
                &replacement
            } else {
                &originals[row]
            };
            let mut output = source.clone();
            // Alignment certifies coordinates, not a continuation. These
            // source rows end in hard newlines, including the replacement.
            let _ = output.cells_mut_for_attr_changes_only();
            let exact = serde_json::to_vec(&originals[row]).unwrap().len()
                + if row == 1 {
                    serde_json::to_vec(&replacement).unwrap().len()
                } else {
                    0
                }
                + serde_json::to_vec(&output).unwrap().len();
            let exact = exact + std::mem::size_of::<(StableRowIndex, usize)>();
            let request = row as StableRowIndex..row as StableRowIndex + 1;
            let mut captured = screen.capture_line_read(request.clone()).unwrap();
            captured.layout = Some(Arc::clone(&layout));
            let ready = captured
                .hydrate_with_payload_limit(exact, || false)
                .unwrap_or_else(|error| panic!("row={} exact={}: {:#}", row, exact, error));
            assert_eq!(ready.payload_bytes(), exact);
            assert_eq!(ready.lines().cloned().collect::<Vec<_>>(), vec![output]);
            assert!(screen.validates_line_read(&ready));
            let mut captured = screen.capture_line_read(request).unwrap();
            captured.layout = Some(Arc::clone(&layout));
            let refused = captured
                .hydrate_with_payload_limit(exact - 1, || false)
                .err()
                .unwrap();
            assert!(refused.downcast_ref::<ColdReadPayloadLimit>().is_some());
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn streamed_cold_index_maps_100001_rows_without_retaining_decoded_history() {
        use std::cell::Cell as Counter;
        const SOURCE_ROWS: usize = 100_001;
        let sink = Arc::new(TestColdScrollbackSink::default());
        let source = Line::from_text("abcd", &CellAttributes::blank(), 1, None);
        *sink.rows.lock().unwrap() = (0..SOURCE_ROWS)
            .map(|row| (row as StableRowIndex, source.clone()))
            .collect();
        let mut screen = test_screen_with_config(
            3,
            3,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = SOURCE_ROWS;
        let checks = Counter::new(0usize);
        let cancelled = screen.capture_line_read(0..1).unwrap().hydrate(|| {
            checks.set(checks.get() + 1);
            checks.get() > 1000
        });
        assert!(cancelled.is_err());
        assert!(sink.batch_reads.load(Ordering::Relaxed) < SOURCE_ROWS as u64 / 2);
        assert!(screen.cold_visual_layout.is_none());
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let layout = read
            .layout
            .as_ref()
            .expect("large prefix must build real visual metadata");
        assert_eq!(layout.groups.len(), SOURCE_ROWS);
        assert_eq!(layout.source, 0..SOURCE_ROWS as StableRowIndex);
        assert_eq!(
            layout.visual,
            -(SOURCE_ROWS as StableRowIndex)..SOURCE_ROWS as StableRowIndex
        );
        assert!(
            read.hydrated.is_empty(),
            "indexing must retire all decoded source rows"
        );
        assert_eq!(
            read.logical_view.as_ref().unwrap().1.len(),
            2,
            "only requested logical group is retained"
        );
        assert_eq!(read.lines().next().unwrap().as_str(), "d");
        assert!(read.payload_bytes() <= ScreenLineRead::MAX_PAYLOAD_BYTES);
        assert!(screen.validates_line_read(&read));
        screen.install_line_read_layout(&read, 2);
        assert!(screen.validates_line_read(&read));
        assert!(!screen.line_read_changes_layout(&read));
        assert_eq!(
            screen.scrollback_geometry(),
            (-(SOURCE_ROWS as StableRowIndex), SOURCE_ROWS * 2 + 3)
        );
        let first = -(SOURCE_ROWS as StableRowIndex);
        let head = screen
            .capture_line_read(first..first + 2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(
            head.lines()
                .map(|line| line.as_str().into_owned())
                .collect::<Vec<_>>(),
            ["abc", "d"]
        );
        assert_eq!(
            screen
                .lines_in_stable_range(first..first + 2)
                .1
                .iter()
                .map(|line| line.as_str().into_owned())
                .collect::<Vec<_>>(),
            ["abc", "d"]
        );
        assert!(sink.store_scrollback_line(0, &source, SOURCE_ROWS));
        assert!(
            !screen.validates_line_read(&read),
            "same-key source replacement rejects a complete old index"
        );
        assert!(!screen.validates_line_read(&head));
    }

    #[cfg(feature = "use_serde")]
    #[derive(Debug)]
    struct ColdPrefetchTestSink {
        inner: TestColdScrollbackSink,
        max_batch_rows: usize,
        requests: Mutex<Vec<Range<StableRowIndex>>>,
        metadata_probes: AtomicU64,
        metadata_probe_budget: AtomicU64,
        cancel_on_read: AtomicBool,
        cancelled: AtomicBool,
        overfill: AtomicBool,
    }

    #[cfg(feature = "use_serde")]
    impl ScrollbackSpillSink for ColdPrefetchTestSink {
        fn try_capture_scrollback_interval(&self) -> crate::config::ScrollbackIntervalCapture {
            self.metadata_probes.fetch_add(1, Ordering::Relaxed);
            if self
                .metadata_probe_budget
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
                    u64::MAX => Some(left),
                    0 => None,
                    _ => Some(left - 1),
                })
                .is_err()
            {
                return crate::config::ScrollbackIntervalCapture::Busy;
            }
            self.inner.try_capture_scrollback_interval()
        }
        fn try_capture_scrollback_usage(&self) -> crate::config::ScrollbackUsageCapture {
            self.inner.try_capture_scrollback_usage()
        }
        fn store_scrollback_line(&self, row: StableRowIndex, line: &Line, limit: usize) -> bool {
            self.inner.store_scrollback_line(row, line, limit)
        }
        fn load_scrollback_line(&self, row: StableRowIndex) -> Option<Line> {
            self.inner.load_scrollback_line(row)
        }
        fn load_scrollback_lines(&self, requested: Range<StableRowIndex>) -> Vec<Line> {
            self.requests.lock().unwrap().push(requested.clone());
            assert!(requested.end - requested.start <= 32);
            let end = if self.overfill.load(Ordering::Relaxed) {
                requested.end + 1
            } else {
                requested.end
            };
            let rows = self.inner.rows.lock().unwrap();
            let result = (requested.start..end)
                .take(self.max_batch_rows)
                .map_while(|row| rows.get(&row).cloned())
                .collect();
            if self.cancel_on_read.load(Ordering::Relaxed) {
                self.cancelled.store(true, Ordering::Relaxed);
            }
            result
        }
        fn oldest_scrollback_row(&self) -> Option<StableRowIndex> {
            self.inner.oldest_scrollback_row()
        }
        fn retained_scrollback_rows(&self) -> usize {
            self.inner.retained_scrollback_rows()
        }
        fn retained_scrollback_bytes(&self) -> usize {
            self.inner.retained_scrollback_bytes()
        }
        fn snapshot_scrollback(
            &self,
            _: StableRowIndex,
            _: crate::config::ScrollbackSnapshotLimits,
        ) -> Result<crate::config::ScrollbackSnapshot, crate::config::ScrollbackSpillError>
        {
            panic!("cold prefetch must not request a full storage snapshot")
        }
        fn replace_scrollback_prefix(
            &self,
            _: Option<crate::config::ScrollbackSnapshotGeneration>,
            _: crate::config::ScrollbackPrefix<'_>,
            _: usize,
        ) -> Result<crate::config::ScrollbackReplaceCommit, crate::config::ScrollbackSpillError>
        {
            panic!("cold prefetch must not replace storage")
        }
        fn clear_scrollback(
            &self,
        ) -> Result<crate::config::ScrollbackClearCommit, crate::config::ScrollbackSpillError>
        {
            panic!("cold prefetch must not clear storage")
        }
    }

    #[cfg(feature = "use_serde")]
    fn cold_prefetch_fixture(max_batch_rows: usize) -> (Screen, Arc<ColdPrefetchTestSink>) {
        let sink = Arc::new(ColdPrefetchTestSink {
            inner: TestColdScrollbackSink::default(),
            max_batch_rows,
            requests: Mutex::new(Vec::new()),
            metadata_probes: AtomicU64::new(0),
            metadata_probe_budget: AtomicU64::new(u64::MAX),
            cancel_on_read: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            overfill: AtomicBool::new(false),
        });
        let mut attrs = CellAttributes::blank();
        attrs.set_italic(true);
        for row in 0..65 {
            let line = Line::from_text(&format!("{row:02}界e\u{301}"), &attrs, 1, None);
            assert!(sink.store_scrollback_line(row, &line, 65));
        }
        let mut screen = test_screen_with_config(
            3,
            8,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 65;
        let indexed = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&indexed));
        screen.install_line_read_layout(&indexed, 2);
        assert_eq!(
            screen.current_cold_visual_layout().unwrap().groups.len(),
            65
        );
        sink.requests.lock().unwrap().clear();
        (screen, sink)
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn synchronous_cold_text_batches_across_groups_and_preserves_resident_seam() {
        for batch_rows in [32, 2] {
            let (mut screen, sink) = cold_prefetch_fixture(batch_rows);
            let mut expected = Vec::new();
            // Independent one-group reads exercise the same wrap/fragment
            // semantics without allowing reuse across logical boundaries.
            for row in 0..68 {
                let (first, rows) = screen.lines_in_stable_range(row..row + 1);
                assert_eq!(first, row);
                assert_eq!(rows.len(), 1);
                expected.extend(rows);
            }
            assert_eq!(sink.requests.lock().unwrap().len(), 65);
            sink.requests.lock().unwrap().clear();
            let (first, actual) = screen.lines_in_stable_range(0..68);
            assert_eq!(first, 0);
            assert_eq!(
                actual, expected,
                "cold text and resident seam must be identical"
            );
            {
                let requests = sink.requests.lock().unwrap();
                assert_eq!(requests.len(), 65usize.div_ceil(batch_rows));
                assert_eq!(requests.first(), Some(&(0..32)));
                assert_eq!(requests.last(), Some(&(64..65)));
            }
            sink.requests.lock().unwrap().clear();
            let (first, subset) = screen.lines_in_stable_range(5..38);
            assert_eq!(first, 5);
            assert_eq!(subset, expected[5..38]);
            let requests = sink.requests.lock().unwrap();
            assert_eq!(requests.len(), 33usize.div_ceil(batch_rows));
            assert!(requests
                .iter()
                .all(|range| range.start >= 5 && range.end <= 38));
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn synchronous_cold_text_prefetch_preserves_soft_wrapped_groups() {
        let (mut screen, sink) = cold_prefetch_fixture(32);
        for row in (0..64).step_by(2) {
            let mut line = sink.inner.rows.lock().unwrap()[&row].clone();
            line.set_last_cell_was_wrapped(true, 3);
            assert!(sink.store_scrollback_line(row, &line, 65));
        }
        // Rebuild exact layout authority after replacing the source wrap
        // boundaries. Use the independent owned reader as the text oracle.
        screen.cold_visual_layout = None;
        let indexed = screen
            .capture_line_read(0..68)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&indexed));
        screen.install_line_read_layout(&indexed, 4);
        let layout = screen.current_cold_visual_layout().unwrap();
        assert_eq!(layout.groups.len(), 33);
        assert!(layout
            .groups
            .iter()
            .take(32)
            .all(|(source, _)| source.end - source.start == 2));
        let start = indexed.first_row();
        let mut expected = indexed.lines().cloned().collect::<Vec<_>>();
        // Owned hydration materializes resident rows, while the synchronous
        // reader preserves their source storage. Check their full cells and
        // sequence, then use that exact resident representation in the oracle.
        let resident_offset = usize::try_from(screen.phys_to_stable_row_index(0) - start).unwrap();
        assert_eq!(expected.len() - resident_offset, screen.lines.len());
        for (hydrated, resident) in expected[resident_offset..].iter_mut().zip(&screen.lines) {
            assert_eq!(
                hydrated
                    .visible_cells()
                    .map(|cell| cell.as_cell())
                    .collect::<Vec<_>>(),
                resident
                    .visible_cells()
                    .map(|cell| cell.as_cell())
                    .collect::<Vec<_>>()
            );
            assert_eq!(hydrated.current_seqno(), resident.current_seqno());
            *hydrated = resident.clone();
        }
        sink.requests.lock().unwrap().clear();
        let (first, actual) =
            screen.lines_in_stable_range(start..start + expected.len() as StableRowIndex);
        assert_eq!(first, start);
        assert_eq!(actual, expected);
        assert_eq!(sink.requests.lock().unwrap().len(), 3);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn synchronous_cold_text_rejects_overfill_and_stops_at_missing_prefix() {
        // The bad sink must be able to exceed the reader's 32-row request;
        // max_batch_rows=32 would silently cap away this negative control.
        let (mut screen, sink) = cold_prefetch_fixture(33);
        sink.overfill.store(true, Ordering::Relaxed);
        assert_eq!(sink.load_scrollback_lines(0..32).len(), 33);
        sink.requests.lock().unwrap().clear();
        assert!(screen.lines_in_stable_range(0..65).1.is_empty());
        {
            let requests = sink.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0], 0..32);
        }
        sink.overfill.store(false, Ordering::Relaxed);
        sink.requests.lock().unwrap().clear();
        let expected = screen.lines_in_stable_range(0..32).1;
        // Model an unavailable next record: a returned prefix must never be
        // relabeled as later rows or skip across the failed boundary.
        sink.inner.rows.lock().unwrap().remove(&32);
        sink.requests.lock().unwrap().clear();
        let (first, actual) = screen.lines_in_stable_range(0..65);
        assert_eq!(first, 0);
        assert_eq!(actual, expected);
        assert_eq!(*sink.requests.lock().unwrap(), [0..32, 32..64]);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_prefetch_coalesces_groups_with_exact_rows_and_charges() {
        for batch_rows in [32, 2] {
            let (screen, sink) = cold_prefetch_fixture(batch_rows);
            let mut expected = Vec::new();
            let mut expected_bytes = 0;
            // Separate logical-group reads are the non-coalesced reference.
            for row in 0..65 {
                let read = screen
                    .capture_line_read(row..row + 1)
                    .unwrap()
                    .hydrate(|| false)
                    .unwrap();
                expected.extend(read.lines().cloned());
                expected_bytes += read.payload_bytes();
            }
            assert_eq!(sink.requests.lock().unwrap().len(), 65);
            sink.requests.lock().unwrap().clear();
            let read = screen
                .capture_line_read(0..65)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(read.lines().cloned().collect::<Vec<_>>(), expected);
            assert_eq!(read.payload_bytes(), expected_bytes);
            assert!(screen.validates_line_read(&read));
            let requests = sink.requests.lock().unwrap();
            assert_eq!(requests.len(), 65usize.div_ceil(batch_rows));
            assert_eq!(requests.first(), Some(&(0..32)));
            assert_eq!(requests.last(), Some(&(64..65)));
            drop(requests);
            let replacement = Line::from_text("changed", &CellAttributes::blank(), 1, None);
            assert!(sink.store_scrollback_line(20, &replacement, 65));
            assert!(
                !screen.validates_line_read(&read),
                "same-key replacement must reject publication"
            );
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_prefetch_continues_wrapped_groups_across_batch_boundaries() {
        for batch_rows in [32, 2] {
            let (mut screen, sink) = cold_prefetch_fixture(batch_rows);
            for row in 30..33 {
                let mut line = Line::from_text("abcdefgh", &CellAttributes::blank(), 1, None);
                line.set_last_cell_was_wrapped(row < 32, 1);
                assert!(sink.store_scrollback_line(row, &line, 65));
            }
            assert!(screen.current_cold_visual_layout().is_none());
            let indexed = screen
                .capture_line_read(0..1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&indexed));
            screen.install_line_read_layout(&indexed, 3);
            let groups = &screen.current_cold_visual_layout().unwrap().groups;
            assert_eq!(groups[30], (30..33, 30..33));
            let mut expected = Vec::new();
            let mut expected_bytes = 0;
            for (_, visual) in groups {
                let read = screen
                    .capture_line_read(visual.clone())
                    .unwrap()
                    .hydrate(|| false)
                    .unwrap();
                expected.extend(read.lines().cloned());
                expected_bytes += read.payload_bytes();
            }
            sink.requests.lock().unwrap().clear();
            let read = screen
                .capture_line_read(0..65)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(read.lines().cloned().collect::<Vec<_>>(), expected);
            assert_eq!(read.payload_bytes(), expected_bytes);
            assert!(screen.validates_line_read(&read));
            assert_eq!(
                sink.requests.lock().unwrap().len(),
                65usize.div_ceil(batch_rows)
            );
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_prefetch_stops_at_selected_context_and_refuses_missing_or_excess_rows() {
        let (screen, sink) = cold_prefetch_fixture(33);
        sink.inner.rows.lock().unwrap().remove(&20);
        let read = screen
            .capture_line_read(18..20)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(read.row_count(), 2);
        assert_eq!(
            sink.requests.lock().unwrap().as_slice(),
            std::slice::from_ref(&(18..20))
        );
        sink.requests.lock().unwrap().clear();
        let error = screen
            .capture_line_read(18..21)
            .unwrap()
            .hydrate(|| false)
            .err()
            .expect("a missing row must refuse the entire read");
        assert!(error
            .to_string()
            .contains("cold logical context unavailable"));
        assert_eq!(*sink.requests.lock().unwrap(), [18..21, 20..21]);
        sink.requests.lock().unwrap().clear();
        sink.overfill.store(true, Ordering::Relaxed);
        let error = screen
            .capture_line_read(0..2)
            .unwrap()
            .hydrate(|| false)
            .err()
            .expect("an oversized sink response must be refused");
        assert!(error
            .to_string()
            .contains("cold logical context unavailable"));
        assert_eq!(
            sink.requests.lock().unwrap().as_slice(),
            std::slice::from_ref(&(0..2))
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_prefetch_cancels_before_read_and_after_a_short_batch() {
        let (screen, sink) = cold_prefetch_fixture(2);
        assert!(screen
            .capture_line_read(0..65)
            .unwrap()
            .hydrate(|| true)
            .is_err());
        assert!(sink.requests.lock().unwrap().is_empty());
        sink.cancel_on_read.store(true, Ordering::Relaxed);
        let error = screen
            .capture_line_read(0..65)
            .unwrap()
            .hydrate(|| sink.cancelled.load(Ordering::Relaxed))
            .err()
            .expect("cancellation during the first batch must stop continuation");
        assert!(error.to_string().contains("cold read cancelled"));
        assert_eq!(
            sink.requests.lock().unwrap().as_slice(),
            std::slice::from_ref(&(0..32))
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_prefetch_preserves_fragment_charges_and_payload_boundary() {
        let (mut screen, sink) = cold_prefetch_fixture(32);
        let crate::config::ScrollbackIntervalCapture::Ready(interval) =
            sink.try_capture_scrollback_interval()
        else {
            panic!("fixture interval must be available");
        };
        screen.cold_row_fragments = Some(Arc::new(ColdRowFragments {
            sink: sink.clone(),
            interval,
            rows: Arc::new(
                [(
                    31,
                    Line::from_text("换界", &CellAttributes::blank(), 1, None),
                )]
                .into(),
            ),
            aligned_frontier: 65,
            aligned_source_start: 0,
            cols: 8,
            dpi: 96,
            policy: screen.resize_wrap_policy,
        }));
        let mut expected = Vec::new();
        let mut expected_bytes = 0;
        for row in 0..64 {
            let read = screen
                .capture_line_read(row..row + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            expected.extend(read.lines().cloned());
            expected_bytes += read.payload_bytes();
        }
        sink.requests.lock().unwrap().clear();
        let read = screen
            .capture_line_read(0..64)
            .unwrap()
            .hydrate_with_payload_limit(expected_bytes, || false)
            .unwrap();
        assert_eq!(read.lines().cloned().collect::<Vec<_>>(), expected);
        assert_eq!(read.lines().nth(31).unwrap().as_str(), "换界");
        assert_eq!(read.payload_bytes(), expected_bytes);
        assert!(screen.validates_line_read(&read));
        assert_eq!(*sink.requests.lock().unwrap(), [0..32, 32..64]);
        assert!(screen
            .capture_line_read(0..64)
            .unwrap()
            .hydrate_with_payload_limit(expected_bytes - 1, || false)
            .is_err());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn owned_line_read_reuses_capture_interval_and_rechecks_before_io() {
        let (screen, sink) = cold_prefetch_fixture(32);
        let canonical = screen.cold_visual_layout.as_ref().unwrap();
        assert!(!canonical.stored_physical());
        assert!(screen.cold_geometry_index.is_none());
        assert!(screen.stored_physical_layout.is_none());
        sink.requests.lock().unwrap().clear();
        sink.metadata_probe_budget.store(0, Ordering::Relaxed);
        assert!(screen
            .capture_line_read(17..18)
            .err()
            .unwrap()
            .is::<ColdReadMetadataBusy>());
        assert!(sink.requests.lock().unwrap().is_empty());

        let mut last_read = None;
        for (requested, row) in [
            (17..18, 17),
            (StableRowIndex::MIN..StableRowIndex::MIN + 1, 0),
        ] {
            sink.metadata_probes.store(0, Ordering::Relaxed);
            sink.metadata_probe_budget.store(1, Ordering::Relaxed);
            let captured = screen.capture_line_read(requested.clone()).unwrap();
            assert_eq!(
                sink.metadata_probes.load(Ordering::Relaxed),
                1,
                "one coherent capture must not re-probe and lose its canonical cache"
            );
            assert!(Arc::ptr_eq(captured.layout.as_ref().unwrap(), canonical));
            assert_eq!(captured.first_row(), row);
            sink.requests.lock().unwrap().clear();
            assert!(captured
                .hydrate(|| false)
                .err()
                .unwrap()
                .is::<ColdReadMetadataBusy>());
            assert!(
                sink.requests.lock().unwrap().is_empty(),
                "busy worker preflight must refuse before backing IO"
            );

            // A fresh attempt needs one capture probe and one worker probe.
            // Neither stage may discard the canonical layout and reindex it.
            sink.metadata_probes.store(0, Ordering::Relaxed);
            sink.metadata_probe_budget.store(2, Ordering::Relaxed);
            let captured = screen.capture_line_read(requested).unwrap();
            assert!(Arc::ptr_eq(captured.layout.as_ref().unwrap(), canonical));
            let read = captured.hydrate(|| false).unwrap();
            assert_eq!(sink.metadata_probes.load(Ordering::Relaxed), 2);
            assert_eq!(
                sink.requests.lock().unwrap().as_slice(),
                std::slice::from_ref(&(row..row + 1)),
                "worker preflight must not trigger a 65-group payload reindex"
            );
            assert_eq!(
                read.lines().next().unwrap().as_str(),
                format!("{row:02}界e\u{301}")
            );
            assert!(
                !screen.validates_line_read(&read),
                "publication still needs fresh metadata authority"
            );
            sink.metadata_probe_budget
                .store(u64::MAX, Ordering::Relaxed);
            assert!(screen.validates_line_read(&read));
            last_read = Some(read);
        }
        assert!(sink.store_scrollback_line(
            0,
            &Line::from_text("new source", &CellAttributes::blank(), 3, None),
            65
        ));
        assert!(
            !screen.validates_line_read(&last_read.unwrap()),
            "same-key destructive source replacement cannot reuse the earlier captured authority"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn owned_line_read_payload_boundary_and_resident_mutation() {
        let mut screen = test_screen(3, 8, 96);
        screen.lines[0] = Line::from_text("actual row", &CellAttributes::blank(), 1, None);
        let bytes = serde_json::to_vec(&screen.lines[0]).unwrap().len();
        assert!(
            !screen.validates_line_read(&screen.capture_line_read(0..1).unwrap()),
            "uncounted resident plans cannot publish"
        );
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate_with_payload_limit(bytes, || false)
            .unwrap();
        assert_eq!(read.payload_bytes(), bytes);
        assert_eq!(read.lines().next().unwrap().as_str(), "actual row");
        assert!(screen.validates_line_read(&read));
        assert!(!screen.clone().validates_line_read(&read));
        assert!(screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate_with_payload_limit(bytes - 1, || false)
            .is_err());
        assert!(screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| true)
            .is_err());
        screen.lines[0] = Line::from_text("changed", &CellAttributes::blank(), 2, None);
        assert!(!screen.validates_line_read(&read));
        assert!(
            read.hydrate(|| false).is_err(),
            "a read cannot amplify its retained rows by hydrating twice"
        );
    }

    /// A read of history rows stays publishable when a busy pane spills them
    /// to cold storage before it publishes: they are still the rows read. A
    /// row that was visible when read must stay resident (ft-ukqe3).
    #[cfg(feature = "use_serde")]
    #[test]
    fn line_read_survives_its_history_rows_spilling_but_not_its_visible_rows() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            scrollback: 64,
            scrollback_tier: crate::config::ScrollbackTierConfig {
                enabled: true,
                hot_lines: 4,
                warm_max_bytes: 0,
            },
            cold_sink: Some(sink.clone()),
            ..TestTermConfig::default()
        });
        let mut terminal = crate::Terminal::new(
            test_size(3, 20, 96),
            config,
            "FrankenTerm",
            "spilled-read-test",
            Box::new(std::io::sink()),
        );
        for index in 0..12 {
            terminal.advance_bytes(format!("row {index}\r\n").as_bytes());
        }
        let screen = terminal.screen();
        let hot_top = screen.phys_to_stable_row_index(0);
        let visible_top =
            screen.phys_to_stable_row_index(screen.lines.len() - screen.physical_rows);
        assert!(
            visible_top - hot_top >= 2,
            "the fixture keeps history rows resident"
        );
        let history = screen
            .capture_line_read(hot_top..hot_top + 2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let visible = screen
            .capture_line_read(visible_top..visible_top + 1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&history));
        assert!(screen.validates_line_read(&visible));

        // Two more lines spill the two oldest hot rows to cold storage.
        terminal.advance_bytes(b"row 12\r\nrow 13\r\n");
        assert!(
            terminal.screen().phys_to_stable_row_index(0) >= hot_top + 2,
            "the history rows spilled"
        );
        assert!(
            terminal.screen().validates_line_read(&history),
            "spilled history rows are still the rows read"
        );

        // Spill the once-visible row as well: it was not history when read.
        for index in 14..24 {
            terminal.advance_bytes(format!("row {index}\r\n").as_bytes());
        }
        assert!(terminal.screen().phys_to_stable_row_index(0) > visible_top);
        assert!(!terminal.screen().validates_line_read(&visible));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn owned_line_read_checks_requested_rows_before_clamping() {
        let screen = test_screen(3, 8, 96);
        assert!(screen
            .capture_line_read(0..ScreenLineRead::MAX_ROWS as StableRowIndex)
            .is_ok());
        assert!(screen
            .capture_line_read(0..ScreenLineRead::MAX_ROWS as StableRowIndex + 1)
            .is_err());
        let read = screen
            .capture_line_read(-10..-8)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(read.first_row(), 0);
        assert_eq!(read.row_count(), 2);
        assert!(screen.validates_line_read(&read));
        let read = screen
            .capture_line_read(100..102)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(read.first_row(), 1);
        assert_eq!(read.row_count(), 2);
        assert!(screen.validates_line_read(&read));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn owned_line_read_capture_budget_is_shared_before_clustered_clone() {
        let mut screen = test_screen(3, 8, 96);
        screen.lines[0] = Line::from_text(&"x".repeat(4096), &CellAttributes::blank(), 1, None);
        screen.lines[0].compress_for_scrollback();
        let mut bytes = usize::MAX;
        let mut work = 65_536;
        let _ = screen.lines[0]
            .try_clone_for_snapshot(&mut bytes, &mut work)
            .unwrap();
        let cost = usize::MAX - bytes;
        assert!(cost >= 4096);
        let mut budget = LineReadCaptureBudget {
            bytes_left: cost - 1,
            work_left: 65_536,
        };
        assert!(screen
            .capture_line_read_with_budget(0..1, &mut budget)
            .is_err());
        assert_eq!(budget.bytes_left, cost - 1);
        let mut budget = LineReadCaptureBudget {
            bytes_left: cost,
            work_left: 65_536,
        };
        let first = screen
            .capture_line_read_with_budget(0..1, &mut budget)
            .unwrap();
        assert_eq!(budget.bytes_left, 0);
        assert!(
            screen
                .capture_line_read_with_budget(0..1, &mut budget)
                .is_err(),
            "separate ranges cannot reset the request budget"
        );
        drop(first);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn owned_line_read_cold_interval_busy_trim_and_replacement() {
        use crate::config::{
            ScrollbackIntervalCapture, ScrollbackIntervalIdentity, ScrollbackSpillSink,
        };
        #[derive(Debug)]
        struct Sink {
            state: Mutex<(ScrollbackIntervalIdentity, BTreeMap<StableRowIndex, Line>)>,
            io_gate: Mutex<()>,
            reads: AtomicU64,
            synchronous_metadata_calls_remaining: AtomicU64,
            entered: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        }
        impl ScrollbackSpillSink for Sink {
            fn store_scrollback_line(&self, _: StableRowIndex, _: &Line, _: usize) -> bool {
                false
            }
            fn load_scrollback_line(&self, row: StableRowIndex) -> Option<Line> {
                self.reads.fetch_add(1, Ordering::Relaxed);
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    entered.send(()).unwrap();
                }
                let _io_gate = self.io_gate.lock().unwrap();
                self.state.lock().unwrap().1.get(&row).cloned()
            }
            fn oldest_scrollback_row(&self) -> Option<StableRowIndex> {
                assert_eq!(
                    self.synchronous_metadata_calls_remaining.compare_exchange(
                        1,
                        0,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ),
                    Ok(1),
                    "owned reads must not call the blocking metadata accessor"
                );
                self.state
                    .lock()
                    .unwrap()
                    .1
                    .first_key_value()
                    .map(|(row, _)| *row)
            }
            fn retained_scrollback_rows(&self) -> usize {
                panic!("blocking metadata accessor")
            }
            fn retained_scrollback_bytes(&self) -> usize {
                panic!("blocking metadata accessor")
            }
            fn snapshot_scrollback(
                &self,
                _: StableRowIndex,
                _: crate::config::ScrollbackSnapshotLimits,
            ) -> Result<crate::config::ScrollbackSnapshot, crate::config::ScrollbackSpillError>
            {
                panic!("bounded read must not request a full snapshot")
            }
            fn replace_scrollback_prefix(
                &self,
                _: Option<crate::config::ScrollbackSnapshotGeneration>,
                _: crate::config::ScrollbackPrefix<'_>,
                _: usize,
            ) -> Result<crate::config::ScrollbackReplaceCommit, crate::config::ScrollbackSpillError>
            {
                panic!("read must not replace storage")
            }
            fn clear_scrollback(
                &self,
            ) -> Result<crate::config::ScrollbackClearCommit, crate::config::ScrollbackSpillError>
            {
                panic!("read must not clear storage")
            }
            fn try_capture_scrollback_interval(&self) -> ScrollbackIntervalCapture {
                let Ok(state) = self.state.try_lock() else {
                    return ScrollbackIntervalCapture::Busy;
                };
                let range = state
                    .1
                    .first_key_value()
                    .zip(state.1.last_key_value())
                    .map(|((first, _), (last, _))| *first..*last + 1);
                state.0.capture(range)
            }
            fn try_capture_scrollback_usage(&self) -> crate::config::ScrollbackUsageCapture {
                let Ok(state) = self.state.try_lock() else {
                    return crate::config::ScrollbackUsageCapture::Busy;
                };
                let count = state.1.len();
                let bytes = state.1.values().map(Screen::estimate_line_bytes).sum();
                crate::config::ScrollbackUsageCapture::Ready(crate::config::ScrollbackUsage {
                    rows: count,
                    bytes,
                })
            }
        }
        let sink = Arc::new(Sink {
            state: Mutex::new((
                ScrollbackIntervalIdentity::default(),
                (-1..4)
                    .map(|row| {
                        (
                            row,
                            Line::from_text(
                                &format!("cold-{row}"),
                                &CellAttributes::blank(),
                                1,
                                None,
                            ),
                        )
                    })
                    .collect(),
            )),
            io_gate: Mutex::new(()),
            reads: AtomicU64::new(0),
            synchronous_metadata_calls_remaining: AtomicU64::new(0),
            entered: Mutex::new(None),
        });
        let mut screen = test_screen_with_config(
            3,
            8,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.stable_row_index_offset = 4;
        let plan = screen.capture_line_read(1..6).unwrap();
        assert_eq!(
            sink.reads.load(Ordering::Relaxed),
            0,
            "capture performs no backing reads"
        );
        let read = std::thread::spawn(move || plan.hydrate(|| false))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(read.first_row(), 1);
        assert_eq!(read.row_count(), 5);
        assert_eq!(
            read.lines()
                .take(3)
                .map(|line| line.as_str().to_string())
                .collect::<Vec<_>>(),
            ["cold-1", "cold-2", "cold-3"]
        );
        assert!(screen.validates_line_read(&read));
        {
            let _busy = sink.state.lock().unwrap();
            assert!(screen.capture_line_read(1..2).is_err());
            assert!(!screen.validates_line_read(&read));
            assert_eq!(
                screen.try_validate_line_read(&read),
                Err(ColdReadMetadataBusy)
            );
            assert!(
                screen.capture_line_read(4..5).is_ok(),
                "resident capture does not wait for backing IO"
            );
        }
        assert_eq!(screen.try_validate_line_read(&read), Ok(true));
        sink.state.lock().unwrap().1.remove(&-1);
        assert!(
            !screen.validates_line_read(&read),
            "a whole-prefix visual index must be rebuilt after prefix trim"
        );
        // Retention trims a contiguous prefix; an interior hole cannot be
        // represented by the sink's interval witness.
        sink.state.lock().unwrap().1.remove(&0);
        sink.state.lock().unwrap().1.remove(&1);
        assert!(!screen.validates_line_read(&read));
        let read = screen
            .capture_line_read(2..4)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        sink.state.lock().unwrap().0 = ScrollbackIntervalIdentity::default();
        assert!(
            !screen.validates_line_read(&read),
            "same-coordinate replacement is a new authority"
        );
        let plan = screen.capture_line_read(2..5).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        *sink.entered.lock().unwrap() = Some(entered_tx);
        // Storage IO can block while its nonblocking interval metadata remains
        // available. Holding `state` would instead refuse hydration at preflight
        // and never exercise the owned plan's independence from Screen guards.
        let blocked_io = sink.io_gate.lock().unwrap();
        let worker = std::thread::spawn(move || plan.hydrate(|| false));
        let entered = entered_rx.recv_timeout(std::time::Duration::from_secs(5));
        // Mutate the real Screen while storage is blocked: no terminal/Screen
        // guard can have escaped in the owned plan.
        screen.lines[0] = Line::from_text("main remains live", &CellAttributes::blank(), 3, None);
        assert!(screen.capture_line_read(4..5).is_ok());
        drop(blocked_io);
        let read = worker.join().unwrap().unwrap();
        assert!(entered.is_ok(), "worker reached backing IO");
        assert!(
            !screen.validates_line_read(&read),
            "resident mutation during IO rejects publication"
        );

        // Real worker-side reflow with complete predecessor/successor context:
        // 4-column source rows occupy the same two coordinates at width5.
        let mut first = Line::from_text("abcd", &CellAttributes::blank(), 4, None);
        first.set_last_cell_was_wrapped(true, 4);
        {
            let mut state = sink.state.lock().unwrap();
            state.0 = ScrollbackIntervalIdentity::default();
            state.1 = vec![
                (0, first),
                (
                    1,
                    Line::from_text("efgh", &CellAttributes::blank(), 4, None),
                ),
            ]
            .into_iter()
            .collect();
        }
        screen.stable_row_index_offset = 2;
        screen.physical_cols = 5;
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(
            read.lines().next().unwrap().as_str(),
            "abcde",
            "successor context contributes its first cell"
        );
        assert!(screen.validates_line_read(&read));
        let read = screen
            .capture_line_read(1..2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(
            read.lines().next().unwrap().as_str(),
            "fgh",
            "predecessor context shifts cells without shifting row identity"
        );
        assert!(screen.validates_line_read(&read));
        screen.physical_cols = 3;
        assert!(
            !screen.validates_line_read(&read),
            "width witness rejects pre-resize layout"
        );
        let plan = screen.capture_line_read(0..2).unwrap();
        let failure = plan.failure_witness();
        assert!(failure.matches(&screen));
        let read = plan.hydrate(|| false).unwrap();
        assert!(screen.validates_line_read(&read));
        screen.install_line_read_layout(&read, 5);
        assert_eq!(screen.scrollback_top_stable_row(), -1);
        assert_eq!(screen.reachable_scrollback_rows(), screen.lines.len() + 3);
        let read = screen
            .capture_line_read(-1..2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(read.first_row(), -1);
        assert_eq!(
            read.lines()
                .map(|line| line.as_str().to_string())
                .collect::<Vec<_>>(),
            ["abc", "def", "gh"]
        );
        // The synchronous semantic API needs authoritative metadata even when
        // storage is busy. Permit exactly its one metadata read; owned capture,
        // hydration, publication and later native checks retain the panic guard.
        sink.synchronous_metadata_calls_remaining
            .store(1, Ordering::Relaxed);
        let (first, lines) = screen.lines_in_stable_range(-1..2);
        assert_eq!(
            sink.synchronous_metadata_calls_remaining
                .load(Ordering::Relaxed),
            0
        );
        assert_eq!(first, -1);
        assert_eq!(
            lines
                .iter()
                .map(|line| line.as_str().to_string())
                .collect::<Vec<_>>(),
            ["abc", "def", "gh"]
        );
        assert_eq!(
            sink.state
                .lock()
                .unwrap()
                .1
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [0, 1],
            "visual remapping never rewrites stored keys"
        );
        assert!(
            !failure.matches(&screen),
            "publishing a new layout invalidates an old remembered failure"
        );
        let failure = screen.capture_line_read(0..1).unwrap().failure_witness();
        assert!(failure.matches(&screen));
        screen.physical_cols = 5;
        assert!(
            !failure.matches(&screen),
            "a new width can retry a previously refused layout"
        );
        screen.physical_cols = 3;
        sink.state.lock().unwrap().0 = ScrollbackIntervalIdentity::default();
        assert!(
            !failure.matches(&screen),
            "same-coordinate replacement invalidates remembered failure"
        );
        // An unrelated trailing cold/resident seam must not suppress earlier
        // complete logical groups, including groups whose row count changes.
        let mut tail = Line::from_text("part", &CellAttributes::blank(), 6, None);
        tail.set_last_cell_was_wrapped(true, 6);
        {
            let mut state = sink.state.lock().unwrap();
            state.0 = ScrollbackIntervalIdentity::default();
            state.1 = vec![
                (
                    0,
                    Line::from_text("older", &CellAttributes::blank(), 6, None),
                ),
                (1, tail),
            ]
            .into_iter()
            .collect();
        }
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(read.lines().next().unwrap().as_str(), "er");
        assert!(screen.validates_line_read(&read));
        screen.install_line_read_layout(&read, 6);
        assert_eq!(screen.scrollback_top_stable_row(), -1);
        assert_eq!(screen.get_changed_stable_rows(-1..1, 5), [-1, 0]);
        let before_reads = sink.reads.load(Ordering::Relaxed);
        let indexed = screen
            .capture_line_read(-1..0)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(indexed.lines().next().unwrap().as_str(), "old");
        assert_eq!(
            sink.reads.load(Ordering::Relaxed) - before_reads,
            1,
            "index reuse reads only the intersecting source group, not the trailing seam"
        );
        assert_eq!(
            indexed.cached_lines(-1..1).unwrap().1.len(),
            2,
            "logical context survives a partial viewport request"
        );
        assert!(
            screen
                .capture_line_read(1..2)
                .unwrap()
                .hydrate(|| false)
                .is_err(),
            "seam remains explicitly unavailable until its atomic transaction"
        );
        assert_eq!(screen.refresh_cold_source_observation(), Ok(Some(true)));
        assert_eq!(screen.refresh_cold_source_observation(), Ok(Some(false)));
        sink.state.lock().unwrap().0 = ScrollbackIntervalIdentity::default();
        assert_eq!(
            screen.refresh_cold_source_observation(),
            Ok(Some(true)),
            "same bounds with new source lineage changes wire authority"
        );
        {
            let _busy = sink.state.lock().unwrap();
            assert_eq!(
                screen.refresh_cold_source_observation(),
                Err(ColdReadMetadataBusy)
            );
        }
        // A full-index budget failure is a one-time optimization refusal,
        // not a permanent refusal of a small previously admissible read.
        {
            let mut state = sink.state.lock().unwrap();
            state.0 = ScrollbackIntervalIdentity::default();
            state.1 = (0..41)
                .map(|row| {
                    (
                        row,
                        Line::from_text("small", &CellAttributes::blank(), 7, None),
                    )
                })
                .collect();
            state.1.insert(
                0,
                Line::from_text(&"x".repeat(64 * 1024), &CellAttributes::blank(), 7, None),
            );
        }
        screen.stable_row_index_offset = 41;
        screen.physical_cols = 8;
        assert_eq!(screen.refresh_cold_source_observation(), Ok(Some(true)));
        let plan = screen.capture_line_read(40..41).unwrap();
        let failure = plan.failure_witness();
        assert!(plan
            .hydrate_with_payload_limit(16 * 1024, || false)
            .is_err());
        assert!(failure.retry_without_index());
        let fallback = screen.capture_line_read(40..41).unwrap();
        assert!(!fallback.failure_witness().retry_without_index());
        let fallback = fallback
            .hydrate_with_payload_limit(16 * 1024, || false)
            .unwrap();
        assert_eq!(fallback.first_row(), 40);
        assert_eq!(fallback.lines().next().unwrap().as_str(), "small");
        assert!(screen.validates_line_read(&fallback));
        assert!(
            fallback.layout.is_none(),
            "fallback does not claim a complete geometry index"
        );
        // A slower worker captured before a count-changing extension cannot
        // replace the newer map, even though its immutable source rows remain.
        let mut head = Line::from_text("abcd", &CellAttributes::blank(), 9, None);
        head.set_last_cell_was_wrapped(true, 9);
        {
            let mut state = sink.state.lock().unwrap();
            state.0 = ScrollbackIntervalIdentity::default();
            state.1 = vec![
                (0, head),
                (
                    1,
                    Line::from_text("efgh", &CellAttributes::blank(), 9, None),
                ),
            ]
            .into_iter()
            .collect();
        }
        screen.physical_cols = 3;
        screen.stable_row_index_offset = 2;
        assert!(screen.refresh_cold_source_observation().unwrap().is_some());
        let initial = screen
            .capture_line_read(0..2)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        screen.install_line_read_layout(&initial, 100);
        let older = screen.capture_line_read(0..1).unwrap();
        sink.state.lock().unwrap().1.insert(
            2,
            Line::from_text("ijklmn", &CellAttributes::blank(), 9, None),
        );
        screen.stable_row_index_offset = 3;
        let newer = screen
            .capture_line_read(2..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&newer));
        screen.install_line_read_layout(&newer, 101);
        assert_eq!(screen.scrollback_top_stable_row(), -2);
        let older = older.hydrate(|| false).unwrap();
        assert!(
            !screen.validates_line_read(&older),
            "retained source is not authority to roll back a shifted layout"
        );
        // ft-wpgjw: the installed reflowed layout is anchored at the oldest
        // cold row, so evicting that row is a coordinate change.
        assert_eq!(screen.refresh_cold_source_coordinates(), Ok(Some(false)));
        sink.state.lock().unwrap().1.remove(&0);
        assert_eq!(
            screen.refresh_cold_source_coordinates(),
            Ok(Some(true)),
            "eviction under an installed cold visual layout moves coordinates"
        );
    }

    #[test]
    fn coordinate_witness_preserves_append_but_rejects_other_models() {
        let mut screen = test_screen(3, 8, 96);
        let witness = screen.capture_coordinate_witness();
        assert!(screen.matches_coordinate_witness(&witness.clone()));
        assert!(!screen.clone().matches_coordinate_witness(&witness));
        assert!(!test_screen(3, 8, 96).matches_coordinate_witness(&witness));
        // Includes hot retention eviction: stable coordinates of retained
        // rows survive, but this witness deliberately does not certify retention.
        for seq in 1..=64 {
            screen.scroll_up(&(0..3), 1, seq, CellAttributes::blank(), bidi_mode());
            assert!(screen.matches_coordinate_witness(&witness));
        }
        screen.scroll_down(&(0..3), 1, 65, CellAttributes::blank(), bidi_mode());
        assert!(!screen.matches_coordinate_witness(&witness));
    }

    #[test]
    fn layout_witness_survives_full_screen_and_scroll_region_output() {
        for engine in [GridEngine::Legacy, GridEngine::Page] {
            for allow_scrollback in [true, false] {
                for region in [0..4, 0..3, 1..3] {
                    let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
                        grid_engine: Some(engine),
                        ..TestTermConfig::default()
                    });
                    let mut screen = Screen::new(
                        test_size(4, 8, 96),
                        &config,
                        allow_scrollback,
                        0,
                        bidi_mode(),
                    );
                    let layout = screen.capture_layout_witness();
                    let coordinates = screen.capture_coordinate_witness();
                    screen.scroll_up(&region, 1, 1, CellAttributes::blank(), bidi_mode());
                    assert!(screen.matches_layout_witness(&layout));
                    if !allow_scrollback || region != (0..4) {
                        assert!(
                            !screen.matches_coordinate_witness(&coordinates),
                            "moving row contents must still invalidate coordinate witnesses"
                        );
                    }
                    let coordinates = screen.capture_coordinate_witness();
                    screen.scroll_down(&region, 1, 2, CellAttributes::blank(), bidi_mode());
                    assert!(screen.matches_layout_witness(&layout));
                    assert!(!screen.matches_coordinate_witness(&coordinates));
                    assert_eq!(screen.grid_engine(), engine);
                }
            }
        }
    }

    #[test]
    fn layout_witness_rejects_other_models_and_structural_aba() {
        for engine in [GridEngine::Legacy, GridEngine::Page] {
            let mut screen = test_screen_with_config(
                3,
                8,
                96,
                TestTermConfig {
                    grid_engine: Some(engine),
                    ..TestTermConfig::default()
                },
            );
            let witness = screen.capture_layout_witness();
            assert!(screen.matches_layout_witness(&witness.clone()));
            assert!(!screen.clone().matches_layout_witness(&witness));
            assert!(!test_screen(3, 8, 96).matches_layout_witness(&witness));
            let cursor = screen.resize(test_size(3, 8, 96), test_cursor(0, 0, 1), 1, false);
            assert!(screen.matches_layout_witness(&witness));
            let cursor = screen.resize(test_size(3, 4, 96), cursor, 2, false);
            screen.resize(test_size(3, 8, 96), cursor, 3, false);
            assert!(!screen.matches_layout_witness(&witness));
            let witness = screen.capture_layout_witness();
            screen.erase_scrollback().unwrap();
            assert!(!screen.matches_layout_witness(&witness));
            let witness = screen.capture_layout_witness();
            let config = Arc::clone(&screen.config);
            screen.set_config(&config);
            assert!(!screen.matches_layout_witness(&witness));
        }
    }

    #[test]
    fn coordinate_witness_rejects_resize_clear_and_config_aba() {
        let mut screen = test_screen(3, 8, 96);
        let witness = screen.capture_coordinate_witness();
        let cursor = test_cursor(0, 0, 1);
        let cursor = screen.resize(test_size(3, 8, 96), cursor, 1, false);
        assert!(screen.matches_coordinate_witness(&witness));
        let cursor = screen.resize(test_size(3, 4, 96), cursor, 2, false);
        screen.resize(test_size(3, 8, 96), cursor, 3, false);
        assert!(!screen.matches_coordinate_witness(&witness));
        let witness = screen.capture_coordinate_witness();
        screen.erase_scrollback().unwrap();
        assert!(!screen.matches_coordinate_witness(&witness));
        let witness = screen.capture_coordinate_witness();
        let config = Arc::clone(&screen.config);
        screen.set_config(&config);
        assert!(!screen.matches_coordinate_witness(&witness));
    }

    #[test]
    fn coordinate_witness_never_calls_sink_accessors() {
        #[derive(Debug)]
        struct NoSinkAccess;
        impl TerminalConfiguration for NoSinkAccess {
            fn color_palette(&self) -> ColorPalette {
                ColorPalette::default()
            }
            fn scrollback_spill_sink(&self) -> Option<Arc<dyn ScrollbackSpillSink>> {
                panic!("coordinate capture/validation must not access the sink");
            }
        }
        let mut screen = test_screen(3, 8, 96);
        // Install directly to isolate the two methods under test from setup.
        screen.config = Arc::new(NoSinkAccess);
        let witness = screen.capture_coordinate_witness();
        assert!(screen.matches_coordinate_witness(&witness));
        screen.physical_cols += 1;
        assert!(!screen.matches_coordinate_witness(&witness));
    }

    #[test]
    // The empty (`2..2`) and reversed (`2..1`) ranges are the deliberate inputs
    // under test — `stable_range` must clamp both to `0..0`. The literals trip
    // the deny-by-default `clippy::reversed_empty_ranges` correctness lint.
    #[allow(clippy::reversed_empty_ranges)]
    fn stable_range_rejects_empty_and_reversed_ranges() {
        let screen = test_screen(3, 8, 96);

        assert_eq!(screen.stable_range(&(2..2)), 0..0);
        assert_eq!(screen.stable_range(&(2..1)), 0..0);
    }

    #[test]
    fn stable_range_clamps_to_the_requested_row_count() {
        let mut screen = test_screen(5, 8, 96);
        screen.stable_row_index_offset = 10;

        assert_eq!(screen.stable_range(&(11..14)), 1..4);
        assert_eq!(screen.stable_range(&(9..12)), 0..3);
        assert_eq!(screen.stable_range(&(14..16)), 3..5);
        assert_eq!(screen.stable_range(&(16..18)), 3..5);
        assert_eq!(screen.stable_range(&(15..16)), 4..5);
        assert_eq!(screen.stable_range(&(9..16)), 0..5);
        assert_eq!(
            screen.stable_range(&(StableRowIndex::MIN..StableRowIndex::MAX)),
            0..5
        );
    }

    #[test]
    #[allow(clippy::reversed_empty_ranges)]
    fn dirty_rows_intersect_instead_of_clamping_to_nearby_resident_rows() {
        let mut screen = test_screen(5, 8, 96);
        screen.stable_row_index_offset = 10;
        for line in &mut screen.lines {
            line.update_last_change_seqno(7);
        }

        for range in [-2..0, 0..10, 15..16, 16..18, 12..12, 12..11] {
            assert!(
                screen.get_changed_stable_rows(range.clone(), 6).is_empty(),
                "{:?}",
                range
            );
        }
        for (range, expected) in [
            (9..12, vec![10, 11]),
            (14..16, vec![14]),
            (11..14, vec![11, 12, 13]),
            (
                StableRowIndex::MIN..StableRowIndex::MAX,
                vec![10, 11, 12, 13, 14],
            ),
        ] {
            assert_eq!(
                screen.get_changed_stable_rows(range.clone(), 6),
                expected,
                "{range:?}"
            );
            assert!(screen.get_changed_stable_rows(range, 7).is_empty());
        }
    }

    #[test]
    #[allow(clippy::reversed_empty_ranges)]
    fn page_dirty_queries_preserve_bounds_without_materializing_history() {
        for engine in [GridEngine::Legacy, GridEngine::Page] {
            let mut screen = test_screen_with_history(engine);
            let first = screen.phys_to_stable_row_index(0);
            let visible = screen.phys_row(0);
            let start = screen.phys_to_stable_row_index(visible);
            let end = screen.phys_to_stable_row_index(screen.lines.len());
            assert_eq!(
                screen.get_changed_stable_rows(start..end, 19),
                (start..end).collect::<Vec<_>>()
            );
            assert!(screen.get_changed_stable_rows(start..end, 20).is_empty());
            for range in [
                first - 2..first,
                end..end + 2,
                start..start,
                start + 1..start,
            ] {
                assert!(screen.get_changed_stable_rows(range, 19).is_empty());
            }
            assert_eq!(screen.cached_page_views(), 0);

            screen.touch_phys_row(visible + 1, 21);
            assert_eq!(screen.get_changed_stable_rows(start..end, 20), [start + 1]);
            assert_eq!(screen.cached_page_views(), 0);
            screen.lines[visible + 2].update_last_change_seqno(22);
            screen.touch_phys_row(0, 23);
            assert_eq!(
                screen.get_changed_stable_rows(start..end, 20),
                [start + 1, start + 2]
            );
            assert_eq!(
                screen.get_changed_stable_rows(StableRowIndex::MIN..StableRowIndex::MAX, 20),
                [first, start + 1, start + 2]
            );
            let edited_views = usize::from(engine == GridEngine::Page);
            assert_eq!(screen.cached_page_views(), edited_views);

            screen.touch_all_rows(24);
            assert_eq!(
                screen.get_changed_stable_rows(start..end, 23),
                (start..end).collect::<Vec<_>>()
            );
            assert!(screen.get_changed_stable_rows(start..end, 24).is_empty());
            assert_eq!(screen.cached_page_views(), edited_views);
        }
    }

    #[test]
    fn stable_range_excludes_unrepresentable_resident_rows() {
        let max_offset = usize::try_from(StableRowIndex::MAX).unwrap();
        for (offset, expected_rows) in [(max_offset - 1, 1), (max_offset, 0), (max_offset + 1, 0)] {
            let mut screen = test_screen(3, 8, 96);
            screen.stable_row_index_offset = offset;
            let requested = (StableRowIndex::MAX - 2)..StableRowIndex::MAX;
            let physical = screen.stable_range(&requested);
            let (first, lines) = screen.lines_in_stable_range(requested);

            assert_eq!(physical, 0..expected_rows, "offset {offset}");
            assert_eq!(lines.len(), expected_rows, "offset {offset}");
            if expected_rows != 0 {
                assert_eq!(first, screen.phys_to_stable_row_index(physical.start));
            }
        }
    }

    #[test]
    fn stable_row_conversions_reject_unrepresentable_offsets() {
        let mut screen = test_screen(3, 8, 96);
        screen.stable_row_index_offset = usize::try_from(StableRowIndex::MAX)
            .unwrap()
            .saturating_add(1);

        assert_eq!(screen.stable_row_to_phys(0), None);
        assert_eq!(screen.phys_to_stable_row_index(0), StableRowIndex::MAX);
    }

    #[test]
    fn stable_row_offset_helpers_saturate_at_numeric_limits() {
        let mut screen = test_screen(3, 8, 96);
        screen.stable_row_index_offset = usize::MAX;

        assert_eq!(
            screen.stable_row_index_for_removed_top(1),
            StableRowIndex::MAX
        );
        screen.advance_stable_row_index_offset(1);
        assert_eq!(screen.stable_row_index_offset, usize::MAX);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_wrap_rows_enforces_plan_limit_and_preserves_seam() {
        let line = Line::from_text("abcdefghijkl", &CellAttributes::blank(), 7, None);
        let policy = ResizeWrapPolicy::default();
        assert!(Screen::wrap_cold_logical_line(line.clone(), 4, 7, policy, false, 2).is_none());
        let rows = Screen::wrap_cold_logical_line(line, 4, 7, policy, true, 3)
            .expect("exact row budget is admitted");
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(Line::last_cell_was_wrapped));
        assert_eq!(
            rows.iter().map(Line::as_str).collect::<String>(),
            "abcdefghijkl"
        );
        assert!(Screen::wrap_cold_logical_line(Line::new(7), 4, 7, policy, false, 0).is_none());
        assert!(
            Screen::wrap_cold_logical_line(Line::new(7), 4, 7, policy, true, 0)
                .expect("empty aligned seam requires no output rows")
                .is_empty()
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_wrap_rows_counts_natural_breaks_before_output_admission() {
        let line = Line::from_text("one one one one", &CellAttributes::blank(), 7, None);
        assert_eq!(line.len().div_ceil(6), 3);
        let policy = ResizeWrapPolicy::default();
        assert!(Screen::wrap_cold_logical_line(line.clone(), 6, 7, policy, false, 3).is_none());
        let rows = Screen::wrap_cold_logical_line(line, 6, 7, policy, false, 4)
            .expect("actual four-row word layout fits its budget");
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows.iter().map(Line::as_str).collect::<String>(),
            "one one one one"
        );
        assert!(!rows.last().unwrap().last_cell_was_wrapped());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_wrap_aligned_seam_preserves_trailing_space() {
        let line = Line::from_text("abc def ", &CellAttributes::blank(), 7, None);
        let policy = ResizeWrapPolicy::default();
        let rows = Screen::wrap_cold_logical_line(line, 4, 7, policy, true, 4)
            .expect("aligned seam layout fits budget");
        let concatenated: String = rows.iter().map(Line::as_str).collect();
        assert_eq!(
            concatenated, "abc def ",
            "aligned cold seam wrap must preserve trailing separator space"
        );
    }

    #[cfg(feature = "use_serde")]
    fn stored_physical_fixture(
        cold_rows: usize,
        retention: usize,
    ) -> (Screen, Arc<TestColdScrollbackSink>) {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut screen = test_screen_with_config(
            4,
            20,
            96,
            TestTermConfig {
                scrollback: retention + 1,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        for row in 0..cold_rows {
            let mut line = Line::from_text(
                ["café e\u{301} ", "中文🙂", " tail  "][row % 3],
                &CellAttributes::blank(),
                1,
                None,
            );
            line.set_last_cell_was_wrapped(row % 3 != 2, 1);
            assert!(screen.record_scrollback_spill(row as StableRowIndex, &line, 1));
            screen.advance_stable_row_index_offset(1);
        }
        screen.lines[0] = Line::from_text("resident tail", &CellAttributes::blank(), 1, None);
        (screen, sink)
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_identity_publication_preserves_rows_and_rejects_reflow() {
        let (mut screen, _) = stored_physical_fixture(9, 32);
        let read = screen
            .capture_line_read(0..1)
            .unwrap()
            .with_requested_physical_rows_only()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        assert!(screen.line_read_changes_layout(&read));
        assert!(screen.line_read_preserves_coordinates(&read));
        screen.install_line_read_layout(&read, 2);
        assert!(!screen.line_read_changes_layout(&read));
        assert!(screen.line_read_preserves_coordinates(&read));

        screen.resize(test_size(4, 7, 96), test_cursor(0, 0, 1), 3, false);
        assert!(!screen.validates_line_read(&read));
        let reflow = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&reflow));
        assert!(screen.line_read_changes_layout(&reflow));
        assert!(!screen.line_read_preserves_coordinates(&reflow));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_first_large_prefix_read_decodes_only_requested_groups() {
        let (mut screen, sink) = stored_physical_fixture(20_001, 30_000);
        let requested = 19_969..19_997;
        let expected: Vec<_> = requested
            .clone()
            .map(|row| sink.load_scrollback_line(row).unwrap())
            .collect();
        let captured = screen.capture_line_read(requested.clone()).unwrap();
        assert!(captured.layout.as_ref().unwrap().stored_physical());
        assert_eq!(
            sink.batch_reads.load(Ordering::Relaxed),
            0,
            "capture must perform no cold IO"
        );
        let ready = captured.hydrate(|| false).unwrap();
        assert_eq!(ready.cold_context, Some(19_968..19_998));
        // This sink deliberately returns two rows per call. Reading the full
        // prefix would require 10,001 calls; only these ten groups are loaded.
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 15);
        assert_eq!(ready.lines().cloned().collect::<Vec<_>>(), expected);
        assert!(screen.validates_line_read(&ready));
        screen.install_line_read_layout(&ready, 2);
        assert_eq!(screen.lines_in_stable_range(requested).1, expected);
        assert!(screen.validates_line_read(&ready));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_row_copy_does_not_reload_the_surrounding_paragraph() {
        let (mut screen, sink) = stored_physical_fixture(0, 2048);
        for row in 0..1024 {
            let mut line = Line::from_text("界e\u{301} tail  ", &CellAttributes::blank(), 1, None);
            line.set_last_cell_was_wrapped(row != 1023, 1);
            assert!(screen.record_scrollback_spill(row, &line, 1));
            screen.advance_stable_row_index_offset(1);
        }
        let requested = 128..192;
        let full = screen
            .capture_line_read(requested.clone())
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(full.cached_lines(0..1024).is_some());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 512);
        // Establish the mapping before checking that a subsequent scoped
        // payload read preserves it; the fixture starts without one installed.
        screen.install_line_read_layout(&full, 2);
        assert!(screen.validates_line_read(&full));
        sink.batch_reads.store(0, Ordering::Relaxed);
        let ready = screen
            .capture_line_read(requested.clone())
            .unwrap()
            .with_requested_physical_rows_only()
            .hydrate(|| false)
            .unwrap();
        // The sink returns at most two rows per call: exactly 64 rows, rather
        // than the 1,024-row paragraph, must cross the payload read boundary.
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 32);
        assert_eq!(ready.cold_context, Some(requested.clone()));
        assert!(ready.cached_lines(0..1024).is_none());
        assert_eq!(
            ready.lines().cloned().collect::<Vec<_>>(),
            full.lines().cloned().collect::<Vec<_>>()
        );
        assert!(ready.lines().all(Line::last_cell_was_wrapped));
        assert!(ready.payload_bytes() < full.payload_bytes());
        assert!(screen.validates_line_read(&ready));
        assert!(!screen.line_read_changes_layout(&ready));

        let seam = screen
            .capture_line_read(1023..1025)
            .unwrap()
            .with_requested_physical_rows_only()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(seam.row_count(), 2);
        assert_eq!(seam.lines().last().unwrap(), &screen.lines[0]);
        assert!(screen.validates_line_read(&seam));
        assert!(screen
            .capture_line_read(requested.clone())
            .unwrap()
            .with_requested_physical_rows_only()
            .hydrate_with_payload_limit(1, || false)
            .is_err());
        sink.batch_reads.store(0, Ordering::Relaxed);
        assert!(screen
            .capture_line_read(requested)
            .unwrap()
            .with_requested_physical_rows_only()
            .hydrate(|| true)
            .is_err());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        sink.rows.lock().unwrap().retain(|row, _| *row > 128);
        assert!(!screen.validates_line_read(&ready));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_layout_comparison_does_not_turn_busy_storage_into_a_layout_change() {
        let (mut screen, sink) = stored_physical_fixture(3, 32);
        let read = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&read));
        screen.install_line_read_layout(&read, 2);
        assert!(!screen.line_read_changes_layout(&read));
        let sequence = screen.cold_visual_layout_seqno();

        // Model contention starting after the caller's successful source
        // validation. The old comparison sees None and reports a new layout.
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        assert!(screen.current_cold_visual_layout().is_none());
        assert!(!screen.line_read_changes_layout(&read));
        assert_eq!(screen.cold_visual_layout_seqno(), sequence);
        assert!(
            !screen.validates_line_read(&read),
            "stable geometry must not grant source authority while storage is busy"
        );

        sink.force_busy_probe.store(false, Ordering::Relaxed);
        assert!(screen.validates_line_read(&read));
        assert!(sink.store_scrollback_line(
            0,
            &Line::from_text("changed", &CellAttributes::blank(), 3, None),
            32,
        ));
        assert!(!screen.line_read_changes_layout(&read));
        assert!(
            !screen.validates_line_read(&read),
            "same-coordinate content replacement must still reject the old read"
        );

        // A real coordinate change remains a layout change even when the
        // sink cannot currently answer. It must not reuse the old mapping.
        screen.physical_cols = 11;
        screen.invalidate_coordinate_witnesses();
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        assert!(screen.line_read_changes_layout(&read));
        assert!(!screen.validates_line_read(&read));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_geometry_count_reuse_preserves_trim_width_and_policy_distinctions() {
        let mut styled = CellAttributes::blank();
        styled.set_italic(true);
        let mut fallback = MonospaceKpCostModel::terminal_default();
        fallback.max_dp_states = 0;
        for model in [MonospaceKpCostModel::terminal_default(), fallback] {
            for cols in [0, 1, 3, 5, 12] {
                let mut counts = ColdGeometryRowCounts::new(cols, model);
                let mut scratch = LineWrapWidthPrefixScratch::default();
                let first = LineWrapGeometry::capture(
                    &Line::from_text("abcdefgh    ", &CellAttributes::blank(), 1, None),
                    usize::MAX,
                )
                .unwrap();
                let same = LineWrapGeometry::capture(
                    &Line::from_text("different   ", &styled, 2, None),
                    usize::MAX,
                )
                .unwrap();
                // Equal column counts alone do not authorize reuse: the last
                // non-space token is part of the exact key.
                assert_ne!(first, same);
                let mut prior = None;
                for text in [
                    "abcdefgh    ",
                    "12345678    ",
                    "different   ",
                    "界界界界    ",
                    "界界界界    ",
                    "e\u{301}",
                    "a",
                    "",
                    " ",
                    "abcdefghzzzz",
                ] {
                    let line = Line::from_text(text, &styled, 3, None);
                    let geometry = LineWrapGeometry::capture(&line, usize::MAX).unwrap();
                    let expected =
                        geometry.row_count(cols, model, &mut LineWrapWidthPrefixScratch::default());
                    let reuse_expected = prior.as_ref() == Some(&geometry);
                    prior = Some(geometry.clone());
                    let before = (counts.plans, counts.reuses);
                    assert_eq!(
                        counts.count(geometry, &mut scratch, usize::MAX),
                        Some(expected)
                    );
                    assert_eq!(counts.reuses - before.1, usize::from(reuse_expected));
                    assert_eq!(counts.plans - before.0, usize::from(!reuse_expected));
                }
            }
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_geometry_count_reuse_evicts_before_pressure_and_keeps_planner_admission() {
        let geometry = LineWrapGeometry::capture(
            &Line::from_text("abcdefghijkl  ", &CellAttributes::blank(), 1, None),
            usize::MAX,
        )
        .unwrap();
        let cols = 3;
        let model = MonospaceKpCostModel::terminal_default();
        let mut counts = ColdGeometryRowCounts::new(cols, model);
        let mut scratch = LineWrapWidthPrefixScratch::default();
        let expected = counts
            .count(geometry.clone(), &mut scratch, usize::MAX)
            .unwrap();
        let retained = geometry.retained_bytes();
        assert_eq!(counts.retained_bytes(), retained);
        assert_eq!(counts.reserve(2 * retained, Some(retained)), retained);
        assert_eq!(counts.retained_bytes(), retained);
        let baseline = retained
            + geometry
                .planning_bytes_upper_bound(cols, model, &scratch)
                .unwrap();
        assert_eq!(
            counts.count(geometry.clone(), &mut scratch, baseline - 1),
            None
        );
        assert_eq!(counts.reuses, 0, "a hit cannot bypass baseline admission");
        assert_eq!(
            counts.count(geometry.clone(), &mut scratch, baseline),
            Some(expected)
        );
        assert_eq!(counts.reuses, 1);

        // The next geometry fits without the optional entry. Drop the old
        // allocation first, then admit the same operation at its exact limit.
        assert_eq!(counts.reserve(retained, Some(retained)), retained);
        assert_eq!(counts.retained_bytes(), 0);
        assert_eq!(
            counts.count(geometry.clone(), &mut scratch, baseline),
            Some(expected)
        );
        assert_eq!(counts.plans, 2);
        assert_eq!(counts.reserve(usize::MAX, None), usize::MAX);
        assert_eq!(
            counts.retained_bytes(),
            0,
            "overflow evicts before baseline validation"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_pages_preserve_snapshots_across_append_and_eviction() {
        fn capture(screen: &Screen) -> ColdGeometrySnapshot {
            let index = screen.cold_geometry_index.as_ref().unwrap();
            let mut budget = LineReadCaptureBudget::default();
            let work_before = budget.work_left;
            let snapshot = screen
                .capture_cold_geometry(&index.sink, &index.interval, index.source.end, &mut budget)
                .unwrap();
            assert_eq!(work_before - budget.work_left, snapshot.pages.len());
            assert_eq!(snapshot.rows().count(), snapshot.row_count);
            let mut refused = LineReadCaptureBudget {
                bytes_left: ScreenLineRead::MAX_PAYLOAD_BYTES,
                work_left: snapshot.pages.len() - 1,
            };
            assert!(
                screen
                    .capture_cold_geometry(
                        &index.sink,
                        &index.interval,
                        index.source.end,
                        &mut refused,
                    )
                    .is_none()
            );
            snapshot
        }
        let mut terminal = crate::Terminal::new(
            test_size(4, 8, 96),
            Arc::new(TestTermConfig {
                scrollback: 700,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "geometry-page-isolation",
            Box::new(std::io::sink()),
        );
        for _ in 0..600 {
            terminal.advance_bytes(b"x\r\n");
        }
        let before = capture(terminal.screen());
        let expected: Vec<_> = before.rows().map(|row| row.geometry.clone()).collect();
        assert_ne!(
            before.pages.last().unwrap().rows.len(),
            ColdGeometryIndex::PAGE_ROWS
        );
        for _ in 0..200 {
            terminal.advance_bytes(b"yyyy\r\n");
        }
        let partial = capture(terminal.screen());
        assert!(partial.head_skip > 0);
        assert!(Arc::ptr_eq(&before.pages[0], &partial.pages[0]));
        assert!(!Arc::ptr_eq(&before.pages[2], &partial.pages[2]));
        for _ in 0..800 {
            terminal.advance_bytes(b"zz\r\n");
        }
        let after = capture(terminal.screen());
        assert!(after.source.start > before.source.end);
        assert_eq!(
            before
                .rows()
                .map(|row| row.geometry.clone())
                .collect::<Vec<_>>(),
            expected
        );
        let index = terminal.screen().cold_geometry_index.as_ref().unwrap();
        assert_eq!(
            index.geometry_bytes,
            index
                .pages
                .iter()
                .map(|page| page.geometry_bytes)
                .sum::<usize>()
        );
        assert!(
            index.pages.len() <= 4,
            "evicted pages must leave the live index"
        );

        // Optional geometry can be dropped independently of durable history.
        // Rebuilding must retain a partial suffix, without authorizing it as a
        // complete index until older uncaptured rows have all been evicted.
        terminal.screen_mut().cold_geometry_index = None;
        terminal.advance_bytes(b"new\r\n");
        let screen = terminal.screen();
        let partial = screen.cold_geometry_index.as_ref().unwrap();
        assert!(partial.source.start > partial.interval.rows().unwrap().start);
        assert!(screen
            .capture_cold_geometry(
                &partial.sink,
                &partial.interval,
                partial.source.end,
                &mut LineReadCaptureBudget::default(),
            )
            .is_none());
        for _ in 0..800 {
            terminal.advance_bytes(b"ok\r\n");
        }
        let recovered = capture(terminal.screen());
        assert!(recovered.row_count > 0);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_above_capture_row_budget_avoids_payload_fallback() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(4, 8, 96),
            Arc::new(TestTermConfig {
                scrollback: 100_000,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "large-cold-geometry-test",
            Box::new(std::io::sink()),
        );
        for _ in 0..65_550 {
            terminal.advance_bytes(b"x\r\n");
        }
        terminal.resize(test_size(4, 7, 96));
        let screen = terminal.screen();
        let index = screen
            .cold_geometry_index
            .as_ref()
            .expect("short rows must retain their admitted geometry");
        assert!(index.source.end - index.source.start > 65_536);
        sink.batch_reads.store(0, Ordering::Relaxed);
        let plan = screen.capture_line_read(0..1).unwrap();
        assert!(plan.layout.is_none(), "the width changed");
        assert!(
            plan.geometry.is_some(),
            "a one-row viewport must not decode the entire cold history merely because its compact index exceeds 65536 rows"
        );
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        let ready = plan.hydrate(|| false).unwrap();
        assert_eq!(ready.lines().next().unwrap().as_str(), "x");
        assert!(sink.batch_reads.load(Ordering::Relaxed) <= 1);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_ragged_native_history_matches_streamed_viewports() {
        fn verify_selection(
            screen: &mut Screen,
            token: &ScreenSelectionAnchor,
            sequence: SequenceNo,
            expected: &str,
            padding: usize,
        ) {
            // Match the resize worker: bootstrap the new-width index from the
            // oldest retained row before querying the token's logical group.
            // Without an index, selection refresh requests the cold tail,
            // which may end inside the unfinished cold/hot seam group.
            let mut prepared = screen
                .capture_line_read(StableRowIndex::MIN..StableRowIndex::MIN + 1)
                .unwrap()
                .prepare_cold_layout(|| false)
                .unwrap();
            assert!(screen.validates_prepared_cold_layout(&prepared).unwrap());
            assert!(screen
                .install_prepared_cold_layout(&mut prepared, sequence)
                .unwrap());
            let ranges = screen
                .selection_anchor_read_ranges(token, sequence)
                .unwrap()
                .unwrap();
            let reads: Vec<_> = ranges
                .into_iter()
                .map(|range| {
                    screen
                        .capture_line_read(range)
                        .unwrap()
                        .hydrate(|| false)
                        .unwrap()
                })
                .collect();
            let refs: Vec<_> = reads.iter().collect();
            let points = screen
                .resolve_selection_anchor_with_reads(token, sequence, &refs)
                .unwrap()
                .expect("full-corpus cold selection must survive reflow");
            let start = points[1].unwrap();
            let end = points[2].unwrap();
            assert_eq!(points[0], points[1]);
            let read = screen
                .capture_line_read(start.row..end.row + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert!(screen.validates_line_read(&read));
            let mut text = String::new();
            let mut last_len = None;
            for (offset, line) in read.lines().enumerate() {
                let row = read.first_row() + offset as StableRowIndex;
                if row < start.row || row > end.row {
                    continue;
                }
                for cell in line.visible_cells() {
                    if (row != start.row || cell.cell_index() >= start.column.unwrap())
                        && (row != end.row || cell.cell_index() <= end.column.unwrap())
                    {
                        text.push_str(cell.str());
                    }
                }
                if row == end.row {
                    last_len = Some(line.len());
                }
            }
            assert_eq!(text.trim_end(), expected);
            assert_eq!(end.column, Some(last_len.unwrap() - 1 + padding));
        }

        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(24, 80, 96),
            Arc::new(TestTermConfig {
                scrollback: 100_000,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "ragged-cold-geometry-test",
            Box::new(std::io::sink()),
        );
        let mut selected_source = None;
        let mut expected_selection = String::new();
        for i in 0..10_000 {
            if i % 13 == 0 {
                terminal.advance_bytes(b"\r\n");
            }
            let text = format!(
                "RAGGED_{i:05} {}{} END_{i:05}\r\n",
                "ab 界 e\u{301} 🚀 xy\u{a0}z ".repeat((i * 37) % 61),
                "q".repeat((i * 19) % 73),
            );
            let start = terminal
                .screen()
                .visible_row_to_stable_row(terminal.cursor_pos().y);
            terminal.advance_bytes(text.as_bytes());
            if i == 4_806 {
                selected_source = Some(
                    start
                        ..terminal
                            .screen()
                            .visible_row_to_stable_row(terminal.cursor_pos().y),
                );
                expected_selection = text.trim_end_matches("\r\n").to_owned();
            }
        }
        // No further parser input: reproduce the native frozen corpus at its
        // actual middle paragraph, not a short history or a moving hot tail.
        assert_eq!(expected_selection.len(), 241);
        let selected_source = selected_source.unwrap();
        let retained_source: Vec<_> = sink
            .rows
            .lock()
            .unwrap()
            .range(selected_source.clone())
            .map(|(&row, line)| (row, line.clone()))
            .collect();
        assert_eq!(
            retained_source.len(),
            (selected_source.end - selected_source.start) as usize
        );
        let initial = terminal
            .screen()
            .capture_line_read(selected_source.clone())
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let sequence = terminal.current_seqno();
        assert!(terminal.screen().validates_line_read(&initial));
        terminal
            .screen_mut()
            .install_line_read_layout(&initial, sequence);
        let rows: Vec<_> = initial.lines().collect();
        let first = rows
            .iter()
            .position(|line| line.as_str().starts_with("RAGGED_04806"))
            .unwrap();
        let last = rows
            .iter()
            .position(|line| line.as_str().contains("END_04806"))
            .unwrap();
        assert!(!rows[last].last_cell_was_wrapped());
        let origin = anchor_point(0, initial.first_row() + first as StableRowIndex);
        let tokens: Vec<_> = [0, 1, 2]
            .iter()
            .copied()
            .map(|padding| {
                terminal
                    .screen_mut()
                    .capture_selection_anchor_with_reads(
                        sequence,
                        [
                            origin,
                            origin,
                            anchor_point(
                                rows[last].len() - 1 + padding,
                                initial.first_row() + last as StableRowIndex,
                            ),
                        ],
                        &[&initial],
                    )
                    .unwrap()
                    .unwrap()
            })
            .collect();
        terminal.resize(test_size(21, 69, 96));
        let screen = terminal.screen();
        let plan = screen.capture_line_read(0..24).unwrap();
        assert!(
            plan.geometry.as_ref().unwrap().row_count > 65_536,
            "exercise the actual ragged native workload above the old capture limit"
        );
        sink.batch_reads.store(0, Ordering::Relaxed);
        let (layout, _) = plan
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .expect("ragged history must retain its admitted compact geometry");
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        let (reference, _) = plan
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap();
        assert_eq!(layout.source, reference.source);
        assert_eq!(layout.visual, reference.visual);
        assert_eq!(layout.groups, reference.groups);
        for top in [0, layout.visual.end / 3, layout.visual.end - 24] {
            let mut fast = screen.capture_line_read(top..top + 24).unwrap();
            fast.layout = Some(layout.clone());
            let fast = fast.hydrate(|| false).unwrap();
            let mut slow = screen.capture_line_read(top..top + 24).unwrap();
            slow.geometry = None;
            slow.layout = Some(reference.clone());
            let slow = slow.hydrate(|| false).unwrap();
            assert_eq!(fast.first_row(), slow.first_row());
            assert_eq!(
                fast.lines().cloned().collect::<Vec<_>>(),
                slow.lines().cloned().collect::<Vec<_>>(),
                "historical viewport at {top}"
            );
        }
        let sequence = terminal.current_seqno();
        for (padding, token) in tokens.iter().enumerate() {
            verify_selection(
                terminal.screen_mut(),
                token,
                sequence,
                &expected_selection,
                padding,
            );
        }
        for (rows, cols) in [(24, 80), (30, 106)] {
            terminal.resize(test_size(rows, cols, 96));
            let sequence = terminal.current_seqno();
            for (padding, token) in tokens.iter().enumerate() {
                verify_selection(
                    terminal.screen_mut(),
                    token,
                    sequence,
                    &expected_selection,
                    padding,
                );
            }
        }
        let after: Vec<_> = sink
            .rows
            .lock()
            .unwrap()
            .range(selected_source)
            .map(|(&row, line)| (row, line.clone()))
            .collect();
        assert_eq!(
            after, retained_source,
            "resize must neither prune nor rewrite the selected cold source"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_repeated_resize_preserves_late_visible_history() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(8, 80, 96),
            Arc::new(TestTermConfig {
                scrollback: 10_000,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "repeated-cold-geometry-test",
            Box::new(std::io::sink()),
        );
        let mut original = String::new();
        for i in 0..96 {
            if i % 13 == 0 {
                terminal.advance_bytes(b"\r\n");
            }
            let record = format!(
                "ROW_{i:03} {}{} END_{i:03}",
                "ab 界 e\u{301} 🚀 xy\u{a0}z ".repeat((i * 7) % 17),
                "q".repeat((i * 19) % 37),
            );
            original.push_str(&record);
            terminal.advance_bytes(record.as_bytes());
            terminal.advance_bytes(b"\r\n");
        }
        let mut visible_seams = 0;
        for cols in [31, 113, 47, 80, 31, 80] {
            terminal.resize(test_size(8, cols, 96));
            // Match LocalPane's resize transaction: settle the paragraph
            // crossing the storage boundary before publishing its index.
            if let Some(seam) = terminal.capture_cold_seam_reflow().unwrap() {
                let mut seam = seam.hydrate(|| false).unwrap();
                if seam.is_ready() {
                    let cursor = terminal.cursor_pos();
                    let cursor_row = terminal.screen().phys_row(cursor.y);
                    let cursor_text = terminal.screen().lines[cursor_row].clone();
                    let history_rows =
                        terminal.screen().lines.len() - terminal.screen().physical_rows;
                    if seam.resident.len() > history_rows {
                        visible_seams += 1;
                        // Off-lock work must lose authority if the cursor
                        // moves into the paragraph, even without a text edit.
                        terminal.advance_bytes(b"\x1b[1;1H");
                        let sequence = terminal.current_seqno() + 1;
                        assert!(!terminal
                            .install_cold_seam_reflow(&mut seam, sequence)
                            .unwrap());
                        terminal.advance_bytes(
                            format!("\x1b[{};{}H", cursor.y + 1, cursor.x + 1).as_bytes(),
                        );
                        // A saved cursor can change during preparation while
                        // the live cursor returns to exactly its old position.
                        assert!(terminal.screen().saved_cursor.is_none());
                        terminal.advance_bytes(b"\x1b[1;1H\x1b7");
                        terminal.advance_bytes(
                            format!("\x1b[{};{}H", cursor.y + 1, cursor.x + 1).as_bytes(),
                        );
                        let sequence = terminal.current_seqno() + 1;
                        assert!(!terminal
                            .install_cold_seam_reflow(&mut seam, sequence)
                            .unwrap());
                        assert!(terminal.capture_cold_seam_reflow().unwrap().is_none());
                        terminal.screen_mut().saved_cursor = None;
                    }
                    let sequence = terminal.current_seqno();
                    let point = SelectionAnchorCoordinate {
                        row: terminal.screen().phys_to_stable_row_index(0),
                        column: Some(0),
                    };
                    let selection = terminal
                        .screen_mut()
                        .capture_selection_anchor(sequence, [Some(point); 3])
                        .unwrap();
                    let selected_cell = terminal.screen().lines[0]
                        .visible_cells()
                        .next()
                        .unwrap()
                        .str()
                        .to_string();
                    let sequence = terminal.current_seqno() + 1;
                    assert!(terminal
                        .install_cold_seam_reflow(&mut seam, sequence)
                        .unwrap());
                    terminal.increment_seqno();
                    assert_eq!(terminal.cursor_pos().x, cursor.x);
                    assert_eq!(terminal.cursor_pos().y, cursor.y);
                    assert_eq!(terminal.screen().lines[cursor_row], cursor_text);
                    // The commit transports the live token through the exact
                    // replacement, including a resident point becoming cold.
                    let refresh = terminal
                        .screen()
                        .selection_anchor_read_ranges(&selection, sequence)
                        .unwrap()
                        .expect("seam must preserve the source identity");
                    for range in refresh {
                        let read = terminal
                            .screen()
                            .capture_line_read(range)
                            .unwrap()
                            .hydrate(|| false)
                            .unwrap();
                        assert!(terminal.screen().validates_line_read(&read));
                        terminal
                            .screen_mut()
                            .install_line_read_layout(&read, sequence);
                    }
                    let reads: Vec<_> = terminal
                        .screen()
                        .selection_anchor_read_ranges(&selection, sequence)
                        .unwrap()
                        .unwrap()
                        .into_iter()
                        .map(|range| {
                            terminal
                                .screen()
                                .capture_line_read(range)
                                .unwrap()
                                .hydrate(|| false)
                                .unwrap()
                        })
                        .collect();
                    let refs: Vec<_> = reads.iter().collect();
                    let points = terminal
                        .screen()
                        .resolve_selection_anchor_with_reads(&selection, sequence, &refs)
                        .unwrap()
                        .unwrap();
                    assert!(points.iter().all(|mapped| *mapped == points[0]));
                    let mapped = points[0].unwrap();
                    let read = terminal
                        .screen()
                        .capture_line_read(mapped.row..mapped.row + 1)
                        .unwrap()
                        .hydrate(|| false)
                        .unwrap();
                    let line = read.lines().next().unwrap();
                    assert_eq!(
                        line.visible_cells()
                            .find(|cell| cell.cell_index() == mapped.column.unwrap())
                            .unwrap()
                            .str(),
                        selected_cell
                    );
                }
            }
            let plan = terminal.screen().capture_line_read(0..8).unwrap();
            let (reference, _) = plan
                .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
                .unwrap();
            let mut prepared = plan.prepare_cold_layout(|| false).unwrap();
            let sequence = terminal.current_seqno();
            assert!(terminal
                .screen_mut()
                .install_prepared_cold_layout(&mut prepared, sequence)
                .unwrap());
            let screen = terminal.screen();
            for top in [
                reference.visual.start,
                reference.visual.start + (reference.visual.end - reference.visual.start) / 2,
                reference.visual.end - 4,
            ] {
                let fast = screen.capture_line_read(top..top + 8).unwrap();
                if fast.resident_first <= reference.visual.end {
                    let layout = fast
                        .layout
                        .as_ref()
                        .expect("indexed viewport must reuse layout");
                    assert_eq!(layout.source, reference.source);
                    assert_eq!(layout.visual, reference.visual);
                    assert_eq!(layout.groups, reference.groups);
                }
                let fast = fast.hydrate(|| false).unwrap_or_else(|error| {
                    panic!(
                        "visible history unavailable at width {}, row {}: {}",
                        cols, top, error
                    )
                });
                assert_eq!(fast.row_count(), 8, "visible viewport must be complete");
                let visible: String = fast.lines().map(|line| line.as_str()).collect();
                assert!(!visible.is_empty());
                assert!(
                    original.contains(&visible),
                    "visible text must match original corpus"
                );
                let mut slow = screen.capture_line_read(top..top + 8).unwrap();
                slow.geometry = None;
                if slow.resident_first <= reference.visual.end {
                    slow.layout = Some(reference.clone());
                }
                let slow = slow.hydrate(|| false).unwrap();
                assert_eq!(fast.first_row(), slow.first_row());
                assert_eq!(
                    fast.lines().cloned().collect::<Vec<_>>(),
                    slow.lines().cloned().collect::<Vec<_>>(),
                    "late-visible history at width {cols}, row {top}"
                );
                assert!(screen.validates_line_read(&fast));
            }
        }
        assert!(
            visible_seams > 0,
            "exercise a seam inside the visible screen"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn active_cursor_cold_paragraph_remains_readable_after_resize() {
        for (columns, suffix) in [(13, "TAIL"), (17, "TAIL"), (31, "TAIL"), (13, "TAIL界")] {
            for prepared in [false, true] {
                assert_active_cursor_cold_paragraph_after_resize(columns, suffix, prepared);
            }
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn active_cursor_cold_paragraph_preserves_trailing_spaces() {
        for prepared in [false, true] {
            assert_active_cursor_cold_paragraph_after_resize(13, "TAIL ", prepared);
            assert_active_cursor_cold_paragraph_after_resize(17, "TAIL   ", prepared);
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn active_cursor_all_space_paragraph_preserves_insertion_spaces() {
        for count in [159, 160, 161] {
            for columns in [13, 17, 31] {
                for prepared in [false, true] {
                    assert_all_space_paragraph_after_resize(count, columns, prepared);
                }
            }
        }
    }

    #[cfg(feature = "use_serde")]
    fn assert_all_space_paragraph_after_resize(count: usize, columns: usize, prepared: bool) {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(4, 20, 96),
            Arc::new(TestTermConfig {
                scrollback: 10_000,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "active-all-space-paragraph-test",
            Box::new(std::io::sink()),
        );
        let original = " ".repeat(count);
        terminal.advance_bytes(original.as_bytes());
        let size = test_size(4, columns, 96);
        if prepared {
            let mut preparation = terminal.capture_reflow_preparation(size).unwrap();
            assert!(preparation.prepare(|| false));
            terminal.resize_with_prepared_reflow(size, Some(&mut preparation));
            assert!(preparation.was_applied());
        } else {
            terminal.resize(size);
        }
        let mut seam = terminal
            .capture_cold_seam_reflow()
            .unwrap()
            .expect("capture the all-space active paragraph")
            .hydrate(|| false)
            .unwrap();
        let sequence = terminal.current_seqno() + 1;
        assert!(terminal
            .install_cold_seam_reflow(&mut seam, sequence)
            .unwrap());
        terminal.increment_seqno();
        terminal.advance_bytes(b"!");
        let mut layout = terminal
            .screen()
            .capture_line_read(0..1)
            .unwrap()
            .prepare_cold_layout(|| false)
            .unwrap();
        let sequence = terminal.current_seqno();
        assert!(terminal
            .screen_mut()
            .install_prepared_cold_layout(&mut layout, sequence)
            .unwrap());
        let screen = terminal.screen();
        let start = screen.scrollback_top_stable_row();
        let end = screen.phys_to_stable_row_index(screen.lines.len());
        let all = screen
            .capture_line_read(start..end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let actual: String = all.lines().map(Line::as_str).collect();
        assert_eq!(
            actual,
            format!("{original}!"),
            "count={count}, columns={columns}, prepared={prepared}"
        );
    }

    #[cfg(feature = "use_serde")]
    fn assert_active_cursor_cold_paragraph_after_resize(
        columns: usize,
        suffix: &str,
        use_prepared: bool,
    ) {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(4, 20, 96),
            Arc::new(TestTermConfig {
                scrollback: 10_000,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "active-cold-paragraph-test",
            Box::new(std::io::sink()),
        );
        let original = format!("{}{suffix}", "0123456789 ab 界 e\u{301} 🚀 ".repeat(40));
        terminal.advance_bytes(original.as_bytes());
        let size = test_size(4, columns, 96);
        if use_prepared {
            let mut prepared = terminal.capture_reflow_preparation(size).unwrap();
            assert!(prepared.prepare(|| false));
            terminal.resize_with_prepared_reflow(size, Some(&mut prepared));
            assert!(prepared.was_applied());
        } else {
            terminal.resize(size);
        }
        let resident_text: String = terminal.screen().lines.iter().map(Line::as_str).collect();
        assert!(
            resident_text.ends_with(suffix),
            "resize must preserve the active suffix before cold seam preparation: suffix={:?}, cursor={:?}, tail={:?}",
            suffix,
            terminal.cursor_pos(),
            terminal.screen().lines.back().map(Line::as_str)
        );
        // A resize that fills the final row leaves the cursor as the wrap
        // pending after its last grapheme (ft-3e1yj).
        let pending = terminal.wrap_pending();
        let mut stale = terminal
            .capture_cold_seam_reflow()
            .unwrap()
            .expect("capture before cursor movement")
            .hydrate(|| false)
            .unwrap();
        let before = terminal.cursor_pos();
        assert!(before.y > 0);
        // Vertical movement keeps the cursor's column; it cancels a pending
        // wrap.
        terminal.advance_bytes(b"\x1b[A");
        let sequence = terminal.current_seqno() + 1;
        assert!(!terminal
            .install_cold_seam_reflow(&mut stale, sequence)
            .unwrap());
        terminal.advance_bytes(b"\x1b[B");
        assert_eq!(terminal.cursor_pos().x, before.x);
        assert_eq!(terminal.cursor_pos().y, before.y);
        let sequence = terminal.current_seqno() + 1;
        assert!(
            !terminal
                .install_cold_seam_reflow(&mut stale, sequence)
                .unwrap(),
            "returning to the same coordinates must not revive stale cursor authority"
        );
        let mut seam = terminal
            .capture_cold_seam_reflow()
            .unwrap()
            .expect("capture the active paragraph")
            .hydrate(|| false)
            .unwrap();
        let sequence = terminal.current_seqno() + 1;
        assert!(terminal
            .install_cold_seam_reflow(&mut seam, sequence)
            .unwrap());
        terminal.increment_seqno();
        let screen = terminal.screen();
        let frontier = screen.phys_to_stable_row_index(0);
        assert!(frontier > 4, "fixture must retain cold history");
        let read = screen
            .capture_line_read(frontier - 2..frontier + 2)
            .unwrap()
            .hydrate(|| false)
            .expect("active paragraph history must remain readable");
        assert_eq!(read.row_count(), 4);
        let visible: String = read.lines().map(|line| line.as_str()).collect();
        assert!(!visible.is_empty());
        assert!(original.contains(&visible));
        assert!(screen.validates_line_read(&read));
        terminal.advance_bytes(b"!");
        let mut layout = terminal
            .screen()
            .capture_line_read(0..1)
            .unwrap()
            .prepare_cold_layout(|| false)
            .unwrap();
        let sequence = terminal.current_seqno();
        assert!(terminal
            .screen_mut()
            .install_prepared_cold_layout(&mut layout, sequence)
            .unwrap());
        let screen = terminal.screen();
        let start = screen.scrollback_top_stable_row();
        let end = screen.phys_to_stable_row_index(screen.lines.len());
        let all = screen
            .capture_line_read(start..end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let actual: String = all.lines().map(|line| line.as_str()).collect();
        if pending {
            // CUU and CUD above cancelled that pending wrap, as VT510, xterm
            // and Ghostty cancel it on any cursor movement, so "!" lands on the
            // last grapheme's cell. Before ft-3e1yj the cursor sat in an
            // off-screen column instead, and "!" went into an off-screen cell.
            let last = original.char_indices().last().map_or(0, |(at, _)| at);
            assert_eq!(
                actual.trim_end_matches(' '),
                format!("{}!", &original[..last]),
                "typing must replace the last grapheme at the original text offset"
            );
        } else {
            assert_eq!(
                actual,
                format!("{original}!"),
                "typing must continue at the original text offset"
            );
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_native_parser_corpus_avoids_history_reads() {
        const PARAGRAPHS: usize = 10_000;
        let sink = Arc::new(TestColdScrollbackSink::default());
        let mut terminal = crate::Terminal::new(
            test_size(4, 173, 96),
            Arc::new(TestTermConfig {
                scrollback: 100_000,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            }),
            "FrankenTerm",
            "native-geometry-test",
            Box::new(std::io::sink()),
        );
        let paragraph = "Text reflow: ASCII ligatures ffi =>, 界面, e\u{301}, 🚀. ".repeat(9);
        for row in 0..PARAGRAPHS {
            terminal.advance_bytes(format!("{row:05} {paragraph}\r\n"));
        }
        // Move the final complete paragraph past both the visible screen and
        // the one-row hot tier. No synthetic Line packing or direct spill
        // calls may stand in for parser-created admission in this test.
        terminal.advance_bytes(b"\r\n\r\n\r\n\r\n\r\n");
        {
            let rows = sink.rows.lock().unwrap();
            assert!(rows.len() >= PARAGRAPHS * 3);
            // The paragraph is "00000 " (6 cells) and nine 50-cell units:
            // "Text reflow: ASCII ligatures ffi =>, " is 37 cells, so "界" is
            // at unit offsets 37-38 and "面" at 39-40; ", e\u{301}, " is 5
            // (one cell for the combined e), "🚀" 2 and ". " 2. That is 456
            // cells at 173 columns. Row 0 holds cells 0-172. Row 1 would hold
            // 173-345, but the seventh unit's "面" starts at 6 + 6 * 50 + 39 =
            // 345, row 1's last column, and is two cells wide. It wraps whole
            // to row 2 (ft-b35o7), so row 1 ends with "界" after 172 cells,
            // its last column a blank spacer the row does not keep, and row 2
            // starts with "面" and holds the remaining 456 - 345 = 111 cells.
            assert_eq!(
                (0..3).map(|row| rows[&row].len()).collect::<Vec<_>>(),
                [173, 172, 111],
                "a wide glyph on the last column wraps whole to the next row"
            );
            assert_eq!(rows[&1].visible_cells().last().unwrap().str(), "界");
            assert_eq!(rows[&2].visible_cells().next().unwrap().str(), "面");
            assert!(rows[&0].last_cell_was_wrapped());
            assert!(rows[&1].last_cell_was_wrapped());
            assert!(!rows[&2].last_cell_was_wrapped());
            let mut first = rows[&0].clone();
            first.append_line(rows[&1].clone(), 1);
            first.append_line(rows[&2].clone(), 1);
            assert_eq!(first.as_str(), format!("00000 {paragraph}"));
        }

        terminal.resize(test_size(4, 123, 96));
        let screen = terminal.screen();
        assert!(screen.stored_physical_layout.is_none());
        let plan = screen.capture_line_read(0..1).unwrap();
        assert!(plan.layout.is_none());
        assert!(plan.geometry.as_ref().unwrap().row_count >= PARAGRAPHS * 3);
        sink.batch_reads.store(0, Ordering::Relaxed);
        COLD_GEOMETRY_COUNT_REUSES.with(|n| n.set(0));
        let (geometry, _) = plan
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .expect("the actual 30k physical rows must fit the geometry budget");
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        assert!(
            COLD_GEOMETRY_COUNT_REUSES.with(|n| n.get()) >= PARAGRAPHS - 1,
            "distinct numbered text must reuse its identical packed geometry"
        );
        let (reference, _) = plan
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap();
        assert!(sink.batch_reads.load(Ordering::Relaxed) >= (PARAGRAPHS * 3 / 2) as u64);
        assert_eq!(geometry.source, reference.source);
        assert_eq!(geometry.visual, reference.visual);
        assert_eq!(geometry.groups, reference.groups);

        sink.batch_reads.store(0, Ordering::Relaxed);
        let fast = plan.hydrate(|| false).unwrap();
        assert!(sink.batch_reads.load(Ordering::Relaxed) < 32);
        assert!(screen.validates_line_read(&fast));
        let mut reference_read = screen.capture_line_read(0..1).unwrap();
        reference_read.geometry = None;
        reference_read.layout = Some(reference);
        let reference_read = reference_read.hydrate(|| false).unwrap();
        assert_eq!(fast.first_row(), reference_read.first_row());
        assert_eq!(
            fast.lines().cloned().collect::<Vec<_>>(),
            reference_read.lines().cloned().collect::<Vec<_>>()
        );

        sink.batch_reads.store(0, Ordering::Relaxed);
        sink.single_reads.store(0, Ordering::Relaxed);
        let before_rows = terminal.screen().lines.clone();
        let before_cursor = terminal.cursor_pos();
        let mut prepared = terminal
            .screen()
            .capture_line_read(0..1)
            .unwrap()
            .prepare_cold_layout(|| false)
            .unwrap();
        assert!(!prepared.source.complete, "metadata is not a text receipt");
        assert!(!terminal.screen().validates_line_read(&prepared.source));
        assert!(terminal
            .screen()
            .validates_prepared_cold_layout(&prepared)
            .unwrap());
        let actual_layout = prepared.source.layout.as_ref().unwrap();
        let reference_layout = reference_read.layout.as_ref().unwrap();
        assert_eq!(actual_layout.source, reference_layout.source);
        assert_eq!(actual_layout.visual, reference_layout.visual);
        assert_eq!(actual_layout.groups, reference_layout.groups);
        let seqno = terminal.current_seqno().checked_add(1).unwrap();
        assert!(terminal
            .screen_mut()
            .install_prepared_cold_layout(&mut prepared, seqno)
            .unwrap());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        assert_eq!(sink.single_reads.load(Ordering::Relaxed), 0);
        assert_eq!(terminal.screen().lines, before_rows);
        assert_eq!(terminal.cursor_pos(), before_cursor);
        assert!(!terminal
            .screen()
            .validates_prepared_cold_layout(&prepared)
            .unwrap());
        assert!(!terminal
            .screen_mut()
            .install_prepared_cold_layout(&mut prepared, seqno)
            .unwrap());
        let published = terminal
            .screen()
            .capture_line_read(reference_read.first_row()..reference_read.end)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(terminal.screen().validates_line_read(&published));
        assert_eq!(
            published.lines().cloned().collect::<Vec<_>>(),
            reference_read.lines().cloned().collect::<Vec<_>>()
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn prepared_cold_layout_rejects_stale_source_without_publication() {
        for mutation in 0..7 {
            let (mut screen, sink) = stored_physical_fixture(9, 32);
            let cursor = screen.resize(test_size(4, 11, 96), test_cursor(0, 0, 1), 2, false);
            let mut prepared = screen
                .capture_line_read(0..1)
                .unwrap()
                .prepare_cold_layout(|| false)
                .unwrap();
            assert!(!prepared.source.complete);
            assert!(screen.validates_prepared_cold_layout(&prepared).unwrap());
            match mutation {
                0 => sink.force_busy_probe.store(true, Ordering::Relaxed),
                1 => *sink.interval_identity.lock().unwrap() = Default::default(),
                2 => {
                    sink.rows.lock().unwrap().pop_first();
                }
                3 => {
                    let line = Line::from_text("new source", &CellAttributes::blank(), 3, None);
                    assert!(screen.record_scrollback_spill(9, &line, 3));
                    screen.advance_stable_row_index_offset(1);
                }
                4 => {
                    screen.cold_row_fragments = Some(Arc::new(ColdRowFragments {
                        sink: sink.clone(),
                        interval: prepared.source.cold.as_ref().unwrap().1.clone(),
                        rows: Arc::new(BTreeMap::new()),
                        aligned_frontier: 9,
                        aligned_source_start: 0,
                        cols: 11,
                        dpi: 96,
                        policy: screen.resize_wrap_policy,
                    }));
                }
                5 => {
                    let cursor = screen.resize(test_size(4, 20, 96), cursor, 3, false);
                    screen.resize(test_size(4, 11, 96), cursor, 4, false);
                }
                6 => screen.set_config(&Arc::clone(&screen.config)),
                _ => unreachable!(),
            }
            let before_seqno = screen.cold_visual_seqno;
            let before_layout = screen.cold_visual_layout.clone();
            let expected = if mutation == 0 {
                Err(ColdReadMetadataBusy)
            } else {
                Ok(false)
            };
            assert_eq!(screen.validates_prepared_cold_layout(&prepared), expected);
            assert_eq!(
                screen.install_prepared_cold_layout(&mut prepared, 5),
                expected
            );
            assert!(!prepared.installed);
            assert_eq!(screen.cold_visual_seqno, before_seqno);
            assert!(match (&before_layout, &screen.cold_visual_layout) {
                (None, None) => true,
                (Some(before), Some(after)) => Arc::ptr_eq(before, after),
                _ => false,
            });
            if mutation == 0 {
                sink.force_busy_probe.store(false, Ordering::Relaxed);
                let batch_reads = sink.batch_reads.load(Ordering::Relaxed);
                let single_reads = sink.single_reads.load(Ordering::Relaxed);
                assert!(screen.validates_prepared_cold_layout(&prepared).unwrap());
                assert!(screen
                    .install_prepared_cold_layout(&mut prepared, 5)
                    .unwrap());
                assert_eq!(sink.batch_reads.load(Ordering::Relaxed), batch_reads);
                assert_eq!(sink.single_reads.load(Ordering::Relaxed), single_reads);
            }
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn prepared_cold_layout_cancellation_and_payload_fallback_remain_exact() {
        let (mut screen, sink) = stored_physical_fixture(9, 32);
        // Collapse each three-row source group without relying on discarded
        // trailing spaces, so the request still starts before retained geometry.
        screen.resize(test_size(4, 40, 96), test_cursor(0, 0, 1), 2, false);
        assert!(screen
            .capture_line_read(0..1)
            .unwrap()
            .prepare_cold_layout(|| true)
            .is_err());
        assert!(screen.cold_visual_layout.is_none());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        assert_eq!(sink.single_reads.load(Ordering::Relaxed), 0);
        let expected = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let mut capture = screen.capture_line_read(0..1).unwrap();
        capture.geometry = None;
        sink.batch_reads.store(0, Ordering::Relaxed);
        let mut fallback = capture.prepare_cold_layout(|| false).unwrap();
        assert!(fallback.source.complete);
        assert!(sink.batch_reads.load(Ordering::Relaxed) > 0);
        assert!(screen.validates_line_read(&fallback.source));
        assert!(
            expected.first_row() > 0,
            "reflow must move the oldest visual row"
        );
        assert_eq!(expected.row_count(), 1);
        assert_eq!(fallback.source.row_count(), 1);
        assert_eq!(fallback.source.first_row(), expected.first_row());
        assert_eq!(fallback.source.end, expected.end);
        assert_eq!(
            fallback.source.lines().cloned().collect::<Vec<_>>(),
            expected.lines().cloned().collect::<Vec<_>>()
        );
        assert!(screen
            .install_prepared_cold_layout(&mut fallback, 3)
            .unwrap());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_small_prefix_payload_fallback_preserves_clamped_request_count() {
        for cols in [11, 40] {
            for requested in [0..1, 0..5, 0..10] {
                let (mut screen, sink) = stored_physical_fixture(9, 32);
                screen.resize(test_size(4, cols, 96), test_cursor(0, 0, 1), 2, false);
                let expected = screen
                    .capture_line_read(requested.clone())
                    .unwrap()
                    .hydrate(|| false)
                    .unwrap();
                let mut capture = screen.capture_line_read(requested.clone()).unwrap();
                assert!(capture.geometry.is_some());
                assert!(capture.layout.is_none());
                let resident = capture.resident.clone();
                let endpoint = capture.end;
                capture.geometry = None;
                sink.batch_reads.store(0, Ordering::Relaxed);
                let fallback = capture.hydrate(|| false).unwrap();
                assert!(sink.batch_reads.load(Ordering::Relaxed) > 0);
                assert!(screen.validates_line_read(&fallback));
                assert!(fallback.row_count() > 0);
                assert_eq!(fallback.first_row(), expected.first_row());
                assert_eq!(fallback.end, expected.end);
                assert_eq!(fallback.resident, resident);
                if !resident.is_empty() {
                    assert_eq!(fallback.end, endpoint, "resident endpoint must not move");
                } else {
                    assert_eq!(fallback.resident_first, fallback.end);
                    let available =
                        fallback.layout.as_ref().unwrap().visual.end - fallback.first_row();
                    assert_eq!(
                        fallback.row_count(),
                        (requested.end - requested.start).min(available) as usize
                    );
                }
                assert_eq!(
                    fallback.lines().cloned().collect::<Vec<_>>(),
                    expected.lines().cloned().collect::<Vec<_>>()
                );
                let fallback_layout = fallback.layout.as_ref().unwrap();
                let expected_layout = expected.layout.as_ref().unwrap();
                assert_eq!(fallback_layout.source, expected_layout.source);
                assert_eq!(fallback_layout.visual, expected_layout.visual);
                assert_eq!(fallback_layout.groups, expected_layout.groups);
            }
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn prepared_cold_layout_retains_displaced_metadata_until_worker_drop() {
        let (mut screen, _) = stored_physical_fixture(9, 32);
        let cursor = screen.resize(test_size(4, 11, 96), test_cursor(0, 0, 1), 2, false);
        let mut first = screen
            .capture_line_read(0..1)
            .unwrap()
            .prepare_cold_layout(|| false)
            .unwrap();
        assert!(screen.install_prepared_cold_layout(&mut first, 3).unwrap());
        drop(first);
        let retired = Arc::downgrade(screen.cold_visual_layout.as_ref().unwrap());
        screen.resize(test_size(4, 7, 96), cursor, 4, false);
        let mut next = screen
            .capture_line_read(0..1)
            .unwrap()
            .prepare_cold_layout(|| false)
            .unwrap();
        assert!(screen.install_prepared_cold_layout(&mut next, 5).unwrap());
        assert!(Arc::ptr_eq(
            next.retired_layout.as_ref().unwrap(),
            &retired.upgrade().unwrap()
        ));
        assert!(!screen.install_prepared_cold_layout(&mut next, 6).unwrap());
        assert!(
            retired.upgrade().is_some(),
            "receipt retains replaced allocation"
        );
        drop(next);
        assert!(
            retired.upgrade().is_none(),
            "worker retirement releases allocation"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_changed_width_matches_stream_without_prefix_reads() {
        let (mut screen, sink) = stored_physical_fixture(20_001, 30_000);
        let cursor = test_cursor(0, 0, 1);
        screen.resize(test_size(4, 11, 96), cursor, 2, false);
        assert!(screen.stored_physical_layout.is_none());
        assert!(screen.cold_geometry_index.is_some());
        sink.batch_reads.store(0, Ordering::Relaxed);
        let plan = screen.capture_line_read(0..1).unwrap();
        assert!(plan.layout.is_none());
        assert!(plan.geometry.is_some());
        let (geometry, _) = plan
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .expect("the Unicode fixture has certified joins");
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        let (reference, _) = plan
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap();
        assert_eq!(geometry.source, reference.source);
        assert_eq!(geometry.visual, reference.visual);
        assert_eq!(geometry.groups, reference.groups);
        assert!(sink.batch_reads.load(Ordering::Relaxed) >= 10_001);

        sink.batch_reads.store(0, Ordering::Relaxed);
        let fast = plan.hydrate(|| false).unwrap();
        let fast_reads = sink.batch_reads.load(Ordering::Relaxed);
        assert!(
            fast_reads < 32,
            "only requested groups should decode: {}",
            fast_reads
        );
        assert!(screen.validates_line_read(&fast));
        let mut payload_only = screen.capture_line_read(0..1).unwrap();
        payload_only.geometry = None;
        let reference = payload_only.hydrate(|| false).unwrap();
        assert_eq!(fast.first_row(), reference.first_row());
        assert_eq!(
            fast.lines().cloned().collect::<Vec<_>>(),
            reference.lines().cloned().collect::<Vec<_>>()
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_geometry_shared_workers_reuse_one_calculation() {
        let (mut screen, _) = stored_physical_fixture(9, 32);
        screen.resize(test_size(4, 11, 96), test_cursor(0, 0, 1), 2, false);
        let first = screen.capture_line_read(0..1).unwrap();
        let second = screen.capture_line_read(0..1).unwrap();
        assert!(Arc::ptr_eq(
            &first.geometry.as_ref().unwrap().calculation,
            &second.geometry.as_ref().unwrap().calculation,
        ));
        let (entered, observed) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let owner = std::thread::spawn(move || {
            let checks = std::cell::Cell::new(0);
            first
                .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| {
                    let count = checks.get() + 1;
                    checks.set(count);
                    if count == 2 {
                        // The real calculator has acquired ownership, before its
                        // first row. A competing capture must share its result.
                        entered.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                    false
                })
                .unwrap()
                .unwrap()
                .0
        });
        observed.recv_timeout(Duration::from_secs(5)).unwrap();
        let (waiting, saw_waiter) = std::sync::mpsc::sync_channel(1);
        let waiter = std::thread::spawn(move || {
            let signalled = std::cell::Cell::new(false);
            second
                .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| {
                    if !signalled.replace(true) {
                        waiting.send(()).unwrap();
                    }
                    false
                })
                .unwrap()
                .unwrap()
                .0
        });
        saw_waiter.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        let first = owner.join().unwrap();
        let second = waiter.join().unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "duplicate geometry computation"
        );
        let reference = screen
            .capture_line_read(0..1)
            .unwrap()
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .0;
        assert_eq!(first.groups, reference.groups);
        assert_eq!(first.visual, reference.visual);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_geometry_shared_cancellation_budget_and_identity_fences() {
        let (mut screen, _) = stored_physical_fixture(9, 32);
        let cursor = screen.resize(test_size(4, 11, 96), test_cursor(0, 0, 1), 2, false);
        let plan = screen.capture_line_read(0..1).unwrap();
        let calculation = Arc::clone(&plan.geometry.as_ref().unwrap().calculation);
        let held = calculation.lock().unwrap();
        let (finished, observed) = std::sync::mpsc::sync_channel(1);
        let waiter = std::thread::spawn(move || {
            let checks = std::cell::Cell::new(0);
            let result = plan.geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| {
                checks.set(checks.get() + 1);
                checks.get() > 2
            });
            finished.send(result.is_err()).unwrap();
        });
        // Cancellation must settle while the owner is STILL holding the lock.
        let cancelled = observed.recv_timeout(Duration::from_secs(5));
        drop(held);
        waiter.join().unwrap();
        assert!(cancelled.unwrap());

        let mut synchronous = screen.capture_line_read(0..1).unwrap();
        synchronous.wait_for_shared_geometry = false;
        let held = calculation.lock().unwrap();
        let (finished, observed) = std::sync::mpsc::sync_channel(1);
        let synchronous = std::thread::spawn(move || {
            finished
                .send(
                    synchronous
                        .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
                        .unwrap()
                        .is_some(),
                )
                .unwrap();
        });
        let completed_without_wait = observed.recv_timeout(Duration::from_secs(5));
        drop(held);
        synchronous.join().unwrap();
        assert!(
            completed_without_wait.unwrap(),
            "synchronous caller waited for index owner"
        );

        let plan = screen.capture_line_read(0..1).unwrap();
        let checks = std::cell::Cell::new(0);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = plan.geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| {
                checks.set(checks.get() + 1);
                assert!(checks.get() != 2, "injected calculator panic");
                false
            });
        }));
        assert!(panic.is_err());
        assert!(calculation.is_poisoned());
        // Poison cannot permanently strand another reader after containment.
        let (layout, bytes) = plan
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .unwrap();
        assert!(plan
            .geometry_cold_layout(bytes, &|| false)
            .unwrap()
            .is_none());
        assert!(plan
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| true)
            .is_err());
        // A different policy cannot reuse even identical source coordinates.
        let mut changed = screen.capture_line_read(0..1).unwrap();
        changed.wrap_policy.scorecard_enabled = !changed.wrap_policy.scorecard_enabled;
        let changed = changed
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .unwrap()
            .0;
        assert!(!Arc::ptr_eq(&layout, &changed));
        screen.resize(test_size(4, 7, 96), cursor, 3, false);
        let next = screen
            .capture_line_read(0..1)
            .unwrap()
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .unwrap()
            .0;
        assert!(!Arc::ptr_eq(&layout, &next));
        assert_eq!(next.witness.cols, 7);
        // The memo must not extend the lifetime of any finished index.
        let weak = Arc::downgrade(&next);
        drop(next);
        assert!(weak.upgrade().is_none());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_geometry_shared_append_separates_captured_calculations() {
        let (mut screen, _) = stored_physical_fixture(9, 32);
        screen.resize(test_size(4, 11, 96), test_cursor(0, 0, 1), 2, false);
        let plan = screen.capture_line_read(0..1).unwrap();
        let captured = Arc::clone(&plan.geometry.as_ref().unwrap().calculation);
        let index = screen.cold_geometry_index.as_mut().unwrap();
        // Even a refused mutation cannot retain sharing with a captured
        // revision; successful append/prune uses this same entry boundary.
        assert!(index.append(StableRowIndex::MAX, &Line::new(0)).is_none());
        assert!(!Arc::ptr_eq(&captured, &index.calculation));
        let current = Arc::as_ptr(&index.calculation);
        assert!(index.append(StableRowIndex::MAX, &Line::new(0)).is_none());
        assert_eq!(current, Arc::as_ptr(&index.calculation));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_clips_retention_and_replans_after_geometry_aba() {
        let (mut screen, sink) = stored_physical_fixture(9, 5);
        let cursor = test_cursor(0, 0, 1);
        let cursor = screen.resize(test_size(4, 11, 96), cursor, 2, false);
        screen.resize(test_size(4, 20, 96), cursor, 3, false);
        let captured = screen.capture_line_read(4..5).unwrap();
        assert_eq!(captured.geometry.as_ref().unwrap().source, 4..9);
        sink.batch_reads.store(0, Ordering::Relaxed);
        let (layout, _) = captured
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        let (reference, _) = captured
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap();
        assert_eq!(layout.groups, reference.groups);
        assert_eq!(layout.source.start, 4);
        assert_eq!(layout.groups.first().unwrap().0.start, 4);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_rejects_uncertain_source_and_bounds_capture() {
        let (mut screen, sink) = stored_physical_fixture(6, 32);
        screen.invalidate_coordinate_witnesses();
        let mut budget = LineReadCaptureBudget {
            bytes_left: 1,
            work_left: 65_536,
        };
        let crate::config::ScrollbackIntervalCapture::Ready(interval) =
            sink.try_capture_scrollback_interval()
        else {
            panic!("fixture interval ready");
        };
        let trait_sink: Arc<dyn ScrollbackSpillSink> = sink.clone();
        assert!(screen
            .capture_cold_geometry(&trait_sink, &interval, 6, &mut budget)
            .is_none());
        assert_eq!(budget.bytes_left, 1);
        assert_eq!(budget.work_left, 65_536);
        let mut budget = LineReadCaptureBudget {
            bytes_left: ScreenLineRead::MAX_PAYLOAD_BYTES,
            work_left: 0,
        };
        assert!(screen
            .capture_cold_geometry(&trait_sink, &interval, 6, &mut budget)
            .is_none());
        let other: Arc<dyn ScrollbackSpillSink> = Arc::new(TestColdScrollbackSink::default());
        assert!(screen
            .capture_cold_geometry(&other, &interval, 6, &mut LineReadCaptureBudget::default())
            .is_none());

        let captured = screen.capture_line_read(0..1).unwrap();
        assert!(captured.geometry.is_some());
        let checks = std::cell::Cell::new(0);
        assert!(captured
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 3
            })
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
        assert!(!captured.index_budget_exhausted.load(Ordering::Acquire));
        assert!(captured
            .geometry_cold_layout(1, &|| false)
            .unwrap()
            .is_none());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);

        let before = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&before));
        sink.omit_admission_receipt.store(true, Ordering::Relaxed);
        let line = Line::from_text("unwitnessed", &CellAttributes::blank(), 3, None);
        assert!(screen.record_scrollback_spill(6, &line, 3));
        screen.advance_stable_row_index_offset(1);
        assert!(screen.cold_geometry_index.is_none());
        assert!(!screen.validates_line_read(&before));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn canonical_geometry_frontier_advance_rejects_old_visual_origin() {
        for cold_rows in [6, 8] {
            let (mut screen, _) = stored_physical_fixture(cold_rows, 32);
            screen.physical_cols = 200;
            screen.invalidate_coordinate_witnesses();
            let old = screen
                .capture_line_read(4..5)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(old.layout.as_ref().unwrap().source, 0..6);
            assert_eq!(old.layout.as_ref().unwrap().visual, 4..6);
            assert!(screen.validates_line_read(&old));
            screen.install_line_read_layout(&old, 2);
            if cold_rows == 6 {
                let mut head = Line::from_text("new", &CellAttributes::blank(), 3, None);
                head.set_last_cell_was_wrapped(true, 3);
                assert!(screen.record_scrollback_spill(6, &head, 3));
                screen.advance_stable_row_index_offset(1);
                let tail = Line::from_text("tail", &CellAttributes::blank(), 3, None);
                assert!(screen.record_scrollback_spill(7, &tail, 3));
                screen.advance_stable_row_index_offset(1);
            } else {
                let tail = screen.lines[0].clone();
                assert!(screen.record_scrollback_spill(8, &tail, 3));
                screen.advance_stable_row_index_offset(1);
            }
            assert!(!screen.validates_line_read(&old));
            assert!(screen.current_cold_visual_layout().is_none());
            let first = if cold_rows == 6 { 5 } else { 6 };
            let current = screen
                .capture_line_read(first..first + 1)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(current.layout.as_ref().unwrap().visual.start, first);
            assert!(screen.validates_line_read(&current));
            screen.install_line_read_layout(&current, 4);
            assert!(!screen.validates_line_read(&old));
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn canonical_geometry_positive_origin_preserves_owned_requested_rows() {
        let (mut screen, _) = stored_physical_fixture(6, 32);
        screen.physical_cols = 200;
        screen.invalidate_coordinate_witnesses();
        for (request, expected) in [(0..1, 4..5), (0..3, 4..6), (0..7, 4..7)] {
            let ready = screen
                .capture_line_read(request)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            assert_eq!(ready.first_row(), expected.start);
            assert_eq!(ready.row_count(), (expected.end - expected.start) as usize);
            assert_eq!(ready.end, expected.end);
            assert!(
                ready.geometry.is_none(),
                "worker retires source snapshot after indexing"
            );
            assert!(screen.validates_line_read(&ready));
        }
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn admitted_geometry_replaces_only_fragment_rows_and_preserves_open_seam() {
        let (mut screen, sink) = stored_physical_fixture(8, 32);
        screen.physical_cols = 11;
        screen.invalidate_coordinate_witnesses();
        let crate::config::ScrollbackIntervalCapture::Ready(interval) =
            sink.try_capture_scrollback_interval()
        else {
            panic!("fixture interval ready");
        };
        let replacement = Line::from_text("new fragment", &CellAttributes::blank(), 3, None);
        screen.cold_row_fragments = Some(Arc::new(ColdRowFragments {
            sink: sink.clone(),
            interval,
            rows: Arc::new([(7, replacement)].into()),
            aligned_frontier: 8,
            aligned_source_start: 0,
            cols: 11,
            dpi: 96,
            policy: screen.resize_wrap_policy,
        }));
        let captured = screen.capture_line_read(4..5).unwrap();
        let (layout, _) = captured
            .geometry_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        let (reference, _) = captured
            .streamed_cold_layout(ScreenLineRead::MAX_PAYLOAD_BYTES, &|| false)
            .unwrap();
        assert_eq!(layout.source, reference.source);
        assert_eq!(layout.visual, reference.visual);
        assert_eq!(layout.groups, reference.groups);
        let ready = captured.hydrate(|| false).unwrap();
        assert!(screen.validates_line_read(&ready));
        screen.cold_row_fragments = None;
        assert!(!screen.validates_line_read(&ready));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_admission_refusal_and_unwitnessed_success_do_not_extend_index() {
        let (mut screen, sink) = stored_physical_fixture(6, 32);
        let offered = Line::from_text("not admitted", &CellAttributes::blank(), 1, None);
        sink.refuse_admission.store(true, Ordering::Relaxed);
        assert!(!screen.record_scrollback_spill(6, &offered, 1));
        assert_eq!(screen.stored_physical_layout.as_ref().unwrap().source, 0..6);
        assert!(sink.load_scrollback_line(6).is_none());
        sink.refuse_admission.store(false, Ordering::Relaxed);
        sink.omit_admission_receipt.store(true, Ordering::Relaxed);
        assert!(screen.record_scrollback_spill(6, &offered, 1));
        screen.advance_stable_row_index_offset(1);
        assert!(screen.stored_physical_layout.is_none());
        assert!(screen.capture_line_read(0..3).unwrap().layout.is_none());
        assert_eq!(sink.load_scrollback_line(6), Some(offered));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_busy_replacement_and_clear_reject_old_authority() {
        let (mut screen, sink) = stored_physical_fixture(6, 32);
        let ready = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        assert!(!screen.validates_line_read(&ready));
        assert!(screen.capture_line_read(0..3).is_err());
        sink.force_busy_probe.store(false, Ordering::Relaxed);
        assert!(screen.validates_line_read(&ready));
        *sink.interval_identity.lock().unwrap() = Default::default();
        assert!(
            !screen.validates_line_read(&ready),
            "identical bounds are not source authority"
        );
        assert!(screen.capture_line_read(0..3).unwrap().layout.is_none());
        sink.clear_scrollback().unwrap();
        let line = Line::from_text("after clear", &CellAttributes::blank(), 1, None);
        assert!(screen.record_scrollback_spill(6, &line, 1));
        screen.advance_stable_row_index_offset(1);
        let after = screen
            .capture_line_read(6..7)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(after.layout.as_ref().unwrap().stored_physical());
        assert_eq!(after.lines().cloned().collect::<Vec<_>>(), vec![line]);
        assert!(!screen.validates_line_read(&ready));
        assert!(screen.validates_line_read(&after));

        // A different sink is not authorized even if a caller supplies equal
        // row values and forgets to install a new configuration generation.
        let replacement = Arc::new(TestColdScrollbackSink::default());
        for (row, line) in sink.rows.lock().unwrap().iter() {
            assert!(replacement.store_scrollback_line(*row, line, 32));
        }
        screen.config = Arc::new(TestTermConfig {
            cold_sink: Some(replacement),
            ..TestTermConfig::default()
        });
        assert!(!screen.validates_line_read(&after));
        assert!(screen.capture_line_read(6..7).unwrap().layout.is_none());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn cold_hydration_refuses_changed_source_before_loading_rows() {
        let (screen, sink) = stored_physical_fixture(6, 32);
        let stale = screen.capture_line_read(0..3).unwrap();
        let busy = screen.capture_line_read(0..3).unwrap();
        sink.force_busy_probe.store(true, Ordering::Relaxed);
        let error = busy.hydrate(|| false).err().expect("busy source refused");
        assert!(error.downcast_ref::<ColdReadMetadataBusy>().is_some());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);
        sink.force_busy_probe.store(false, Ordering::Relaxed);

        // A real replacement preserves the row bounds but changes lineage.
        let replacement = Line::from_text("replacement", &CellAttributes::blank(), 2, None);
        assert!(sink.store_scrollback_line(0, &replacement, 32));
        let error = stale.hydrate(|| false).err().expect("stale source refused");
        assert!(error.downcast_ref::<ColdReadSourceChanged>().is_some());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);

        let (screen, sink) = stored_physical_fixture(6, 32);
        let stale = screen.capture_line_read(0..3).unwrap();
        assert!(sink.store_scrollback_line(6, &replacement, 3));
        let error = stale
            .hydrate(|| false)
            .err()
            .expect("pruned source refused");
        assert!(error.downcast_ref::<ColdReadSourceChanged>().is_some());
        assert_eq!(sink.batch_reads.load(Ordering::Relaxed), 0);

        let (screen, sink) = stored_physical_fixture(6, 32);
        let retained = screen.capture_line_read(0..3).unwrap();
        let expected: Vec<_> = sink
            .rows
            .lock()
            .unwrap()
            .range(0..3)
            .map(|(_, line)| line.clone())
            .collect();
        assert!(sink.store_scrollback_line(6, &replacement, 32));
        let ready = retained.hydrate(|| false).expect("append retains old rows");
        assert_eq!(ready.lines().cloned().collect::<Vec<_>>(), expected);

        // A hole inside unchanged bounds is a missing-row failure, not proof
        // of changed lineage. Do not turn damaged storage into a retry hint.
        let (screen, sink) = stored_physical_fixture(6, 32);
        let damaged = screen.capture_line_read(1..2).unwrap();
        sink.rows.lock().unwrap().remove(&1);
        let error = damaged
            .hydrate(|| false)
            .err()
            .expect("missing row refused");
        assert!(error.downcast_ref::<ColdReadSourceChanged>().is_none());
        assert!(sink.batch_reads.load(Ordering::Relaxed) > 0);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_retention_clips_group_without_rewrapping_unicode_or_spaces() {
        let (mut screen, sink) = stored_physical_fixture(9, 5);
        assert_eq!(screen.stored_physical_layout.as_ref().unwrap().source, 4..9);
        let ready = screen
            .capture_line_read(4..6)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(ready.cold_context, Some(4..6));
        let expected: Vec<_> = (4..6)
            .map(|row| sink.load_scrollback_line(row).unwrap())
            .collect();
        assert_eq!(ready.lines().cloned().collect::<Vec<_>>(), expected);
        assert!(ready.lines().next().unwrap().last_cell_was_wrapped());
        assert_eq!(ready.lines().last().unwrap().as_str(), " tail  ");
        screen.install_line_read_layout(&ready, 2);
        sink.rows.lock().unwrap().remove(&4);
        assert!(!screen.validates_line_read(&ready));
        let clipped = screen
            .capture_line_read(5..6)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&clipped));
        assert_eq!(clipped.lines().cloned().collect::<Vec<_>>(), expected[1..]);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_open_seam_preserves_raw_rows_and_resident_logical_context() {
        let (mut screen, sink) = stored_physical_fixture(8, 32);
        let expected: Vec<_> = (6..8)
            .map(|row| sink.load_scrollback_line(row).unwrap())
            .chain(std::iter::once(screen.lines[0].clone()))
            .collect();
        let ready = screen
            .capture_line_read(6..9)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(ready.lines().cloned().collect::<Vec<_>>(), expected);
        assert_eq!(
            ready.layout.as_ref().unwrap().kind,
            ColdVisualLayoutKind::StoredPhysical { open_tail: true }
        );
        assert!(screen.validates_line_read(&ready));
        screen.install_line_read_layout(&ready, 2);
        assert_eq!(screen.expand_cold_logical_range(7..8), 6..9);
        assert_eq!(screen.lines_in_stable_range(6..9).1, expected);
        screen.lines[0] = Line::from_text("changed tail", &CellAttributes::blank(), 1, None);
        assert!(!screen.validates_line_read(&ready));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_spilled_open_tail_refreshes_logical_context() {
        let (mut screen, sink) = stored_physical_fixture(8, 32);
        let closed_prefix = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let truncated = screen
            .capture_line_read(6..8)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        screen.install_line_read_layout(&truncated, 2);
        assert_eq!(screen.expand_cold_logical_range(7..8), 6..9);
        let tail = screen.lines.pop_front().unwrap();
        assert!(!tail.last_cell_was_wrapped());
        assert!(screen.record_scrollback_spill(8, &tail, 3));
        screen.advance_stable_row_index_offset(1);
        screen.lines.push_back(Line::new(3));
        assert!(screen.current_cold_visual_layout().is_none());
        assert_eq!(screen.expand_cold_logical_range(7..8), 6..9);
        assert!(!screen.validates_line_read(&truncated));
        assert!(screen.validates_line_read(&closed_prefix));

        let expected: Vec<_> = (6..9)
            .map(|row| sink.load_scrollback_line(row).unwrap())
            .collect();
        let replacement = screen
            .capture_line_read(screen.expand_cold_logical_range(7..8))
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(replacement.cold_context, Some(6..9));
        assert_eq!(replacement.cached_lines(6..9).unwrap().1, expected);
        assert!(screen.validates_line_read(&replacement));
        screen.install_line_read_layout(&replacement, 3);
        assert!(screen.validates_line_read(&closed_prefix));
        assert!(!screen.validates_line_read(&truncated));
        assert_eq!(screen.expand_cold_logical_range(7..8), 6..9);
        let raw = screen
            .capture_line_read(7..8)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(raw.lines().cloned().collect::<Vec<_>>(), expected[1..2]);
        assert!(screen.validates_line_read(&raw));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_spilled_continuation_still_includes_the_resident_tail() {
        let (mut screen, _) = stored_physical_fixture(8, 32);
        screen.lines[0].set_last_cell_was_wrapped(true, 1);
        screen.lines[1] = Line::from_text("logical end", &CellAttributes::blank(), 1, None);
        let truncated = screen
            .capture_line_read(6..8)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        screen.install_line_read_layout(&truncated, 2);
        assert_eq!(screen.expand_cold_logical_range(7..8), 6..10);
        let continuation = screen.lines.pop_front().unwrap();
        assert!(screen.record_scrollback_spill(8, &continuation, 3));
        screen.advance_stable_row_index_offset(1);
        screen.lines.push_back(Line::new(3));
        assert_eq!(screen.expand_cold_logical_range(7..8), 6..10);
        assert!(!screen.validates_line_read(&truncated));
        let replacement = screen
            .capture_line_read(6..10)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&replacement));
        assert_eq!(replacement.row_count(), 4);
        assert_eq!(replacement.lines().last().unwrap().as_str(), "logical end");
        screen.lines[0] = Line::from_text("changed end", &CellAttributes::blank(), 1, None);
        assert!(!screen.validates_line_read(&replacement));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_closed_group_stays_valid_when_a_new_group_spills() {
        let (mut screen, _) = stored_physical_fixture(6, 32);
        let closed = screen
            .capture_line_read(3..6)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        screen.install_line_read_layout(&closed, 2);
        let mut new_group = screen.lines.pop_front().unwrap();
        new_group.set_last_cell_was_wrapped(true, 3);
        assert!(screen.record_scrollback_spill(6, &new_group, 3));
        screen.advance_stable_row_index_offset(1);
        screen.lines.push_back(Line::new(3));
        assert!(screen.validates_line_read(&closed));
        assert_eq!(screen.expand_cold_logical_range(4..5), 3..6);
        assert_eq!(screen.expand_cold_logical_range(6..7), 6..8);
        assert!(screen
            .capture_line_read(6..8)
            .unwrap()
            .hydrate_with_payload_limit(1, || false)
            .is_err());
        assert!(screen
            .capture_line_read(6..8)
            .unwrap()
            .hydrate(|| true)
            .is_err());
        let mut end = screen.lines.pop_front().unwrap();
        end.set_last_cell_was_wrapped(false, 3);
        assert!(screen.record_scrollback_spill(7, &end, 3));
        screen.advance_stable_row_index_offset(1);
        screen.lines.push_back(Line::new(3));
        let extended = screen
            .capture_line_read(3..8)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert!(screen.validates_line_read(&extended));
        screen.install_line_read_layout(&extended, 3);
        assert!(screen.validates_line_read(&closed));
        assert!(!screen.line_read_changes_layout(&closed));
        screen.install_line_read_layout(&closed, 3);
        assert_eq!(screen.expand_cold_logical_range(6..8), 6..8);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_unwitnessed_tail_cannot_reuse_an_old_open_layout() {
        let (mut screen, sink) = stored_physical_fixture(8, 32);
        let old = screen
            .capture_line_read(6..8)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        screen.install_line_read_layout(&old, 2);
        sink.omit_admission_receipt.store(true, Ordering::Relaxed);
        let tail = screen.lines.pop_front().unwrap();
        assert!(screen.record_scrollback_spill(8, &tail, 3));
        screen.advance_stable_row_index_offset(1);
        screen.lines.push_back(Line::new(3));
        assert!(screen.stored_physical_layout.is_none());
        assert!(screen.current_cold_visual_layout().is_none());
        assert!(!screen.validates_line_read(&old));
        assert!(screen.capture_line_read(7..8).unwrap().layout.is_none());
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_geometry_aba_and_configuration_invalidate_admission_metadata() {
        for size in [
            test_size(4, 21, 96),
            test_size(5, 20, 96),
            test_size(4, 20, 120),
        ] {
            let (mut screen, _) = stored_physical_fixture(6, 32);
            let read = screen
                .capture_line_read(0..3)
                .unwrap()
                .hydrate(|| false)
                .unwrap();
            let cursor = screen.resize(size, CursorPosition::default(), 2, false);
            assert!(screen.stored_physical_layout.is_none());
            screen.resize(test_size(4, 20, 96), cursor, 3, false);
            assert!(!screen.validates_line_read(&read));
            assert!(screen.capture_line_read(0..3).unwrap().layout.is_none());
        }
        let (mut screen, _) = stored_physical_fixture(6, 32);
        let read = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let config = Arc::clone(&screen.config);
        screen.install_prepared_config(&config, screen.resize_wrap_policy);
        assert!(screen.stored_physical_layout.is_none());
        assert!(!screen.validates_line_read(&read));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_loads_remain_charged_and_cancellable() {
        let (screen, sink) = stored_physical_fixture(60, 100);
        assert!(screen
            .capture_line_read(3..33)
            .unwrap()
            .hydrate_with_payload_limit(1, || false)
            .is_err());
        sink.batch_reads.store(0, Ordering::Relaxed);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result = screen
            .capture_line_read(3..33)
            .unwrap()
            .hydrate(|| calls.fetch_add(1, Ordering::Relaxed) >= 5);
        assert!(result.is_err());
        assert!(sink.batch_reads.load(Ordering::Relaxed) < 15);
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_payload_charges_final_context_once_at_exact_boundary() {
        let (mut screen, sink) = stored_physical_fixture(8, 32);
        // The same logical context may contain durable vector rows and a
        // resident compressed tail. Both must become fully charged worker
        // rows, without changing text, attributes, or wrapped boundaries.
        screen.lines[0].compress_for_scrollback();
        let mut expected: Vec<_> = (6..8)
            .map(|row| sink.load_scrollback_line(row).unwrap())
            .chain(std::iter::once(screen.lines[0].clone()))
            .collect();
        let captured = screen.capture_line_read(6..9).unwrap();
        let layout = captured.layout.as_ref().unwrap();
        let metadata_bytes = std::mem::size_of::<ColdVisualLayout>()
            + 2 * std::mem::size_of::<usize>()
            + layout.groups.capacity()
                * std::mem::size_of::<(Range<StableRowIndex>, Range<StableRowIndex>)>();
        // Two cold source rows retain coordinate lengths; the resident row
        // needs no separate source-key mapping. The byte-below check still
        // rejects the complete, exactly accounted representation.
        let mut exact = metadata_bytes + 2 * std::mem::size_of::<(StableRowIndex, usize)>();
        for line in &mut expected {
            let _ = line.cells_mut_for_attr_changes_only();
            exact += serde_json::to_vec(line)
                .unwrap()
                .len()
                .max(line.len() * std::mem::size_of::<Cell>() + std::mem::size_of::<Line>());
        }
        let ready = captured
            .hydrate_with_payload_limit(exact, || false)
            .unwrap();
        assert_eq!(ready.payload_bytes(), exact);
        assert_eq!(ready.lines().cloned().collect::<Vec<_>>(), expected);
        assert!(screen.validates_line_read(&ready));
        let rejected = screen
            .capture_line_read(6..9)
            .unwrap()
            .hydrate_with_payload_limit(exact - 1, || false)
            .err()
            .expect("one byte below the complete context must fail");
        assert!(rejected.downcast_ref::<ColdReadPayloadLimit>().is_some());
        assert!(screen.validates_line_read(&ready));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_payload_keeps_hyperlink_attributes_in_the_charge() {
        let (mut screen, _) = stored_physical_fixture(0, 32);
        let mut attrs = CellAttributes::blank();
        attrs.set_hyperlink(Some(Arc::new(termwiz::hyperlink::Hyperlink::new(format!(
            "https://example.invalid/{}",
            "a".repeat(8_192)
        )))));
        attrs.set_italic(true);
        let line = Line::from_text("linked", &attrs, 1, None);
        assert!(screen.record_scrollback_spill(0, &line, 1));
        screen.advance_stable_row_index_offset(1);
        let rejected = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate_with_payload_limit(4_096, || false)
            .err()
            .expect("small text must not hide a large attribute payload");
        assert!(rejected.downcast_ref::<ColdReadPayloadLimit>().is_some());
        let ready = screen
            .capture_line_read(0..1)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        assert_eq!(ready.lines().next().unwrap(), &line);
        assert!(ready.payload_bytes() > 8_192);
        assert!(screen.validates_line_read(&ready));
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn stored_physical_metadata_cap_and_layout_kind_are_real_boundaries() {
        let (mut screen, _) = stored_physical_fixture(3, 32);
        let ready = screen
            .capture_line_read(0..3)
            .unwrap()
            .hydrate(|| false)
            .unwrap();
        let physical = ready.layout.as_ref().unwrap();
        let canonical = ColdVisualLayout {
            kind: ColdVisualLayoutKind::Canonical,
            source: physical.source.clone(),
            visual: physical.visual.clone(),
            resident_frontier: physical.resident_frontier,
            groups: physical.groups.clone(),
            witness: physical.witness.clone(),
            interval: physical.interval.clone(),
        };
        assert!(!physical.extends(&canonical));
        assert!(!canonical.extends(physical));
        screen.cold_visual_layout = Some(Arc::new(canonical));
        assert!(screen.line_read_changes_layout(&ready));
        screen.cold_visual_seqno = 2;
        assert!(!screen.validates_line_read(&ready));

        let stored = screen.stored_physical_layout.as_mut().unwrap();
        let count = StoredPhysicalLayout::MAX_GROUPS;
        let end = count as StableRowIndex;
        stored.groups = (0..end).map(|row| row..row + 1).collect();
        stored.source = 0..end;
        stored.open_tail = false;
        let crate::config::ScrollbackIntervalCapture::Ready(interval) =
            crate::config::ScrollbackIntervalIdentity::default().capture(Some(0..end + 1))
        else {
            panic!("test interval unavailable");
        };
        stored.interval = interval;
        assert!(!stored.append(end, &Line::new(1)));
        assert_eq!(stored.groups.len(), count);
        assert_eq!(stored.source, 0..end);
    }

    #[test]
    fn deferred_page_trim_retries_the_first_refused_row_without_converting_the_grid() {
        let sink = Arc::new(TestColdScrollbackSink {
            requires_flush: true,
            refuse_from: Some(3),
            ..TestColdScrollbackSink::default()
        });
        let mut screen = test_screen_with_config(
            1,
            16,
            96,
            TestTermConfig {
                scrollback: 100,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                grid_engine: Some(GridEngine::Page),
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        screen.lines.truncate_for_resize(0);
        for row in 0..24 {
            screen.lines.push_for_resize(Line::from_text(
                &format!("row-{row}"),
                &CellAttributes::blank(),
                1,
                None,
            ));
        }
        screen.lines[3] = Line::from_text(
            "edited beyond the page width",
            &CellAttributes::blank(),
            2,
            None,
        );
        sink.refuse_admission.store(true, Ordering::Relaxed);
        assert_eq!(
            screen.trim_deferred_scrollback(3),
            DeferredScrollbackTrim::AdmissionBlocked { moved: true }
        );
        assert_eq!(screen.grid_engine(), GridEngine::Page);
        assert_eq!(screen.stable_row_index_offset, 3);
        assert_eq!(screen.lines[0].as_str(), "edited beyond the page width");
        assert_eq!(screen.cached_page_views(), 1);
        assert_eq!(
            screen.trim_deferred_scrollback(4),
            DeferredScrollbackTrim::AdmissionBlocked { moved: false }
        );
        assert_eq!(sink.rows.lock().unwrap().len(), 3);
        sink.refuse_admission.store(false, Ordering::Relaxed);
        assert_eq!(
            screen.trim_deferred_scrollback(5),
            DeferredScrollbackTrim::Yielded
        );
        assert_eq!(screen.stable_row_index_offset, 19);
        assert_eq!(
            screen.trim_deferred_scrollback(6),
            DeferredScrollbackTrim::Settled { moved: true }
        );
        assert_eq!(screen.cached_page_views(), 0);
        assert_eq!(screen.lines.len(), 2);
        assert_eq!(screen.stable_row_index_offset, 22);
        let list = screen.lines.page().expect("trim retained PageGrid").list();
        assert_eq!(list.first_stable(), 22);
        list.check_invariants().unwrap();
        assert_eq!(sink.revision.load(Ordering::Relaxed), 22);
        let stored = sink.rows.lock().unwrap();
        for row in 0..22 {
            let expected = if row == 3 {
                "edited beyond the page width".into()
            } else {
                format!("row-{row}")
            };
            assert_eq!(stored[&row].as_str(), expected);
        }
    }

    #[test]
    fn deferred_trim_bounds_geometry_slices_and_preserves_refused_rows() {
        for cols in [80, 1024, 4096] {
            let sink = Arc::new(TestColdScrollbackSink {
                requires_flush: true,
                ..TestColdScrollbackSink::default()
            });
            let mut screen = test_screen_with_config(
                1,
                cols,
                96,
                TestTermConfig {
                    scrollback: 100,
                    scrollback_tier: crate::config::ScrollbackTierConfig {
                        enabled: true,
                        hot_lines: 1,
                        warm_max_bytes: 0,
                    },
                    cold_sink: Some(sink.clone()),
                    ..TestTermConfig::default()
                },
            );
            let original: Vec<Line> = (0..42)
                .map(|row| {
                    Line::from_text(
                        &format!("{row:04}{}", "x".repeat(cols - 4)),
                        &CellAttributes::blank(),
                        0,
                        None,
                    )
                })
                .collect();
            screen.lines = Rows::Legacy(original.iter().cloned().collect());
            sink.refuse_admission.store(true, Ordering::Relaxed);
            assert_eq!(
                screen.trim_deferred_scrollback(1),
                DeferredScrollbackTrim::AdmissionBlocked { moved: false }
            );
            assert_eq!(
                screen.lines,
                Rows::Legacy(original.iter().cloned().collect::<VecDeque<_>>())
            );
            assert_eq!(screen.stable_row_index_offset, 0);
            sink.refuse_admission.store(false, Ordering::Relaxed);
            loop {
                let before = screen.lines.len();
                let result = screen.trim_deferred_scrollback(2);
                let moved = before - screen.lines.len();
                assert!(moved > 0 && moved <= 16);
                assert!(moved == 1 || moved * cols <= 2048);
                if screen.lines.len() == 2 {
                    assert_eq!(result, DeferredScrollbackTrim::Settled { moved: true });
                    break;
                }
                assert_eq!(result, DeferredScrollbackTrim::Yielded);
            }
            assert_eq!(screen.stable_row_index_offset, 40);
            assert_eq!(
                screen.trim_deferred_scrollback(3),
                DeferredScrollbackTrim::Settled { moved: false }
            );
            assert_eq!(
                sink.rows
                    .lock()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect::<Vec<_>>(),
                original[..40]
            );
            assert_eq!(
                screen.lines.iter().cloned().collect::<Vec<_>>(),
                original[40..]
            );
        }
    }

    #[derive(Debug, Default)]
    pub(crate) struct TestColdScrollbackSink {
        requires_flush: bool,
        rows: Mutex<BTreeMap<StableRowIndex, Line>>,
        interval_identity: Mutex<crate::config::ScrollbackIntervalIdentity>,
        batch_reads: AtomicU64,
        single_reads: AtomicU64,
        force_busy_probe: AtomicBool,
        refuse_admission: AtomicBool,
        refuse_from: Option<StableRowIndex>,
        omit_admission_receipt: AtomicBool,
        fail_clear: AtomicBool,
        fail_replace: AtomicBool,
        revision: AtomicU64,
        /// What the last superseding replacement said about clears since its
        /// ancestor.
        pub(crate) last_supersede_cleared: AtomicBool,
        /// Extend in place a store that continues into a prefix, as a durable
        /// store does.
        pub(crate) extends_prefix: AtomicBool,
        /// Have that extension name a newest row other than the prefix's.
        pub(crate) extension_misreports_newest: AtomicBool,
    }

    impl crate::config::ScrollbackSpillSink for TestColdScrollbackSink {
        fn requires_scrollback_flush(&self) -> bool {
            self.requires_flush
        }

        fn try_capture_scrollback_interval(&self) -> crate::config::ScrollbackIntervalCapture {
            if self.force_busy_probe.load(Ordering::Relaxed) {
                return crate::config::ScrollbackIntervalCapture::Busy;
            }
            let Ok(rows) = self.rows.try_lock() else {
                return crate::config::ScrollbackIntervalCapture::Busy;
            };
            let Ok(identity) = self.interval_identity.try_lock() else {
                return crate::config::ScrollbackIntervalCapture::Busy;
            };
            let range = match (rows.first_key_value(), rows.last_key_value()) {
                (Some((first, _)), Some((last, _))) => {
                    let Some(end) = last.checked_add(1) else {
                        return crate::config::ScrollbackIntervalCapture::Unavailable;
                    };
                    Some(*first..end)
                }
                _ => None,
            };
            identity.capture(range)
        }

        fn try_capture_scrollback_usage(&self) -> crate::config::ScrollbackUsageCapture {
            if self.force_busy_probe.load(Ordering::Relaxed) {
                return crate::config::ScrollbackUsageCapture::Busy;
            }
            let Ok(rows) = self.rows.try_lock() else {
                return crate::config::ScrollbackUsageCapture::Busy;
            };
            let count = rows.len();
            let bytes = rows.values().map(Screen::estimate_line_bytes).sum();
            crate::config::ScrollbackUsageCapture::Ready(crate::config::ScrollbackUsage {
                rows: count,
                bytes,
            })
        }

        fn store_scrollback_line(
            &self,
            stable_row: StableRowIndex,
            line: &Line,
            max_retained_rows: usize,
        ) -> bool {
            self.store_scrollback_line_with_receipt(stable_row, line, max_retained_rows)
                .accepted()
        }

        fn store_scrollback_line_with_receipt(
            &self,
            stable_row: StableRowIndex,
            line: &Line,
            max_retained_rows: usize,
        ) -> crate::config::ScrollbackLineAdmission {
            use crate::config::ScrollbackLineAdmission;
            if max_retained_rows == 0
                || (self.refuse_admission.load(Ordering::Relaxed)
                    && self.refuse_from.is_none_or(|first| stable_row >= first))
            {
                return ScrollbackLineAdmission::Refused;
            }

            let Some(next_revision) = self.revision.load(Ordering::Relaxed).checked_add(1) else {
                return ScrollbackLineAdmission::Refused;
            };

            let mut rows = self.rows.lock().expect("test sink mutex");
            if rows.contains_key(&stable_row) {
                *self.interval_identity.lock().unwrap() = Default::default();
            }
            rows.insert(stable_row, line.clone());
            while rows.len() > max_retained_rows {
                let Some(oldest) = rows.keys().next().copied() else {
                    break;
                };
                rows.remove(&oldest);
            }
            self.revision.store(next_revision, Ordering::Relaxed);
            let interval = if self.omit_admission_receipt.load(Ordering::Relaxed) {
                None
            } else {
                let first = *rows.first_key_value().unwrap().0;
                let end = rows.last_key_value().unwrap().0.checked_add(1);
                match end.map(|end| {
                    self.interval_identity
                        .lock()
                        .unwrap()
                        .capture(Some(first..end))
                }) {
                    Some(crate::config::ScrollbackIntervalCapture::Ready(interval)) => {
                        Some(interval)
                    }
                    _ => None,
                }
            };
            ScrollbackLineAdmission::Admitted { interval }
        }

        fn load_scrollback_line(&self, stable_row: StableRowIndex) -> Option<Line> {
            self.single_reads.fetch_add(1, Ordering::Relaxed);
            self.rows
                .lock()
                .expect("test sink mutex")
                .get(&stable_row)
                .cloned()
        }

        fn load_scrollback_lines(&self, range: Range<StableRowIndex>) -> Vec<Line> {
            self.batch_reads.fetch_add(1, Ordering::Relaxed);
            let rows = self.rows.lock().expect("test sink mutex");
            // Deliberately return short batches to exercise caller continuation.
            range
                .take(2)
                .map_while(|row| rows.get(&row).cloned())
                .collect()
        }

        fn oldest_scrollback_row(&self) -> Option<StableRowIndex> {
            self.rows
                .lock()
                .expect("test sink mutex")
                .keys()
                .next()
                .copied()
        }

        fn retained_scrollback_rows(&self) -> usize {
            self.rows.lock().expect("test sink mutex").len()
        }

        fn retained_scrollback_bytes(&self) -> usize {
            self.rows
                .lock()
                .expect("test sink mutex")
                .values()
                .map(Screen::estimate_line_bytes)
                .sum()
        }

        /// The newest rows within `limits.max_rows`; the other limits refuse.
        fn snapshot_newest_scrollback(
            &self,
            expected_newest_exclusive: StableRowIndex,
            limits: crate::config::ScrollbackSnapshotLimits,
        ) -> Result<crate::config::ScrollbackSnapshot, crate::config::ScrollbackSpillError>
        {
            let full = self.snapshot_scrollback(
                expected_newest_exclusive,
                crate::config::ScrollbackSnapshotLimits {
                    max_rows: usize::MAX,
                    ..limits
                },
            )?;
            let generation = full.generation();
            let fidelity = full.fidelity();
            let stored_bytes = full.stored_bytes();
            let decoded_bytes = full.decoded_bytes();
            let mut rows = full.into_rows();
            rows.drain(..rows.len().saturating_sub(limits.max_rows));
            crate::config::ScrollbackSnapshot::from_contiguous_rows(
                generation,
                fidelity,
                (!rows.is_empty())
                    .then_some(expected_newest_exclusive - rows.len() as StableRowIndex),
                expected_newest_exclusive,
                stored_bytes,
                decoded_bytes,
                rows,
            )
        }

        fn snapshot_scrollback(
            &self,
            expected_newest_exclusive: StableRowIndex,
            limits: crate::config::ScrollbackSnapshotLimits,
        ) -> Result<crate::config::ScrollbackSnapshot, crate::config::ScrollbackSpillError>
        {
            let rows = self.rows.lock().expect("test sink mutex");
            if rows.len() > limits.max_rows {
                return Err(crate::config::ScrollbackSpillError::ResourceLimit {
                    resource: "rows",
                    observed: u64::try_from(rows.len()).unwrap_or(u64::MAX),
                    maximum: u64::try_from(limits.max_rows).unwrap_or(u64::MAX),
                });
            }
            let stored_bytes = rows
                .values()
                .try_fold(0usize, |total, line| {
                    total.checked_add(Screen::estimate_line_bytes(line))
                })
                .ok_or(crate::config::ScrollbackSpillError::ArithmeticOverflow(
                    "decoded_bytes",
                ))?;
            let stored_bytes_u64 = u64::try_from(stored_bytes).map_err(|_| {
                crate::config::ScrollbackSpillError::ArithmeticOverflow("stored_bytes")
            })?;
            if stored_bytes_u64 > limits.max_stored_bytes {
                return Err(crate::config::ScrollbackSpillError::ResourceLimit {
                    resource: "stored_bytes",
                    observed: stored_bytes_u64,
                    maximum: limits.max_stored_bytes,
                });
            }
            if stored_bytes > limits.max_decoded_bytes {
                return Err(crate::config::ScrollbackSpillError::ResourceLimit {
                    resource: "decoded_bytes",
                    observed: stored_bytes_u64,
                    maximum: u64::try_from(limits.max_decoded_bytes).unwrap_or(u64::MAX),
                });
            }
            if stored_bytes_u64 > limits.max_physical_bytes {
                return Err(crate::config::ScrollbackSpillError::ResourceLimit {
                    resource: "physical_bytes",
                    observed: stored_bytes_u64,
                    maximum: limits.max_physical_bytes,
                });
            }

            let oldest = rows.keys().next().copied();
            let mut expected = oldest;
            let mut snapshot_rows = Vec::new();
            snapshot_rows
                .try_reserve_exact(rows.len())
                .map_err(|_| crate::config::ScrollbackSpillError::StorageUnavailable)?;
            for (stable_row, line) in rows.iter() {
                if Some(*stable_row) != expected {
                    return Err(crate::config::ScrollbackSpillError::SnapshotRangeMismatch);
                }
                expected = Some(stable_row.checked_add(1).ok_or(
                    crate::config::ScrollbackSpillError::ArithmeticOverflow("stable_row_range"),
                )?);
                snapshot_rows.push(line.clone());
            }
            if expected.unwrap_or(expected_newest_exclusive) != expected_newest_exclusive {
                return Err(crate::config::ScrollbackSpillError::SnapshotRangeMismatch);
            }
            crate::config::ScrollbackSnapshot::from_contiguous_rows(
                crate::config::ScrollbackSnapshotGeneration::new(
                    [0; 16],
                    self.revision.load(Ordering::Relaxed),
                ),
                crate::config::ScrollbackSnapshotFidelity::ExactSemantic,
                oldest,
                expected_newest_exclusive,
                stored_bytes_u64,
                stored_bytes,
                snapshot_rows,
            )
        }

        fn replace_scrollback_prefix(
            &self,
            expected_generation: Option<crate::config::ScrollbackSnapshotGeneration>,
            prefix: crate::config::ScrollbackPrefix<'_>,
            max_retained_rows: usize,
        ) -> Result<crate::config::ScrollbackReplaceCommit, crate::config::ScrollbackSpillError>
        {
            let mut rows = self.rows.lock().expect("test sink mutex");
            let current_generation = crate::config::ScrollbackSnapshotGeneration::new(
                [0; 16],
                self.revision.load(Ordering::Relaxed),
            );
            match expected_generation {
                Some(expected) if expected != current_generation => {
                    return Err(crate::config::ScrollbackSpillError::SnapshotGenerationMismatch);
                }
                None if !rows.is_empty() || current_generation.revision() != 0 => {
                    return Err(crate::config::ScrollbackSpillError::SnapshotGenerationMismatch);
                }
                _ => {}
            }
            if prefix.row_count() > max_retained_rows {
                return Err(crate::config::ScrollbackSpillError::ResourceLimit {
                    resource: "rows",
                    observed: u64::try_from(prefix.row_count()).unwrap_or(u64::MAX),
                    maximum: u64::try_from(max_retained_rows).unwrap_or(u64::MAX),
                });
            }
            if self.fail_replace.load(Ordering::Relaxed) {
                return Err(crate::config::ScrollbackSpillError::StorageUnavailable);
            }
            let next_revision = current_generation
                .revision()
                .checked_add(1)
                .ok_or(crate::config::ScrollbackSpillError::RevisionExhausted)?;
            let mut replacement = BTreeMap::new();
            if let Some(oldest) = prefix.oldest_stable_row() {
                for (offset, line) in prefix.rows().enumerate() {
                    let offset = StableRowIndex::try_from(offset).map_err(|_| {
                        crate::config::ScrollbackSpillError::ArithmeticOverflow("row_count")
                    })?;
                    let stable_row = oldest.checked_add(offset).ok_or(
                        crate::config::ScrollbackSpillError::ArithmeticOverflow("stable_row_range"),
                    )?;
                    replacement.insert(stable_row, line.clone());
                }
            }
            *rows = replacement;
            *self.interval_identity.lock().unwrap() = Default::default();
            self.revision.store(next_revision, Ordering::Relaxed);
            Ok(crate::config::ScrollbackReplaceCommit::new(
                crate::config::ScrollbackSnapshotGeneration::new([0; 16], next_revision),
                prefix.oldest_stable_row(),
                prefix.newest_stable_row_exclusive(),
            ))
        }

        fn replace_scrollback_prefix_superseding(
            &self,
            ancestry: crate::config::ScrollbackAncestry,
            prefix: crate::config::ScrollbackPrefix<'_>,
            max_retained_rows: usize,
        ) -> Result<crate::config::ScrollbackReplaceCommit, crate::config::ScrollbackSpillError>
        {
            let current = crate::config::ScrollbackSnapshotGeneration::new(
                [0; 16],
                self.revision.load(Ordering::Relaxed),
            );
            self.last_supersede_cleared
                .store(ancestry.cleared_since, Ordering::Relaxed);
            if !ancestry.admits(current) {
                return Err(crate::config::ScrollbackSpillError::SnapshotGenerationMismatch);
            }
            self.replace_scrollback_prefix(Some(current), prefix, max_retained_rows)
        }

        fn extend_scrollback_to_prefix(
            &self,
            _ancestry: crate::config::ScrollbackAncestry,
            prefix: &crate::config::ScrollbackPrefix<'_>,
            _max_retained_rows: usize,
        ) -> Result<
            Option<crate::config::ScrollbackReplaceCommit>,
            crate::config::ScrollbackSpillError,
        > {
            if !self.extends_prefix.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let newest = prefix.newest_stable_row_exclusive();
            let first = prefix.oldest_stable_row().unwrap_or(newest);
            let mut rows = self.rows.lock().unwrap();
            let (Some(&oldest), Some(&last)) = (rows.keys().next(), rows.keys().next_back()) else {
                return Ok(None);
            };
            if oldest >= first || last + 1 < first || last + 1 > newest {
                return Ok(None);
            }
            for (stable_row, line) in (first..).zip(prefix.rows()) {
                match rows.get(&stable_row) {
                    Some(stored) if stored.as_str() != line.as_str() => return Ok(None),
                    Some(_) => {}
                    None => {
                        rows.insert(stable_row, line.clone());
                    }
                }
            }
            let reported = if self.extension_misreports_newest.load(Ordering::Relaxed) {
                newest + 1
            } else {
                newest
            };
            Ok(Some(crate::config::ScrollbackReplaceCommit::new(
                crate::config::ScrollbackSnapshotGeneration::new(
                    [0; 16],
                    self.revision.load(Ordering::Relaxed),
                ),
                Some(oldest),
                reported,
            )))
        }

        fn clear_scrollback(
            &self,
        ) -> Result<crate::config::ScrollbackClearCommit, crate::config::ScrollbackSpillError>
        {
            if self.fail_clear.load(Ordering::Relaxed) {
                return Err(crate::config::ScrollbackSpillError::StorageUnavailable);
            }
            let next_revision = self
                .revision
                .load(Ordering::Relaxed)
                .checked_add(1)
                .ok_or(crate::config::ScrollbackSpillError::RevisionExhausted)?;
            let mut rows = self.rows.lock().expect("test sink mutex");
            rows.clear();
            *self.interval_identity.lock().unwrap() = Default::default();
            self.revision.store(next_revision, Ordering::Relaxed);
            Ok(crate::config::ScrollbackClearCommit::new(
                crate::config::ScrollbackSnapshotGeneration::new([0; 16], next_revision),
            ))
        }
    }

    #[derive(Debug)]
    struct RejectingColdScrollbackSink;

    impl crate::config::ScrollbackSpillSink for RejectingColdScrollbackSink {
        fn store_scrollback_line(
            &self,
            _stable_row: StableRowIndex,
            _line: &Line,
            _max_retained_rows: usize,
        ) -> bool {
            false
        }

        fn load_scrollback_line(&self, _stable_row: StableRowIndex) -> Option<Line> {
            None
        }

        fn oldest_scrollback_row(&self) -> Option<StableRowIndex> {
            None
        }

        fn retained_scrollback_rows(&self) -> usize {
            0
        }

        fn retained_scrollback_bytes(&self) -> usize {
            0
        }

        fn try_capture_scrollback_usage(&self) -> crate::config::ScrollbackUsageCapture {
            crate::config::ScrollbackUsageCapture::Ready(crate::config::ScrollbackUsage {
                rows: 0,
                bytes: 0,
            })
        }

        fn snapshot_scrollback(
            &self,
            expected_newest_exclusive: StableRowIndex,
            _limits: crate::config::ScrollbackSnapshotLimits,
        ) -> Result<crate::config::ScrollbackSnapshot, crate::config::ScrollbackSpillError>
        {
            crate::config::ScrollbackSnapshot::from_contiguous_rows(
                crate::config::ScrollbackSnapshotGeneration::new([0; 16], 0),
                crate::config::ScrollbackSnapshotFidelity::ExactSemantic,
                None,
                expected_newest_exclusive,
                0,
                0,
                Vec::new(),
            )
        }

        fn replace_scrollback_prefix(
            &self,
            _expected_generation: Option<crate::config::ScrollbackSnapshotGeneration>,
            _prefix: crate::config::ScrollbackPrefix<'_>,
            _max_retained_rows: usize,
        ) -> Result<crate::config::ScrollbackReplaceCommit, crate::config::ScrollbackSpillError>
        {
            Err(crate::config::ScrollbackSpillError::StorageUnavailable)
        }

        fn clear_scrollback(
            &self,
        ) -> Result<crate::config::ScrollbackClearCommit, crate::config::ScrollbackSpillError>
        {
            Ok(crate::config::ScrollbackClearCommit::new(
                crate::config::ScrollbackSnapshotGeneration::new([0; 16], 0),
            ))
        }
    }

    #[cfg(feature = "use_serde")]
    fn recovered_scrollback_screen(
        cold_snapshot_generation: Option<crate::config::ScrollbackSnapshotGeneration>,
    ) -> Screen {
        let attributes = CellAttributes::blank();
        let parts = ScreenCheckpointParts {
            lines: vec![
                Line::from_text("cold-original", &attributes, 1, None),
                Line::from_text("hot-original", &attributes, 1, None),
                Line::from_text("hot-replayed", &attributes, 2, None),
                Line::from_text("visible-a", &attributes, 2, None),
                Line::from_text("visible-b", &attributes, 2, None),
            ],
            stable_row_index_offset: 10,
            cold_snapshot_generation,
            cold_prefix_line_count: 1,
            allow_scrollback: true,
            keyboard_stack: Vec::new(),
            physical_rows: 2,
            physical_cols: 16,
            dpi: 96,
            saved_cursor: None,
        };
        let replay_config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            scrollback: 5,
            ..TestTermConfig::default()
        });
        Screen::from_validated_checkpoint_parts(parts, &replay_config, 2, bidi_mode())
            .expect("restore recovery screen")
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn recovery_activation_atomically_replaces_exact_prefix_before_resident_removal() {
        let generation = crate::config::ScrollbackSnapshotGeneration::new([0; 16], 0);
        let mut screen = recovered_scrollback_screen(Some(generation));
        let coordinate_witness = screen.capture_coordinate_witness();
        let sink = Arc::new(TestColdScrollbackSink::default());
        let live_config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            scrollback: 5,
            scrollback_tier: crate::config::ScrollbackTierConfig {
                enabled: true,
                hot_lines: 1,
                warm_max_bytes: 0,
            },
            cold_sink: Some(sink.clone()),
            ..TestTermConfig::default()
        });

        screen
            .activate_recovered_scrollback(&live_config)
            .expect("publish and activate exact prefix");
        assert!(!screen.matches_coordinate_witness(&coordinate_witness));

        let rows = sink.rows.lock().expect("test sink mutex");
        assert_eq!(rows.keys().copied().collect::<Vec<_>>(), vec![10, 11]);
        assert_eq!(rows[&10].as_str(), "cold-original");
        assert_eq!(rows[&11].as_str(), "hot-original");
        drop(rows);
        assert_eq!(screen.stable_row_index_offset, 12);
        assert_eq!(screen.lines.len(), 3);
        assert_eq!(
            screen.lines.front().expect("hot row").as_str(),
            "hot-replayed"
        );
        assert!(screen.recovery_scrollback.is_none());
    }

    /// Two visible rows and a retention of five: at seven rows a replay lets
    /// the oldest go as the live terminal would, and the cold prefix it was
    /// part of ends at the oldest row left.
    #[cfg(feature = "use_serde")]
    #[test]
    fn recovery_replay_lets_rows_go_at_the_retention_and_moves_the_cold_boundary() {
        let generation = crate::config::ScrollbackSnapshotGeneration::new([0; 16], 0);
        let mut screen = recovered_scrollback_screen(Some(generation));
        let region = 0..2;
        screen.scroll_up(&region, 2, 3, CellAttributes::blank(), bidi_mode());
        assert_eq!(screen.lines.len(), 7);
        assert_eq!(screen.stable_row_index_offset, 10);
        assert_eq!(
            screen
                .recovery_scrollback
                .unwrap()
                .original_cold_prefix_newest_exclusive,
            11
        );

        screen.scroll_up(&region, 2, 3, CellAttributes::blank(), bidi_mode());
        assert_eq!(screen.lines.len(), 7);
        assert_eq!(screen.stable_row_index_offset, 12);
        assert_eq!(screen.lines.front().unwrap().as_str(), "hot-replayed");
        assert_eq!(
            screen
                .recovery_scrollback
                .unwrap()
                .original_cold_prefix_newest_exclusive,
            12
        );
        screen.preflight_recovery_checkpoint_boundary().unwrap();
    }

    /// The rows a checkpoint's limits leave out are the oldest history, and
    /// never a visible row.
    #[cfg(feature = "use_serde")]
    #[test]
    fn checkpoint_limits_leave_out_the_oldest_history_only() {
        let generation = crate::config::ScrollbackSnapshotGeneration::new([0; 16], 0);
        let mut screen = recovered_scrollback_screen(Some(generation));
        let limits_of = |max_total_lines| ScreenCheckpointLimits {
            max_total_lines,
            ..crate::terminalstate::checkpoint::TerminalCheckpointLimits::default().screen_limits()
        };

        let mut usage = ScreenCheckpointUsage::default();
        assert_eq!(
            screen.preflight_resident_checkpoint_usage(&limits_of(5), &mut usage),
            Ok(0)
        );
        assert_eq!(usage.lines, 5);

        let mut usage = ScreenCheckpointUsage::default();
        assert_eq!(
            screen.preflight_resident_checkpoint_usage(&limits_of(3), &mut usage),
            Ok(2)
        );
        // Only what stays is charged.
        assert_eq!(usage.lines, 3);

        let mut usage = ScreenCheckpointUsage::default();
        assert!(matches!(
            screen.preflight_resident_checkpoint_usage(&limits_of(1), &mut usage),
            Err(ScreenCheckpointCaptureError::ResourceLimit {
                resource: "screen_lines",
                ..
            })
        ));

        let mut usage = ScreenCheckpointUsage::default();
        screen
            .fit_recovered_history_to_checkpoint(&limits_of(3), &mut usage)
            .unwrap();
        assert_eq!(screen.lines.len(), 3);
        assert_eq!(screen.stable_row_index_offset, 12);
        assert_eq!(screen.lines.front().unwrap().as_str(), "hot-replayed");
        screen.preflight_recovery_checkpoint_boundary().unwrap();
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn recovery_activation_publication_failure_retains_every_resident_row() {
        let generation = crate::config::ScrollbackSnapshotGeneration::new([0; 16], 0);
        let mut screen = recovered_scrollback_screen(Some(generation));
        let before_lines = screen.lines.clone();
        let before_offset = screen.stable_row_index_offset;
        let sink = Arc::new(TestColdScrollbackSink::default());
        sink.fail_replace.store(true, Ordering::Relaxed);
        let live_config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            scrollback: 5,
            scrollback_tier: crate::config::ScrollbackTierConfig {
                enabled: true,
                hot_lines: 1,
                warm_max_bytes: 0,
            },
            cold_sink: Some(sink.clone()),
            ..TestTermConfig::default()
        });

        assert_eq!(
            screen.activate_recovered_scrollback(&live_config),
            Err(ScrollbackActivationError::Spill(
                ScrollbackSpillError::StorageUnavailable,
            )),
        );
        assert_eq!(screen.lines, before_lines);
        assert_eq!(screen.stable_row_index_offset, before_offset);
        assert!(screen.recovery_scrollback.is_some());
        assert_eq!(sink.retained_scrollback_rows(), 0);
    }

    #[test]
    fn resize_padding_borrows_bidi_mode_from_existing_lines() {
        let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig::default());
        let mut screen = Screen::new(test_size(2, 4, 96), &config, true, 0, rtl_bidi_mode());

        screen.resize(test_size(4, 4, 96), test_cursor(0, 1, 1), 2, false);

        for line in &screen.lines {
            assert_eq!(
                line.bidi_info(),
                (true, ParagraphDirectionHint::RightToLeft)
            );
        }
    }

    #[test]
    fn conpty_resize_padding_borrows_bidi_mode_from_existing_lines() {
        let rtl_mode = rtl_bidi_mode();
        let mut screen = {
            let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig::default());
            Screen::new(test_size(2, 4, 96), &config, true, 0, rtl_mode)
        };
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=3 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), rtl_mode);
        }

        let len_before = screen.lines.len();
        screen.resize(test_size(4, 4, 96), test_cursor(0, 1, 10), 11, true);

        assert!(
            screen.lines.len() > len_before,
            "conpty resize should append rows after the cursor"
        );
        for line in screen.lines.iter().skip(len_before) {
            assert_eq!(
                line.bidi_info(),
                (true, ParagraphDirectionHint::RightToLeft)
            );
        }
    }

    #[test]
    fn resize_wrap_policy_defaults_preserve_hot_path_budget() {
        // TestTermConfig::default() explicitly disables scorecard for test isolation.
        // This test verifies the Screen correctly reflects the config it was given.
        let screen = test_screen(3, 4, 96);
        let policy = screen.resize_wrap_policy();
        assert_eq!(
            policy.kp_cost_model,
            MonospaceKpCostModel::terminal_default()
        );
        assert!(
            !policy.scorecard_enabled,
            "scorecard should reflect TestTermConfig default (disabled for test isolation)"
        );
        assert!(
            !policy.readability_gate.enabled,
            "readability gate should reflect TestTermConfig default (disabled for test isolation)"
        );
    }

    #[test]
    fn resize_wrap_production_defaults_enable_scorecard_and_gate() {
        // Verify that the production defaults (ResizeWrapPolicy::default())
        // have scorecard and readability gate enabled with sensible thresholds.
        let policy = ResizeWrapPolicy::default();
        assert!(
            policy.scorecard_enabled,
            "production default should enable scorecard for resize quality telemetry"
        );
        assert!(
            policy.readability_gate.enabled,
            "production default should enable readability gate"
        );
        assert_eq!(
            policy.readability_gate.max_line_badness_delta, 500,
            "production default max_line_badness_delta"
        );
        assert_eq!(
            policy.readability_gate.max_total_badness_delta, 2000,
            "production default max_total_badness_delta"
        );
        assert_eq!(
            policy.readability_gate.max_fallback_ratio_percent, 20,
            "production default max_fallback_ratio_percent"
        );
    }

    #[test]
    fn resize_wrap_policy_seeds_from_terminal_configuration() {
        let mut tuned_model = MonospaceKpCostModel::terminal_default();
        tuned_model.badness_scale = 42_000;
        tuned_model.forced_break_penalty = 7_500;
        tuned_model.lookahead_limit = 24;
        tuned_model.max_dp_states = 2_048;

        let screen = test_screen_with_config(
            4,
            6,
            96,
            TestTermConfig {
                scrollback: 64,
                scrollback_tier: crate::config::ScrollbackTierConfig::default(),
                cold_sink: None,
                kp_cost_model: tuned_model,
                scorecard_enabled: true,
                readability_gate: ResizeReadabilityGatePolicy {
                    enabled: true,
                    max_line_badness_delta: 12_345,
                    max_total_badness_delta: 67_890,
                    max_fallback_ratio_percent: 150,
                },
                ..TestTermConfig::default()
            },
        );

        let policy = screen.resize_wrap_policy();
        assert_eq!(policy.kp_cost_model, tuned_model);
        assert!(policy.scorecard_enabled);
        assert!(policy.readability_gate.enabled);
        assert_eq!(policy.readability_gate.max_line_badness_delta, 12_345);
        assert_eq!(policy.readability_gate.max_total_badness_delta, 67_890);
        assert_eq!(
            policy.readability_gate.max_fallback_ratio_percent, 100,
            "screen policy should clamp invalid fallback thresholds"
        );
    }

    #[test]
    fn no_match_hyperlink_scans_preserve_cached_resize_layouts() {
        let mut screen = test_screen(3, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcd", &attrs, 0),
            Line::from_text("ef", &attrs, 0, None),
            Line::new(0),
        ]));
        let rules = vec![frankenterm_surface::hyperlink::Rule::new(r"https?://\S+", "$0").unwrap()];
        let mut cursor = test_cursor(1, 1, 1);
        for cols in [3, 4, 3] {
            cursor = screen.resize(test_size(3, cols, 96), cursor, 1, false);
            for line in &mut screen.lines {
                line.scan_and_create_hyperlinks(&rules);
                assert!(!line.has_hyperlink());
            }
        }
        assert_eq!(
            screen.rewrap_cache.as_ref().unwrap().wrapped_by_key.len(),
            2,
            "painting no-match hyperlinks must not throw away unchanged resize layouts"
        );
    }

    #[test]
    fn cached_logical_content_survives_distinct_width_plans_and_snapshot_clones() {
        let screen = test_screen(3, 20, 96);
        let logical = CachedLogicalLine {
            line: Line::from_text(
                &"界面 e\u{301} ffi ".repeat(12),
                &CellAttributes::blank(),
                1,
                None,
            ),
            wrap_source: Some(Arc::new(std::sync::OnceLock::new())),
        };
        let snapshot = logical.clone();
        let physical = VecDeque::new();
        let mut scratch = LineWrapWidthPrefixScratch::default();
        for (request, cols) in [8, 8, 13, 5, 21].iter().copied().enumerate() {
            let seqno = 2 + request as SequenceNo;
            let mut policy = screen.resize_wrap_policy;
            policy.scorecard_enabled = request != 4;
            policy.kp_cost_model.badness_scale += request as u64 * 997;
            let builds_before = REFLOW_RETAINED_SOURCE_BUILDS.with(|count| count.get());
            let replans_before = REFLOW_RETAINED_REPLAN_CALLS.with(|count| count.get());
            let (actual, scorecard) = Screen::wrap_logical_line_source_for_resize(
                &snapshot,
                &physical,
                cols,
                seqno,
                policy,
                &mut scratch,
            );
            assert_eq!(
                REFLOW_RETAINED_SOURCE_BUILDS.with(|count| count.get()) - builds_before,
                usize::from(request == 0),
                "only the first request extracts the retained source"
            );
            assert_eq!(
                REFLOW_RETAINED_REPLAN_CALLS.with(|count| count.get()) - replans_before,
                usize::from(request != 0),
                "the initializing request must consume its existing plan"
            );
            let (expected, expected_scorecard) = Screen::wrap_single_logical_line_for_resize(
                logical.line.clone(),
                cols,
                seqno,
                policy,
                &mut scratch,
            );
            let RewrapScratch::Lines(actual) = actual else {
                panic!("expected wrapped rows")
            };
            assert_eq!(actual, expected);
            assert_eq!(scorecard, expected_scorecard);
            assert_eq!(scorecard.is_some(), policy.scorecard_enabled);
            assert!(actual.iter().all(|line| line.current_seqno() == seqno));
            assert!(logical.wrap_source.as_ref().unwrap().get().is_some());
            assert!(std::ptr::eq(
                logical.wrap_source.as_ref().unwrap().get().unwrap(),
                snapshot.wrap_source.as_ref().unwrap().get().unwrap(),
            ));
        }
    }

    #[test]
    fn retained_wrap_concurrent_requests_plan_once_each_for_their_own_policy() {
        let logical = CachedLogicalLine {
            line: Line::from_text(
                &"界面 e\u{301} ffi => 🚀 ".repeat(64),
                &CellAttributes::blank(),
                1,
                None,
            ),
            wrap_source: Some(Arc::new(std::sync::OnceLock::new())),
        };
        let mut tuned_policy = ResizeWrapPolicy::default();
        tuned_policy.kp_cost_model.badness_scale = 42_000;
        tuned_policy.kp_cost_model.forced_break_penalty = 7_500;
        tuned_policy.kp_cost_model.lookahead_limit = 24;
        tuned_policy.kp_cost_model.max_dp_states = 2_048;
        let requests = [(8, 7, ResizeWrapPolicy::default()), (13, 11, tuned_policy)];
        let start = std::sync::Barrier::new(requests.len());
        let counts = std::thread::scope(|scope| {
            let workers = requests.map(|(cols, seqno, policy)| {
                let logical = &logical;
                let start = &start;
                scope.spawn(move || {
                    let builds_before = REFLOW_RETAINED_SOURCE_BUILDS.with(|count| count.get());
                    let replans_before = REFLOW_RETAINED_REPLAN_CALLS.with(|count| count.get());
                    let mut scratch = LineWrapWidthPrefixScratch::default();
                    start.wait();
                    let (actual, scorecard) = Screen::wrap_logical_line_source_for_resize(
                        logical,
                        &VecDeque::new(),
                        cols,
                        seqno,
                        policy,
                        &mut scratch,
                    );
                    let builds =
                        REFLOW_RETAINED_SOURCE_BUILDS.with(|count| count.get()) - builds_before;
                    let replans =
                        REFLOW_RETAINED_REPLAN_CALLS.with(|count| count.get()) - replans_before;
                    let (expected, expected_scorecard) =
                        Screen::wrap_single_logical_line_for_resize(
                            logical.line.clone(),
                            cols,
                            seqno,
                            policy,
                            &mut scratch,
                        );
                    let RewrapScratch::Lines(actual) = actual else {
                        panic!("expected wrapped rows")
                    };
                    assert_eq!(actual, expected);
                    assert_eq!(scorecard, expected_scorecard);
                    assert!(actual.iter().all(|line| line.current_seqno() == seqno));
                    assert_eq!(builds + replans, 1, "one plan per caller");
                    (builds, replans)
                })
            });
            workers.map(|worker| worker.join().expect("retained wrap request must complete"))
        });
        assert_eq!(counts.iter().map(|(builds, _)| builds).sum::<usize>(), 1);
        assert_eq!(counts.iter().map(|(_, replans)| replans).sum::<usize>(), 1);
        assert!(logical.wrap_source.as_ref().unwrap().get().is_some());
    }

    #[test]
    fn resize_cache_snapshot_shares_immutable_arrays_and_keeps_lru_independent() {
        let mut screen = test_screen(3, 20, 96);
        screen.lines = Rows::Legacy(
            (0..16)
                .map(|index| {
                    Line::from_text(
                        &format!("{index:02} 界e\u{301} abcdefghijklmnop"),
                        &CellAttributes::blank(),
                        1,
                        None,
                    )
                })
                .collect(),
        );
        let cursor = screen.resize(test_size(3, 8, 96), test_cursor(0, 2, 1), 2, false);
        let before = Arc::clone(screen.rewrap_cache.as_ref().unwrap());
        let old_key = WrapCacheKey {
            physical_cols: 8,
            dpi: 96,
        };
        let before_order = before.wrap_key_order.clone();
        assert!(
            before.wrapped_by_key[&old_key].row_prefix.get().is_none(),
            "uncached synchronous reflow must not build a second prefix"
        );
        let mut prepared = screen
            .capture_reflow_preparation(test_size(3, 5, 96), cursor)
            .unwrap();
        assert!(prepared.prepare(|| false));
        let after = prepared.snapshot.rewrap_cache.as_ref().unwrap();
        assert!(!Arc::ptr_eq(&before, after), "cache metadata must detach");
        assert!(Arc::ptr_eq(&before.logical_lines, &after.logical_lines));
        assert!(Arc::ptr_eq(
            &before.wrapped_by_key[&old_key].lines,
            &after.wrapped_by_key[&old_key].lines,
        ));
        assert!(Arc::ptr_eq(
            &before.wrapped_by_key[&old_key].row_prefix,
            &after.wrapped_by_key[&old_key].row_prefix,
        ));
        assert_eq!(before.wrap_key_order, before_order);
        assert_eq!(before.wrapped_by_key.len(), 1);
        assert_eq!(after.wrapped_by_key.len(), 2);

        let mut cache = after.as_ref().clone();
        let hit = cache.get_wrapped(old_key).unwrap();
        let prefix_builds_before = REFLOW_ROW_PREFIX_BUILDS.with(|count| count.get());
        let hit_prefix = Arc::clone(hit.row_prefix());
        assert!(Arc::ptr_eq(
            &hit_prefix,
            before.wrapped_by_key[&old_key].row_prefix(),
        ));
        assert_eq!(
            REFLOW_ROW_PREFIX_BUILDS.with(|count| count.get()),
            prefix_builds_before + 1,
            "all snapshots must reuse the first initialized target prefix"
        );
        assert!(Arc::ptr_eq(
            &hit.lines,
            &before.wrapped_by_key[&old_key].lines,
        ));
        let original_rows = hit.lines.clone();
        for cols in 30..30 + MAX_WRAP_CACHE_ENTRIES {
            cache.insert_wrapped(
                WrapCacheKey {
                    physical_cols: cols,
                    dpi: 96,
                },
                vec![Arc::from(vec![Line::from_text(
                    "retained",
                    &CellAttributes::blank(),
                    1,
                    None,
                )])],
                None,
                None,
            );
        }
        assert_eq!(cache.wrapped_by_key.len(), MAX_WRAP_CACHE_ENTRIES);
        assert!(!cache.wrapped_by_key.contains_key(&old_key));
        assert!(Arc::ptr_eq(
            &original_rows,
            &before.wrapped_by_key[&old_key].lines,
        ));
        assert_eq!(before.wrapped_by_key.len(), 1);
        cache.clear_wraps();
        assert!(cache.wrapped_by_key.is_empty());
        assert!(cache.wrap_key_order.is_empty());
        assert_eq!(before.wrapped_by_key.len(), 1);
    }

    #[test]
    fn retained_wrap_budget_charges_word_metadata_before_admission() {
        let line = Line::from_text("alpha beta gamma", &CellAttributes::blank(), 1, None);
        let width_only_budget = line.len()
            * (std::mem::size_of::<Cell>()
                + std::mem::size_of::<usize>()
                + std::mem::size_of::<u128>())
            + std::mem::size_of::<LineWrapLayout>()
            + std::mem::size_of::<LineWrapWidthPrefixScratch>()
            + std::mem::size_of::<u128>();
        let cache =
            LogicalLineWrapCache::with_token_budget(None, vec![line.clone()], width_only_budget);
        assert!(cache.logical_lines[0].wrap_source.is_none());
        assert_eq!(cache.logical_lines[0].line, line);
        let (actual, _) = Screen::wrap_logical_line_source_for_resize(
            &cache.logical_lines[0],
            &VecDeque::new(),
            8,
            2,
            ResizeWrapPolicy::default(),
            &mut LineWrapWidthPrefixScratch::default(),
        );
        let RewrapScratch::Lines(actual) = actual else {
            panic!("uncached wrapping must remain available under retention pressure")
        };
        assert_eq!(actual, line.wrap(8, 2));
    }

    #[test]
    fn retained_wrap_budget_prefers_recent_lines_without_changing_row_order() {
        let first = Line::from_text("first", &CellAttributes::blank(), 1, None);
        let last = Line::from_text("last!", &CellAttributes::blank(), 1, None);
        let one_line_budget = first.len()
            * (std::mem::size_of::<Cell>()
                + 2 * std::mem::size_of::<u128>()
                + std::mem::size_of::<bool>())
            + (2 * first.len()).max(8) * std::mem::size_of::<usize>()
            + std::mem::size_of::<std::sync::OnceLock<LineWrapLayout>>()
            + std::mem::size_of::<LineWrapWidthPrefixScratch>()
            + std::mem::size_of::<u128>()
            + 6 * std::mem::size_of::<usize>();
        let cache = LogicalLineWrapCache::with_token_budget(
            None,
            vec![first.clone(), last.clone()],
            one_line_budget,
        );
        assert_eq!(cache.logical_lines[0].line, first);
        assert_eq!(cache.logical_lines[1].line, last);
        assert!(cache.logical_lines[0].wrap_source.is_none());
        assert!(cache.logical_lines[1].wrap_source.is_some());
        let screen = test_screen(3, 20, 96);
        let (actual, _) = Screen::wrap_logical_line_source_for_resize(
            &cache.logical_lines[0],
            &VecDeque::new(),
            2,
            2,
            screen.resize_wrap_policy,
            &mut LineWrapWidthPrefixScratch::default(),
        );
        let RewrapScratch::Lines(actual) = actual else {
            panic!("expected wrapped rows")
        };
        assert_eq!(actual, first.wrap(2, 2));
    }

    #[test]
    fn cached_no_match_scan_cannot_suppress_a_new_rule_epoch() {
        use frankenterm_surface::hyperlink::Rule;
        let mut screen = test_screen(4, 6, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcdef", &attrs, 1, None),
            Line::from_text("xy", &attrs, 1, None),
            Line::new(1),
            Line::new(1),
        ]));
        let old_rules = vec![Rule::new("never-matches", "$0").unwrap()];
        for line in &mut screen.lines {
            line.scan_and_create_hyperlinks(&old_rules);
        }
        let cursor = screen.resize(test_size(4, 4, 96), test_cursor(0, 0, 1), 1, false);
        assert!(screen.rewrap_cache.as_ref().unwrap().logical_lines[0]
            .line
            .implicit_hyperlinks_are_scanned());
        let cursor = screen.resize(test_size(4, 3, 96), cursor, 1, false);
        // Rule epochs can change at the SAME sequence. The cache contains a
        // valid old no-match result, but the current lines need the new rules.
        for line in &mut screen.lines {
            line.invalidate_implicit_hyperlinks(1);
        }
        let mut fresh = screen.clone();
        fresh.rewrap_cache = None;
        let actual_cursor = screen.resize(test_size(4, 4, 96), cursor, 1, false);
        let fresh_cursor = fresh.resize(test_size(4, 4, 96), cursor, 1, false);
        assert_eq!(actual_cursor, fresh_cursor);
        assert_eq!(
            screen.rewrap_cache.as_ref().unwrap().wrapped_by_key.len(),
            2
        );
        let new_rules = vec![Rule::new("abcdef|xy", "https://new.example/$0").unwrap()];
        for target in [&mut screen, &mut fresh] {
            for range in Screen::logical_line_physical_ranges(target.lines.reflow_source()) {
                let mut lines: Vec<_> = target
                    .lines
                    .iter_mut()
                    .skip(range.start)
                    .take(range.len())
                    .collect();
                Line::apply_hyperlink_rules(&new_rules, &mut lines);
            }
        }
        assert_eq!(screen.lines, fresh.lines);
        let links: Vec<_> = screen
            .lines
            .iter()
            .flat_map(Line::visible_cells)
            .filter_map(|cell| cell.attrs().hyperlink().cloned())
            .collect();
        assert_eq!(
            links.len(),
            8,
            "new rules must reach wrapped and unwrapped records"
        );
        assert_eq!(
            links
                .iter()
                .filter(|link| link.uri() == "https://new.example/xy")
                .count(),
            2
        );
    }

    #[test]
    fn rewrap_cache_tracks_width_and_dpi_keys() {
        let mut screen = test_screen(3, 4, 96);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcd", &attrs, 0),
            Line::from_text("ef", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(1, 1, 1);
        let cursor = screen.resize(test_size(3, 3, 96), cursor, 1, false);

        let cache = screen.rewrap_cache.as_ref().expect("rewrap cache to exist");
        assert_eq!(cache.wrapped_by_key.len(), 1);
        assert!(
            cache.wrapped_by_key.contains_key(&WrapCacheKey {
                physical_cols: 3,
                dpi: 96
            }),
            "expected resize key 3x96 in wrap cache"
        );

        let cursor = screen.resize(test_size(3, 4, 96), cursor, 2, false);
        let cache = screen.rewrap_cache.as_ref().expect("rewrap cache to exist");
        assert_eq!(cache.wrapped_by_key.len(), 2);
        assert!(
            cache.wrapped_by_key.contains_key(&WrapCacheKey {
                physical_cols: 4,
                dpi: 96
            }),
            "expected resize key 4x96 in wrap cache"
        );

        let _cursor = screen.resize(test_size(3, 4, 144), cursor, 3, false);
        let cache = screen.rewrap_cache.as_ref().expect("rewrap cache to exist");
        assert_eq!(
            cache.wrapped_by_key.len(),
            0,
            "dpi change should clear wrap cache keys"
        );
    }

    #[test]
    fn prepared_reflow_matches_synchronous_geometry_and_cursor() {
        for (conpty, initial_cursor_y) in [(false, 1), (false, 3), (true, 1), (true, 3)] {
            let mut screen = test_screen(4, 8, 96);
            let attrs = CellAttributes::blank();
            screen.lines = Rows::Legacy(VecDeque::from(vec![
                Line::from_text_with_wrapped_last_col("ab界cdef", &attrs, 1),
                Line::from_text("e\u{301}🦀z", &attrs, 1, None),
                Line::from_text("abcdefghijklmno", &attrs, 1, None),
                Line::new(1),
            ]));
            // Cover both the original last-row cursor and a cursor above a
            // trailing blank, exercising worker/live pruning parity.
            let mut cursor = test_cursor(0, initial_cursor_y, 1);
            for (index, (rows, cols, dpi)) in [
                (3, 3, 96),
                (6, 11, 144),
                (1, 2, 144),
                (4, 8, 96),
                (3, 3, 96),
            ]
            .iter()
            .copied()
            .enumerate()
            {
                let size = test_size(rows, cols, dpi);
                let seqno = index + 2;
                let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
                assert!(prepared.prepare(|| false));
                assert!(screen.matches_reflow_preparation(&prepared, size, cursor));
                let mut synchronous = screen.clone();
                let expected = synchronous.resize(size, cursor, seqno, conpty);
                cursor = screen.resize_with_prepared_reflow(
                    size,
                    cursor,
                    seqno,
                    conpty,
                    Some(&mut prepared),
                );
                assert!(
                    !prepared.ready,
                    "the validated preparation must be consumed"
                );
                assert_eq!(cursor, expected);
                assert_eq!(screen.lines, synchronous.lines);
                assert_eq!(screen.physical_rows, synchronous.physical_rows);
                assert_eq!(screen.physical_cols, synchronous.physical_cols);
                assert_eq!(
                    screen.last_resize_wrap_scorecard,
                    synchronous.last_resize_wrap_scorecard
                );
            }
        }
    }

    #[test]
    fn prepared_reflow_skips_source_rehash_but_stale_work_uses_fresh_source() {
        for stale in [false, true] {
            let mut screen = test_screen_with_scorecard(3, 20);
            screen.lines = Rows::Legacy(
                (0..12)
                    .map(|index| {
                        Line::from_text(
                            &format!("{index:02} 界👩‍💻e\u{301} abcdefghijklmnop"),
                            &CellAttributes::blank(),
                            1,
                            None,
                        )
                    })
                    .collect(),
            );
            let cursor = test_cursor(0, 2, 1);
            let size = test_size(3, 7, 96);
            assert!(screen.rewrap_cache.is_none());
            let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            REFLOW_LAYOUT_LINE_HASHES.with(|count| count.set(0));
            assert!(prepared.prepare(|| false));
            assert_eq!(
                REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get()),
                0,
                "cold preparation must not hash the initial source"
            );
            assert_eq!(
                prepared
                    .snapshot
                    .rewrap_cache
                    .as_ref()
                    .unwrap()
                    .source_signature,
                None,
                "prepared source rows have not authorized a generic cache lookup"
            );
            let key = WrapCacheKey {
                physical_cols: size.cols,
                dpi: size.dpi,
            };
            let prepared_target = &prepared
                .snapshot
                .rewrap_cache
                .as_ref()
                .unwrap()
                .wrapped_by_key[&key];
            let prepared_prefix = Arc::clone(
                prepared_target
                    .row_prefix
                    .get()
                    .expect("worker must initialize the target prefix before commit"),
            );
            let mut expected_prefix = vec![0];
            for chunk in prepared_target.lines.iter() {
                expected_prefix.push(expected_prefix.last().unwrap() + chunk.len());
            }
            assert_eq!(prepared_prefix.as_ref(), expected_prefix.as_slice());
            assert_eq!(REFLOW_LAYOUT_LINE_HASHES.with(|count| count.get()), 0);
            assert!(
                prepared
                    .snapshot
                    .rewrap_cache
                    .as_ref()
                    .unwrap()
                    .published_target
                    .is_none(),
                "unpublished targets must not authorize their source cache"
            );
            if stale {
                // Keep the sequence unchanged: only exact source validation
                // protects this mutation from an old prepared target.
                screen.lines[0].set_cell(0, Cell::new('Z', CellAttributes::blank()), 1);
            }
            let mut expected = screen.clone();
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            let expected_cursor = expected.resize(size, cursor, 2, false);
            assert_eq!(
                REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get()),
                1,
                "direct cold resizing must retain its initial source hash"
            );
            assert!(expected.last_resize_wrap_scorecard.is_some());
            assert!(expected.last_resize_wrap_gate_payload.is_some());
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            REFLOW_FULL_LAYOUT_SIGNATURE_SCANS.with(|count| count.set(0));
            REFLOW_ROW_PREFIX_BUILDS.with(|count| count.set(0));
            REFLOW_CURSOR_PREFIX_SCANS.with(|count| count.set(0));
            let actual_cursor =
                screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
            let scans = REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get());
            let full_scans = REFLOW_FULL_LAYOUT_SIGNATURE_SCANS.with(|count| count.get());
            let prefix_builds = REFLOW_ROW_PREFIX_BUILDS.with(|count| count.get());
            let cursor_scans = REFLOW_CURSOR_PREFIX_SCANS.with(|count| count.get());
            assert_eq!(prepared.was_applied(), !stale);
            if stale {
                assert!(scans > 0, "stale work must use the source-hashing fallback");
                assert!(
                    prefix_builds > 0,
                    "stale rows require a fresh target prefix"
                );
                assert!(
                    cursor_scans > 0,
                    "stale source requires live cursor mapping"
                );
            } else {
                assert_eq!(scans, 0, "validated commit must not hash the source again");
                assert_eq!(
                    full_scans, 0,
                    "immutable target publication needs no full hash"
                );
                assert_eq!(
                    cursor_scans, 0,
                    "accepted commit must reuse worker cursor mapping"
                );
                assert_eq!(
                    prefix_builds, 0,
                    "commit must not rebuild the prepared prefix"
                );
                assert!(Arc::ptr_eq(
                    &prepared_prefix,
                    screen.rewrap_cache.as_ref().unwrap().wrapped_by_key[&key].row_prefix(),
                ));
            }
            let cache = screen.rewrap_cache.as_ref().unwrap();
            assert_eq!(cache.source_signature, None);
            assert!(cache.matches_published_target(screen.lines.reflow_source()));
            assert_eq!(actual_cursor, expected_cursor);
            assert_eq!(screen.lines, expected.lines);
            assert_eq!(screen.physical_cols, expected.physical_cols);
            assert_eq!(screen.physical_rows, expected.physical_rows);
            assert_eq!(
                screen.stable_row_index_offset,
                expected.stable_row_index_offset
            );
            assert_eq!(
                screen.last_resize_wrap_scorecard,
                expected.last_resize_wrap_scorecard
            );
            assert_eq!(
                screen.last_resize_wrap_gate_payload,
                expected.last_resize_wrap_gate_payload
            );
        }
    }

    #[test]
    fn unsigned_prepared_cache_cannot_authorize_direct_reuse() {
        for mutate_source in [false, true] {
            let mut screen = test_screen_with_scorecard(3, 20);
            screen.lines = Rows::Legacy(
                (0..12)
                    .map(|index| {
                        Line::from_text(
                            &format!("{index:02} 界👩‍💻e\u{301} אב abcdefghijklmnop"),
                            &CellAttributes::blank(),
                            1,
                            None,
                        )
                    })
                    .collect(),
            );
            let cursor = test_cursor(0, 2, 1);
            let size = test_size(3, 7, 96);
            let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
            assert!(prepared.prepare(|| false));
            assert_eq!(
                prepared
                    .snapshot
                    .rewrap_cache
                    .as_ref()
                    .unwrap()
                    .source_signature,
                None
            );
            // Exercise an unsigned cache reaching the generic lookup without
            // the exact-source publication guard, including a same-seqno edit.
            screen.rewrap_cache = prepared.snapshot.rewrap_cache.clone();
            if mutate_source {
                screen.lines[0].set_cell(0, Cell::new('Z', CellAttributes::blank()), 1);
            }
            let mut expected = screen.clone();
            expected.rewrap_cache = None;
            let source_signature = screen.compute_layout_signature();
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            let (_, _, logical_hit, wrapped_hit, _) = screen
                .logical_wraps_for_resize(size.cols, 2, true, &|| false)
                .unwrap();
            assert!(!logical_hit, "None must never match a source signature");
            assert!(!wrapped_hit, "unsigned prepared rows cannot be reused");
            assert_eq!(
                REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get()),
                1,
                "direct reconstruction must compute a real source signature"
            );
            assert_eq!(
                screen.rewrap_cache.as_ref().unwrap().source_signature,
                Some(source_signature)
            );

            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            let (_, _, logical_hit, wrapped_hit, _) = screen
                .logical_wraps_for_resize(size.cols, 2, true, &|| false)
                .unwrap();
            assert!(
                logical_hit && wrapped_hit,
                "signed direct caches remain reusable"
            );
            assert_eq!(
                REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get()),
                1,
                "a warm hit still validates the complete current source"
            );
            let actual_cursor = screen.resize(size, cursor, 2, false);
            let expected_cursor = expected.resize(size, cursor, 2, false);
            assert_eq!(actual_cursor, expected_cursor);
            assert_eq!(screen.lines, expected.lines);
            assert_eq!(screen.physical_cols, expected.physical_cols);
            assert_eq!(screen.physical_rows, expected.physical_rows);
            assert_eq!(
                screen.stable_row_index_offset,
                expected.stable_row_index_offset
            );
            assert_eq!(
                screen.last_resize_wrap_scorecard,
                expected.last_resize_wrap_scorecard
            );
            assert_eq!(
                screen.last_resize_wrap_gate_payload,
                expected.last_resize_wrap_gate_payload
            );
        }
    }

    #[test]
    fn prepared_reflow_reuses_exact_rows_after_cursor_only_parser_activity() {
        for (action, reuse) in [
            (b"\x1b[?25l".as_slice(), true),
            (b"\x1b[5 q".as_slice(), true),
            // CR deliberately publishes the row dirty; retain that exact
            // source fence even though its printable contents are unchanged.
            (b"\r".as_slice(), false),
            (b"\x1b[3G".as_slice(), true),
        ] {
            let config: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig::default());
            let mut term = crate::Terminal::new(
                test_size(4, 20, 96),
                config,
                "prepared-cursor",
                "test",
                Box::new(Vec::<u8>::new()),
            );
            term.advance_bytes("界e\u{301} abcdefghijklmnopqrstuvwxyz".as_bytes());
            let source_cursor = term.cursor_pos();
            let size = test_size(4, 7, 96);
            let mut prepared = term
                .screen()
                .capture_reflow_preparation(size, source_cursor)
                .unwrap();
            assert!(prepared.prepare(|| false));
            assert!(prepared.source_logical_cursor.unwrap().1 > source_cursor.x);
            term.advance_bytes(action);
            let cursor = term.cursor_pos();
            assert_ne!(cursor, source_cursor, "parser action {action:?}");
            assert_eq!(cursor.y, source_cursor.y);
            let seqno = term.current_seqno().checked_add(1).unwrap();
            let mut synchronous = term.screen().clone();
            let expected_cursor = synchronous.resize(size, cursor, seqno, false);
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            let actual_cursor = term.screen_mut().resize_with_prepared_reflow(
                size,
                cursor,
                seqno,
                false,
                Some(&mut prepared),
            );
            assert_eq!(prepared.was_applied(), reuse, "parser action {:?}", action);
            let scans = REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get());
            if reuse {
                assert_eq!(scans, 0);
            } else {
                assert!(scans > 0, "CR must retain fresh-source fallback");
            }
            assert_eq!(actual_cursor, expected_cursor, "parser action {action:?}");
            assert_eq!(
                term.screen().lines,
                synchronous.lines,
                "parser action {action:?}"
            );
            assert_eq!(actual_cursor.shape, cursor.shape);
            assert_eq!(actual_cursor.visibility, cursor.visibility);
        }
    }

    #[test]
    fn prepared_reflow_rejects_backwards_cursor_sequence_and_offset_overflow() {
        let mut screen = test_screen(3, 8, 96);
        screen.lines[0] = Line::from_text("abcdefgh", &CellAttributes::blank(), 1, None);
        screen.lines[0].set_last_cell_was_wrapped(true, 1);
        screen.lines[1] = Line::from_text("ijkl", &CellAttributes::blank(), 1, None);
        let cursor = test_cursor(2, 1, 2);
        let size = test_size(3, 4, 96);
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        assert!(prepared.prepare(|| false));
        assert!(screen.matches_reflow_preparation(&prepared, size, cursor));
        let backwards = CursorPosition { seqno: 1, ..cursor };
        assert!(prepared.logical_cursor_for(backwards).is_none());
        assert!(!screen.matches_reflow_preparation(&prepared, size, backwards));
        let overflow = CursorPosition {
            x: usize::MAX,
            ..cursor
        };
        assert!(prepared.logical_cursor_for(overflow).is_none());
        assert!(!screen.matches_reflow_preparation(&prepared, size, overflow));
    }

    #[test]
    fn prepared_reflow_rejects_changed_source_and_policy() {
        for mutation in 0..8 {
            let mut screen = test_screen(3, 8, 96);
            let attrs = CellAttributes::blank();
            screen.lines = Rows::Legacy(VecDeque::from(vec![
                Line::from_text("abcdefghijkl", &attrs, 1, None),
                Line::from_text("界e\u{301}z", &attrs, 1, None),
                Line::new(1),
            ]));
            let mut cursor = test_cursor(0, 2, 1);
            let size = test_size(3, 4, 96);
            let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
            assert!(prepared.prepare(|| false));
            match mutation {
                // Deliberately retain the same seqno: content validation must
                // not rely on every mutable caller incrementing it.
                0 => {
                    screen.lines[0].set_cell(0, Cell::new('Z', attrs.clone()), 1);
                }
                1 => {
                    screen.lines[0].set_last_cell_was_wrapped(true, 1);
                }
                2 => {
                    screen.lines.push_front(Line::new(1));
                }
                3 => {
                    screen.stable_row_index_offset += 1;
                }
                4 => {
                    screen.resize_wrap_policy.kp_cost_model.lookahead_limit = 1;
                }
                5 => {
                    cursor.y = 1;
                }
                6 => {
                    screen.dpi = 144;
                }
                7 => {
                    screen.lines[0].set_cell(0, Cell::new('界', attrs.clone()), 1);
                }
                _ => unreachable!(),
            }
            assert!(!screen.matches_reflow_preparation(&prepared, size, cursor));
            let mut synchronous = screen.clone();
            let expected = synchronous.resize(size, cursor, 2, false);
            let actual =
                screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
            assert!(prepared.ready, "stale work must not be installed");
            assert_eq!(actual, expected, "mutation {mutation}");
            assert_eq!(screen.lines, synchronous.lines, "mutation {mutation}");
        }
    }

    #[test]
    fn stale_preparation_reuses_unchanged_line_wraps_without_installing_layout() {
        let mut screen = test_screen(3, 80, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(
            (0..64)
                .map(|index| {
                    Line::from_text(
                        &format!("{index:04} abc界e\u{301}defghijklmnop"),
                        &attrs,
                        1,
                        None,
                    )
                })
                .collect(),
        );
        let cursor = test_cursor(0, 2, 1);
        let size = test_size(3, 8, 96);
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        assert!(prepared.prepare(|| false));
        // Same-seqno mutation deliberately rules out seqno-only validation.
        screen
            .lines
            .back_mut()
            .unwrap()
            .set_cell(0, Cell::new('Z', attrs), 1);
        assert!(!screen.matches_reflow_preparation(&prepared, size, cursor));
        let mut synchronous = screen.clone();
        let expected = synchronous.resize(size, cursor, 2, false);
        let actual =
            screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
        assert!(!prepared.was_applied(), "stale layout must remain rejected");
        assert_eq!(actual, expected);
        assert_eq!(screen.lines, synchronous.lines);
        assert_eq!(
            screen.last_resize_wrap_scorecard,
            synchronous.last_resize_wrap_scorecard
        );
        assert_eq!(synchronous.rewrap_line_cache_hits, 0);
        assert_eq!(screen.rewrap_line_cache_hits, 63);
    }

    #[test]
    fn prepared_reflow_cancels_between_batches_without_touching_live_screen() {
        let mut screen = test_screen(3, 8, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(
            (0..256)
                .map(|index| {
                    Line::from_text(&format!("{index:04} abc界defghijklmnop"), &attrs, 1, None)
                })
                .collect(),
        );
        let original = screen.lines.clone();
        let cursor = test_cursor(0, 2, 1);
        let size = test_size(3, 4, 96);
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        let checks = std::cell::Cell::new(0usize);
        assert!(!prepared.prepare(|| {
            checks.set(checks.get() + 1);
            checks.get() == 4
        }));
        assert_eq!(
            checks.get(),
            4,
            "cancellation must be observed before completing all batches"
        );
        assert!(!prepared.ready);
        assert_eq!(screen.lines, original);
        assert_eq!(screen.physical_cols, 8);
    }

    #[test]
    fn prepared_reflow_preserves_live_cold_work_counters() {
        let mut screen = test_screen(3, 8, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(
            (0..256)
                .map(|_| Line::from_text("abcdefghijklmnop", &attrs, 1, None))
                .collect(),
        );
        let cursor = test_cursor(0, 2, 1);
        let size = test_size(3, 4, 96);
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        assert!(prepared.prepare(|| false));
        let completed = prepared
            .snapshot
            .cold_scrollback_worker
            .completed_lines_total;
        assert!(completed > 0);
        screen.cold_scrollback_worker.completed_lines_total = 77;
        screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
        assert!(prepared.was_applied());
        assert_eq!(
            screen.cold_scrollback_worker.completed_lines_total,
            77 + completed
        );
    }

    #[test]
    fn prepared_reflow_accepts_no_match_scan_and_rechecks_new_rules() {
        use frankenterm_surface::hyperlink::Rule;
        let mut screen = test_screen(3, 6, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcdef", &attrs, 1, None),
            Line::from_text("xy", &attrs, 1, None),
            Line::new(1),
        ]));
        let cursor = test_cursor(0, 1, 1);
        let size = test_size(3, 4, 96);
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        let old_rules = vec![Rule::new("never-matches", "$0").unwrap()];
        for line in &mut screen.lines {
            line.scan_and_create_hyperlinks(&old_rules);
        }
        assert!(prepared.prepare(|| false));
        assert!(screen.matches_reflow_preparation(&prepared, size, cursor));
        screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
        assert!(prepared.was_applied());
        let new_rules = vec![Rule::new("xy", "https://new.example/$0").unwrap()];
        for line in &mut screen.lines {
            line.scan_and_create_hyperlinks(&new_rules);
        }
        assert!(screen
            .lines
            .iter()
            .flat_map(Line::visible_cells)
            .any(|cell| {
                cell.attrs()
                    .hyperlink()
                    .is_some_and(|link| link.uri() == "https://new.example/xy")
            }));
    }

    #[test]
    fn published_target_witness_matches_fresh_reflow_and_complete_line_state() {
        let mut attrs = CellAttributes::blank();
        attrs.set_hyperlink(Some(Arc::new(
            frankenterm_escape_parser::hyperlink::Hyperlink::new_with_id(
                "https://example.invalid/reflow",
                "stable-link",
            ),
        )));
        for text in [
            "abcdefghijklmnopqrstuvwxyz0123456789ABCDE".to_string(),
            "界👩‍💻e\u{301}אב".repeat(5),
        ] {
            let mut screen = test_screen(3, 20, 96);
            screen.lines = Rows::Legacy(
                (0..3)
                    .map(|_| Line::from_text(&text, &attrs, 1, None))
                    .collect(),
            );
            let mut cursor = test_cursor(0, 0, 1);
            let mut reused = 0;
            for (index, cols) in [7, 19, 11, 23, 7, 19, 11, 23].iter().copied().enumerate() {
                let key = WrapCacheKey {
                    physical_cols: cols,
                    dpi: 96,
                };
                if screen
                    .rewrap_cache
                    .as_ref()
                    .and_then(|cache| cache.wrapped_by_key.get(&key))
                    .is_some()
                {
                    reused += 1;
                }
                let mut fresh = screen.clone();
                fresh.rewrap_cache = None;
                fresh.clear_rewrap_line_cache();
                let seqno = index + 2;
                let expected = fresh.resize(test_size(3, cols, 96), cursor, seqno, false);
                cursor = screen.resize(test_size(3, cols, 96), cursor, seqno, false);
                assert_eq!(cursor, expected);
                // Line equality includes cells, attributes, wrap bits and seqno.
                assert_eq!(screen.lines, fresh.lines);
                assert_eq!(
                    screen.stable_row_index_offset,
                    fresh.stable_row_index_offset
                );
                let rebuilt = screen.rebuild_logical_lines_from_physical(seqno);
                let logical_text: Vec<_> = rebuilt
                    .iter()
                    .map(|line| {
                        line.line(screen.lines.reflow_source())
                            .as_str()
                            .into_owned()
                    })
                    .filter(|line| !line.is_empty())
                    .collect();
                assert_eq!(
                    logical_text,
                    vec![text.clone(); 3],
                    "width {cols} must retain the original three logical records"
                );
                let cache = screen.rewrap_cache.as_ref().unwrap();
                assert_eq!(cache.source_signature, None);
                assert!(cache.matches_published_target(screen.lines.reflow_source()));
                assert!(Arc::ptr_eq(
                    cache.published_target.as_ref().unwrap(),
                    &cache.wrapped_by_key[&key].lines,
                ));
            }
            assert!(reused >= 4, "must exercise repeated target layouts");
        }
    }

    #[test]
    fn published_target_preparation_skips_history_hashes_for_cached_and_unseen_widths() {
        let mut screen = test_screen_with_scorecard(3, 40);
        screen.lines = Rows::Legacy(
            (0..16)
                .map(|index| {
                    Line::from_text(
                        &format!("{index:02} 界👩‍💻e\u{301} אב abcdefghijklmnopqrstuvwxyz"),
                        &CellAttributes::blank(),
                        1,
                        None,
                    )
                })
                .collect(),
        );
        let mut cursor = test_cursor(2, 2, 1);
        for (index, cols) in [7, 19, 11, 7, 19, 5].iter().copied().enumerate() {
            let size = test_size(3, cols, 96);
            let mut fresh = screen.clone();
            fresh.rewrap_cache = None;
            fresh.clear_rewrap_line_cache();
            let expected = fresh.resize(size, cursor, index + 2, false);
            let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
            REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.set(0));
            REFLOW_FULL_LAYOUT_SIGNATURE_SCANS.with(|count| count.set(0));
            REFLOW_LAYOUT_LINE_HASHES.with(|count| count.set(0));
            assert!(prepared.prepare(|| false));
            assert_eq!(REFLOW_SOURCE_SIGNATURE_SCANS.with(|count| count.get()), 0);
            assert_eq!(
                REFLOW_FULL_LAYOUT_SIGNATURE_SCANS.with(|count| count.get()),
                0
            );
            assert_eq!(
                REFLOW_LAYOUT_LINE_HASHES.with(|count| count.get()),
                0,
                "preparation at width {cols} must not hash source or target physical rows"
            );
            cursor = screen.resize_with_prepared_reflow(
                size,
                cursor,
                index + 2,
                false,
                Some(&mut prepared),
            );
            assert!(prepared.was_applied());
            assert_eq!(cursor, expected);
            assert_eq!(screen.lines, fresh.lines);
            assert_eq!(
                screen.last_resize_wrap_scorecard,
                fresh.last_resize_wrap_scorecard
            );
            assert!(screen
                .rewrap_cache
                .as_ref()
                .unwrap()
                .matches_published_target(screen.lines.reflow_source()));
        }

        let cache = Arc::clone(screen.rewrap_cache.as_ref().unwrap());
        let rows = screen.lines.clone();
        let mut cancelled = screen
            .capture_reflow_preparation(test_size(3, 13, 96), cursor)
            .unwrap();
        let checks = std::cell::Cell::new(0);
        assert!(!cancelled.prepare(|| {
            checks.set(checks.get() + 1);
            checks.get() == 4
        }));
        assert!(!cancelled.ready && !cancelled.was_applied());
        assert!(Arc::ptr_eq(&cache, screen.rewrap_cache.as_ref().unwrap()));
        assert!(cache.matches_published_target(screen.lines.reflow_source()));
        assert_eq!(screen.lines, rows);
    }

    #[test]
    fn published_target_rejects_same_seqno_cell_attribute_wrap_order_and_length_changes() {
        let mut seed = test_screen(3, 40, 96);
        seed.lines = Rows::Legacy(
            (0..6)
                .map(|index| {
                    Line::from_text(
                        &format!("{index:02} abcdefghijklmnopqrstuvwxyz"),
                        &CellAttributes::blank(),
                        1,
                        None,
                    )
                })
                .collect(),
        );
        let cursor = seed.resize(test_size(3, 7, 96), test_cursor(0, 2, 1), 2, false);
        assert!(seed
            .rewrap_cache
            .as_ref()
            .unwrap()
            .matches_published_target(seed.lines.reflow_source()));
        for mutation in 0..6 {
            let mut screen = seed.clone();
            match mutation {
                0 => {
                    screen.lines[0].set_cell(0, Cell::new('Z', CellAttributes::blank()), 2);
                }
                1 => {
                    let mut attrs = CellAttributes::blank();
                    attrs.set_italic(true);
                    screen.lines[0].set_cell(0, Cell::new('0', attrs), 2);
                }
                2 => screen.lines[0].set_last_cell_was_wrapped(false, 2),
                3 => screen.lines.legacy_mut().swap(0, 1),
                4 => {
                    screen.lines.pop_back();
                }
                _ => screen.lines.push_back(Line::from_text(
                    "new row",
                    &CellAttributes::blank(),
                    2,
                    None,
                )),
            }
            assert!(screen.lines.iter().all(|line| line.current_seqno() == 2));
            assert!(!screen
                .rewrap_cache
                .as_ref()
                .unwrap()
                .matches_published_target(screen.lines.reflow_source()));
            let mut fresh = screen.clone();
            fresh.rewrap_cache = None;
            fresh.clear_rewrap_line_cache();
            let expected = fresh.resize(test_size(3, 11, 96), cursor, 3, false);
            let actual = screen.resize(test_size(3, 11, 96), cursor, 3, false);
            assert_eq!(actual, expected, "mutation {mutation}");
            assert_eq!(screen.lines, fresh.lines, "mutation {mutation}");
            assert_eq!(
                screen.rewrap_cache.as_ref().unwrap().wrapped_by_key.len(),
                1
            );
        }
    }

    #[test]
    fn reflow_pruning_discards_published_target_authority() {
        let mut screen = test_screen_with_config(
            1,
            12,
            96,
            TestTermConfig {
                scrollback: 0,
                ..Default::default()
            },
        );
        screen.lines = Rows::Legacy(VecDeque::from([
            Line::from_text("abcdefghijkl", &CellAttributes::blank(), 1, None),
            Line::new(1),
            Line::new(1),
        ]));
        let cursor = screen.rewrap_lines(
            (3, 1),
            (0, 0),
            2,
            None,
            &mut SelectionAnchorRegistry::default(),
            &mut None,
        );
        assert_eq!(cursor, (0, 0));
        assert_eq!(screen.lines.len(), 4, "two trailing blank rows were pruned");
        assert!(
            screen.rewrap_cache.is_none(),
            "pruned targets cannot authorize full logical reuse"
        );
        assert_eq!(screen.lines.back().unwrap().as_str(), "jkl");
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn a_cold_read_charges_each_image_allocation_once() {
        use frankenterm_cell::image::{ImageCell, ImageData, ImageDataType, TextureCoordinate};

        // A 0.5 MB picture across a 64-column row, as a durable image row
        // decodes it: every cell names the same allocation.
        let image_row = |image: &Arc<ImageData>| {
            let mut attrs = CellAttributes::blank();
            attrs.set_image(Box::new(ImageCell::new(
                TextureCoordinate::new_f32(0.0, 0.0),
                TextureCoordinate::new_f32(1.0, 1.0),
                Arc::clone(image),
            )));
            Line::from_text(&" ".repeat(64), &attrs, 1, None)
        };
        let picture = || {
            Arc::new(ImageData::with_data(ImageDataType::new_single_frame(
                256,
                512,
                vec![7; 256 * 512 * 4],
            )))
        };
        let charge = |limit| ColdReadCharge {
            used: 0,
            limit,
            index_failure: None,
            images: Default::default(),
        };
        let shared = picture();
        let row = image_row(&shared);
        let mut plain = row.clone();
        for cell in plain.cells_mut_for_attr_changes_only() {
            cell.attrs_mut().clear_images();
        }
        let mut plain_charge = charge(ScreenLineRead::MAX_PAYLOAD_BYTES);
        plain_charge.serialize_line(&plain).unwrap();
        let row_bytes = plain_charge.used;

        // Each cell's placement is charged, its picture once per read.
        let row_bytes = row_bytes + 64 * std::mem::size_of::<ImageCell>();
        let mut read = charge(ScreenLineRead::MAX_PAYLOAD_BYTES);
        for _ in 0..16 {
            read.serialize_line(&row)
                .expect("rows sharing one picture fit a read");
        }
        assert_eq!(read.used, shared.len() + 16 * row_bytes);
        // A row decoded on its own holds its own copy, charged once more,
        // even after that row is gone: the read holds what it charged.
        read.serialize_line(&image_row(&picture())).unwrap();
        assert_eq!(read.used, 2 * shared.len() + 17 * row_bytes);
        read.serialize_line(&image_row(&picture())).unwrap();
        assert_eq!(read.used, 3 * shared.len() + 18 * row_bytes);

        // The limit still holds, with its typed error.
        let mut tight = charge(shared.len());
        let error = tight.serialize_line(&row).unwrap_err();
        assert!(error.downcast_ref::<ColdReadPayloadLimit>().is_some());
    }

    #[test]
    fn image_wraps_keep_fresh_signatures_after_shared_content_mutation() {
        use frankenterm_cell::image::{ImageCell, ImageData, ImageDataType, TextureCoordinate};

        let image = Arc::new(ImageData::with_data(ImageDataType::new_single_frame(
            1,
            1,
            vec![1, 2, 3, 4],
        )));
        let mut attrs = CellAttributes::blank();
        attrs.set_image(Box::new(ImageCell::new(
            TextureCoordinate::new_f32(0.0, 0.0),
            TextureCoordinate::new_f32(1.0, 1.0),
            Arc::clone(&image),
        )));
        let mut screen = test_screen(3, 10, 96);
        screen.lines = Rows::Legacy(
            (0..3)
                .map(|_| Line::from_text("abcdefghijklmnopqrstuvwx", &attrs, 1, None))
                .collect(),
        );
        let mut cursor = test_cursor(0, 0, 1);
        let mut prepared = screen
            .capture_reflow_preparation(test_size(3, 8, 96), cursor)
            .unwrap();
        assert!(
            !prepared.prepare(|| false),
            "mutable images must remain synchronous"
        );
        assert!(!screen.lines[0].is_same_reflow_source(&screen.lines[0].clone()));
        for (seqno, cols) in [(2, 8), (3, 5), (4, 8)] {
            cursor = screen.resize(test_size(3, cols, 96), cursor, seqno, false);
            let cache = screen.rewrap_cache.as_ref().unwrap();
            assert_eq!(
                cache.source_signature,
                Some(screen.compute_layout_signature())
            );
            assert!(cache
                .wrapped_by_key
                .values()
                .all(|wrapped| wrapped.has_images));
            assert!(cache.published_target.is_none());
        }
        let before = screen.compute_layout_signature();
        {
            let mut payload = image.data_mut();
            let ImageDataType::Rgba8 { data, .. } = &mut *payload else {
                panic!("expected RGBA payload");
            };
            data[0] = 9;
        }
        assert_ne!(screen.compute_layout_signature(), before);
        let _ = screen.resize(test_size(3, 5, 96), cursor, 5, false);
        let cache = screen.rewrap_cache.as_ref().unwrap();
        assert_eq!(
            cache.source_signature,
            Some(screen.compute_layout_signature())
        );
        assert_eq!(
            cache.wrapped_by_key.len(),
            1,
            "changed image invalidates old wraps"
        );
        assert!(cache
            .wrapped_by_key
            .values()
            .all(|wrapped| wrapped.has_images));
        assert!(cache.published_target.is_none());
    }

    #[test]
    fn rewrap_cache_rebuilds_after_content_mutation() {
        let mut screen = test_screen(3, 4, 96);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcd", &attrs, 0),
            Line::from_text("ef", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(1, 1, 1);
        let cursor = screen.resize(test_size(3, 3, 96), cursor, 1, false);
        let cursor = screen.resize(test_size(3, 4, 96), cursor, 2, false);
        let cache = screen.rewrap_cache.as_ref().expect("rewrap cache to exist");
        assert_eq!(cache.wrapped_by_key.len(), 2);

        // Use a seqno that is already in play to verify that
        // content-shape based invalidation catches this mutation.
        screen.set_cell(0, 0, &Cell::new('Z', attrs.clone()), 2);

        let _cursor = screen.resize(test_size(3, 3, 96), cursor, 3, false);
        let cache = screen.rewrap_cache.as_ref().expect("rewrap cache to exist");
        assert_eq!(
            cache.wrapped_by_key.len(),
            1,
            "content mutation should rebuild wraps from canonical lines"
        );
        assert!(
            cache.wrapped_by_key.contains_key(&WrapCacheKey {
                physical_cols: 3,
                dpi: 96
            }),
            "rebuilt cache should contain only active resize key"
        );
    }

    #[test]
    fn rewrap_line_cache_reuses_unchanged_lines_after_partial_mutation() {
        let attrs = CellAttributes::blank();
        let mut screen = test_screen(8, 6, 96);
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcdef", &attrs, 0, None),
            Line::from_text("mnopqr", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(0, 1, 1);
        let cursor = screen.resize(test_size(8, 3, 96), cursor, 1, false);
        let _cursor = screen.resize(test_size(8, 4, 96), cursor, 2, false);
        assert!(
            !screen.rewrap_line_cache.is_empty(),
            "initial resizes should populate per-line wrap cache"
        );

        screen.set_cell(0, 0, &Cell::new('Z', attrs.clone()), 3);

        let mut cached_path = screen.clone();
        let mut direct_path = screen.clone();
        direct_path.clear_rewrap_line_cache();
        cached_path.rewrap_line_cache_hits = 0;

        let cached_cursor = cached_path.resize(test_size(8, 3, 96), cursor, 4, false);
        let direct_cursor = direct_path.resize(test_size(8, 3, 96), cursor, 4, false);

        let cached_lines: Vec<_> = cached_path
            .lines
            .iter()
            .map(|line| {
                (
                    line.as_str().to_string(),
                    line.current_seqno(),
                    line.last_cell_was_wrapped(),
                )
            })
            .collect();
        let direct_lines: Vec<_> = direct_path
            .lines
            .iter()
            .map(|line| {
                (
                    line.as_str().to_string(),
                    line.current_seqno(),
                    line.last_cell_was_wrapped(),
                )
            })
            .collect();

        assert_eq!(cached_cursor, direct_cursor);
        assert_eq!(cached_lines, direct_lines);
        assert!(
            cached_path.rewrap_line_cache_hits > 0,
            "unchanged logical lines should reuse cached wrap results"
        );
    }

    #[test]
    fn rewrap_shared_lines_materializes_same_as_owned_lines_across_resize() {
        let attrs = CellAttributes::blank();
        let mut seed = test_screen(5, 6, 96);
        seed.lines = Rows::Legacy(VecDeque::from(vec![Line::from_text(
            "abcdef", &attrs, 0, None,
        )]));

        let mut direct_path = seed.clone();
        let mut shared_path = seed.clone();
        let target_cols = 3;
        let resize_seqno = 7;

        let key = WrapLineCacheKey::new(
            &shared_path.lines[0],
            target_cols,
            shared_path.dpi,
            shared_path.resize_wrap_policy,
        );
        let mut width_prefix_scratch = LineWrapWidthPrefixScratch::default();
        let (wrapped_lines, scorecard) = Screen::wrap_single_logical_line_for_resize(
            shared_path.lines[0].clone(),
            target_cols,
            resize_seqno,
            shared_path.resize_wrap_policy,
            &mut width_prefix_scratch,
        );
        shared_path.insert_rewrap_line_cache(
            key,
            CachedWrappedLine {
                lines: Arc::from(wrapped_lines),
                scorecard,
            },
        );
        shared_path.rewrap_line_cache_hits = 0;

        let cursor = test_cursor(0, 0, 1);
        let direct_cursor =
            direct_path.resize(test_size(5, target_cols, 96), cursor, resize_seqno, false);
        let shared_cursor =
            shared_path.resize(test_size(5, target_cols, 96), cursor, resize_seqno, false);

        let materialized_snapshot = |screen: &Screen| {
            screen
                .lines
                .iter()
                .map(|line| {
                    (
                        line.as_str().to_string(),
                        line.last_cell_was_wrapped(),
                        line.current_seqno(),
                    )
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(shared_cursor, direct_cursor);
        assert!(
            shared_path.rewrap_line_cache_hits > 0,
            "shared path must exercise RewrapScratch::SharedLines"
        );
        assert_eq!(
            materialized_snapshot(&shared_path),
            materialized_snapshot(&direct_path),
            "SharedLines(Arc) and Lines materialization must be byte-identical"
        );
    }

    #[test]
    fn resize_reflow_reuses_scratch_buffers() {
        let mut screen = test_screen(4, 6, 96);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdefghijkl", &attrs, 0),
            Line::from_text("mnop", &attrs, 0, None),
            Line::from_text_with_wrapped_last_col("qrstuv", &attrs, 0),
            Line::from_text("wxyz", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(2, 3, 1);
        let cursor = screen.resize(test_size(4, 4, 96), cursor, 1, false);
        let first_slots_capacity = screen.rewrap_scratch_slots.capacity();
        let first_prefix_capacity = screen.rewrap_row_prefix_scratch.capacity();
        let first_width_prefix_capacity = screen.rewrap_width_prefix_scratch.capacity();
        let used_slots = screen.rewrap_row_prefix_scratch.len().saturating_sub(1);
        assert!(
            screen.rewrap_scratch_slots[..used_slots]
                .iter()
                .all(Option::is_none),
            "scratch slots should be emptied after materializing wrapped lines"
        );

        let _ = screen.resize(test_size(4, 5, 96), cursor, 2, false);
        assert!(
            screen.rewrap_scratch_slots.capacity() >= first_slots_capacity,
            "rewrap slot buffer should be reused across resize cycles"
        );
        assert!(
            screen.rewrap_row_prefix_scratch.capacity() >= first_prefix_capacity,
            "row-prefix scratch buffer should be reused across resize cycles"
        );
        assert!(
            screen.rewrap_width_prefix_scratch.capacity() >= first_width_prefix_capacity,
            "width-prefix scratch buffer should be reused across resize cycles"
        );
    }

    #[test]
    fn resize_reflow_scratch_move_matches_cached_wrap_output() {
        let attrs = CellAttributes::blank();
        let seed_lines = VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdefghijkl", &attrs, 0),
            Line::from_text("mnop", &attrs, 0, None),
            Line::from_text_with_wrapped_last_col("qrstuv", &attrs, 0),
            Line::from_text("wxyz", &attrs, 0, None),
            Line::new(0),
        ]);
        let cursor = test_cursor(2, 3, 1);

        let mut cached = test_screen(4, 6, 96);
        cached.lines = Rows::Legacy(seed_lines);
        let cursor = cached.resize(test_size(4, 4, 96), cursor, 1, false);
        let cursor = cached.resize(test_size(4, 6, 96), cursor, 2, false);

        let mut direct = test_screen(cached.physical_rows, cached.physical_cols, cached.dpi);
        direct.lines = cached.lines.clone();
        direct.rewrap_cache = None;

        let cached_cursor = cached.resize(test_size(4, 4, 96), cursor, 3, false);
        let direct_cursor = direct.resize(test_size(4, 4, 96), cursor, 3, false);

        let cached_lines: Vec<_> = cached
            .lines
            .iter()
            .map(|line| {
                (
                    line.as_str().to_string(),
                    line.current_seqno(),
                    line.last_cell_was_wrapped(),
                )
            })
            .collect();
        let direct_lines: Vec<_> = direct
            .lines
            .iter()
            .map(|line| {
                (
                    line.as_str().to_string(),
                    line.current_seqno(),
                    line.last_cell_was_wrapped(),
                )
            })
            .collect();

        assert_eq!(cached_cursor, direct_cursor);
        assert_eq!(cached_lines, direct_lines);
    }

    #[test]
    fn prepared_reflow_reserves_all_wrapped_rows_before_cached_materialization() {
        let mut screen = test_screen(4, 8, 96);
        screen.lines = Rows::Legacy(VecDeque::with_capacity(64));
        for _ in 0..48 {
            screen
                .lines
                .push_back(Line::from_text("abcde", &CellAttributes::blank(), 1, None));
        }
        let cursor = test_cursor(0, 3, 1);
        let size = test_size(4, 4, 96);
        let old_capacity = screen.lines.capacity();
        let mut prepared = screen.capture_reflow_preparation(size, cursor).unwrap();
        assert!(prepared.prepare(|| false));
        let mut expected = screen.clone();
        let expected_cursor = expected.resize(size, cursor, 2, false);
        let target_rows = expected.lines.len();
        assert_eq!(
            target_rows, 96,
            "each five-column hard line wraps into two rows"
        );
        assert!(target_rows > old_capacity && target_rows - old_capacity < old_capacity);
        REFLOW_CACHED_RESERVED_CAPACITY.with(|capacity| capacity.set(0));
        let actual_cursor =
            screen.resize_with_prepared_reflow(size, cursor, 2, false, Some(&mut prepared));
        let reserved = REFLOW_CACHED_RESERVED_CAPACITY.with(|capacity| capacity.get());
        assert!(prepared.was_applied());
        assert!(
            reserved >= target_rows,
            "reserve must precede every wrapped-row push"
        );
        assert_eq!(
            screen.lines.capacity(),
            reserved,
            "materialization must not grow the deque"
        );
        assert_eq!(actual_cursor, expected_cursor);
        assert_eq!(screen.lines, expected.lines);
    }

    #[test]
    fn resize_reserves_configured_capacity_relative_to_live_length() {
        let mut screen = test_screen(4, 8, 96);
        screen.lines = Rows::Legacy(VecDeque::with_capacity(24));
        for _ in 0..4 {
            screen
                .lines
                .push_back(Line::from_text("text", &CellAttributes::blank(), 1, None));
        }
        let requested = 5 + screen.hot_scrollback_size();
        assert!(requested > screen.lines.capacity());
        assert!(
            screen.lines.len() + requested - screen.lines.capacity() <= screen.lines.capacity()
        );
        screen.resize(test_size(5, 8, 96), test_cursor(0, 3, 1), 2, false);
        assert!(screen.lines.capacity() >= requested);
        assert_eq!(screen.lines.len(), 5);
        for line in screen.lines.iter().take(4) {
            assert_eq!(line.as_str(), "text");
        }
    }

    #[test]
    fn rebuild_logical_lines_with_signature_and_ranges_matches_standalone_scans() {
        let attrs = CellAttributes::blank();
        let mut screen = test_screen(4, 6, 96);
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdef", &attrs, 0),
            Line::from_text("ghij", &attrs, 0, None),
            Line::from_text("kl", &attrs, 0, None),
        ]));

        let expected_signature = screen.compute_layout_signature();
        let expected_ranges = Screen::logical_line_physical_ranges(screen.lines.reflow_source());
        let (logical_lines, fused_signature, fused_ranges) =
            screen.rebuild_logical_lines_from_physical_with_signature_and_ranges(2);

        assert_eq!(fused_signature, expected_signature);
        assert_eq!(fused_ranges, expected_ranges);
        assert_eq!(logical_lines.len(), 2);
        let LogicalLineForResize::PhysicalRange { logical, .. } = &logical_lines[0] else {
            panic!("first-use range must defer its token construction");
        };
        assert!(logical.get().is_none());
        assert_eq!(
            logical_lines[0].line(screen.lines.reflow_source()).as_str(),
            "abcdefghij"
        );
        assert!(logical.get().is_some());
        assert!(matches!(
            logical_lines[1],
            LogicalLineForResize::PhysicalLine(2)
        ));
    }

    #[test]
    fn resize_reflow_moves_unwrapped_physical_lines_without_clone() {
        let attrs = CellAttributes::blank();
        let mut screen = test_screen(4, 6, 96);
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("aa", &attrs, 0, None),
            Line::from_text("abcdef", &attrs, 0, None),
            Line::from_text("zz", &attrs, 0, None),
            Line::new(0),
        ]));

        let logical_lines = screen.rebuild_logical_lines_from_physical(2);
        assert!(matches!(
            logical_lines[0],
            LogicalLineForResize::PhysicalLine(0)
        ));
        assert!(matches!(
            logical_lines[1],
            LogicalLineForResize::PhysicalLine(1)
        ));
        assert!(matches!(
            logical_lines[2],
            LogicalLineForResize::PhysicalLine(2)
        ));

        screen.wrap_logical_lines_for_resize(&logical_lines, 4, 2, None, &|| false);
        assert!(matches!(
            screen.rewrap_scratch_slots[0],
            Some(RewrapScratch::PhysicalLine(0))
        ));
        assert!(matches!(
            screen.rewrap_scratch_slots[1],
            Some(RewrapScratch::Lines(_))
        ));
        assert!(matches!(
            screen.rewrap_scratch_slots[2],
            Some(RewrapScratch::PhysicalLine(2))
        ));

        screen.resize(test_size(4, 4, 96), test_cursor(0, 0, 1), 2, false);

        let moved_aa = screen
            .lines
            .iter()
            .find(|line| line.as_str() == "aa")
            .expect("aa line should survive resize");
        let moved_zz = screen
            .lines
            .iter()
            .find(|line| line.as_str() == "zz")
            .expect("zz line should survive resize");

        assert_eq!(moved_aa.current_seqno(), 2);
        assert_eq!(moved_zz.current_seqno(), 2);
    }

    #[test]
    fn viewport_reflow_plan_prioritizes_viewport_then_near_then_cold() {
        let mut screen = test_screen(4, 4, 96);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("l0", &attrs, 0, None),
            Line::from_text("l1", &attrs, 0, None),
            Line::from_text_with_wrapped_last_col("l2a", &attrs, 0),
            Line::from_text("l2b", &attrs, 0, None),
            Line::from_text("l3", &attrs, 0, None),
            Line::from_text("l4", &attrs, 0, None),
            Line::from_text_with_wrapped_last_col("l5a", &attrs, 0),
            Line::from_text("l5b", &attrs, 0, None),
            Line::from_text("l6", &attrs, 0, None),
            Line::from_text("l7", &attrs, 0, None),
            Line::from_text("l8", &attrs, 0, None),
            Line::from_text("l9", &attrs, 0, None),
        ]));

        let logical_count =
            Screen::logical_line_physical_ranges(screen.lines.reflow_source()).len();
        assert_eq!(logical_count, 10);

        let plan = screen.build_viewport_reflow_plan_for_current_snapshot(logical_count);
        assert!(plan.covers_each_logical_line_once(logical_count));
        assert_eq!(plan.batches.len(), 3);
        assert_eq!(plan.batches[0].priority, ReflowBatchPriority::Viewport);
        assert_eq!(plan.batches[0].logical_range, 6..10);
        assert_eq!(plan.batches[1].priority, ReflowBatchPriority::NearViewport);
        assert_eq!(plan.batches[1].logical_range, 3..6);
        assert_eq!(
            plan.batches[2].priority,
            ReflowBatchPriority::ColdScrollback
        );
        assert_eq!(plan.batches[2].logical_range, 0..3);
    }

    #[test]
    fn viewport_first_reflow_records_ready_before_cold_scrollback_completion() {
        let mut screen = test_screen(3, 8, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(
            (0..12)
                .map(|idx| Line::from_text(&format!("line{idx:02}xx"), &attrs, 0, None))
                .collect::<Vec<_>>(),
        ));
        let logical_count =
            Screen::logical_line_physical_ranges(screen.lines.reflow_source()).len();
        let plan = screen.build_viewport_reflow_plan_for_current_snapshot(logical_count);
        assert!(
            plan.batches
                .iter()
                .any(|batch| batch.priority == ReflowBatchPriority::ColdScrollback),
            "fixture must include cold scrollback work"
        );

        let started = Instant::now();
        let cursor = screen.resize(test_size(3, 4, 96), test_cursor(0, 2, 1), 2, false);
        let total_us = duration_micros_u64(started.elapsed());

        assert_eq!(cursor.seqno, 2);
        assert_eq!(screen.cold_scrollback_worker.active_intent(), None);
        assert!(
            screen.cold_scrollback_worker.completed_lines_total() > 0,
            "cold scrollback should still converge before resize returns"
        );
        assert!(
            screen.last_viewport_first_reflow_us() <= total_us,
            "viewport-first ready marker must precede final cold-scrollback convergence"
        );
    }

    #[test]
    fn duration_micros_u64_is_exact_for_small_and_saturates_at_max() {
        use std::time::Duration;

        // Exact for representable durations (no rounding, no panic).
        assert_eq!(duration_micros_u64(Duration::ZERO), 0);
        assert_eq!(duration_micros_u64(Duration::from_micros(1)), 1);
        assert_eq!(duration_micros_u64(Duration::from_micros(1234)), 1234);
        assert_eq!(duration_micros_u64(Duration::from_millis(5)), 5_000);
        assert_eq!(duration_micros_u64(Duration::from_secs(2)), 2_000_000);

        // Exact right up to the u64 ceiling (as_micros() == u64::MAX still fits).
        assert_eq!(
            duration_micros_u64(Duration::from_micros(u64::MAX)),
            u64::MAX
        );

        // Saturates (rather than panicking or wrapping) once micros exceed u64.
        let just_over = Duration::from_micros(u64::MAX) + Duration::from_micros(1);
        assert_eq!(duration_micros_u64(just_over), u64::MAX);
        assert_eq!(duration_micros_u64(Duration::MAX), u64::MAX);
    }

    #[test]
    fn viewport_reflow_metric_does_not_reuse_a_prior_resize_sample() {
        for size in [
            test_size(4, 8, 96),
            test_size(5, 8, 96),
            test_size(4, 8, 120),
            test_size(4, 12, 96),
        ] {
            let mut screen = test_screen(4, 8, 96);
            screen.last_viewport_first_reflow_us = u64::MAX;
            screen.resize(size, test_cursor(0, 3, 1), 2, false);
            assert_eq!(screen.last_viewport_first_reflow_us(), 0);
        }

        let mut screen = test_screen(4, 8, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(
            (0..4)
                .map(|_| Line::from_text("abcdefgh", &attrs, 0, None))
                .collect::<Vec<_>>(),
        ));
        let _ = screen.logical_wraps_for_resize(4, 2, true, &|| false);
        let (_, _, _, wrap_cache_hit, _) = screen
            .logical_wraps_for_resize(4, 2, true, &|| false)
            .unwrap();
        assert!(wrap_cache_hit, "exercise an actual cached wrap");
        screen.last_viewport_first_reflow_us = u64::MAX;
        screen.resize(test_size(4, 4, 96), test_cursor(0, 3, 1), 2, false);
        assert_eq!(screen.last_viewport_first_reflow_us(), 0);
    }

    #[test]
    fn viewport_first_reflow_records_last_viewport_first_reflow_us() {
        let mut screen = test_screen(3, 8, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(
            (0..12)
                .map(|idx| Line::from_text(&format!("line{idx:02}xx"), &attrs, 0, None))
                .collect::<Vec<_>>(),
        ));

        // Sentinel the field with a value the real recording — bounded by the
        // resize wall-clock window — can never legitimately produce, so the
        // post-resize check proves the reflow path overwrote it rather than
        // leaving it stale. (An untouched field would still read u64::MAX.)
        screen.last_viewport_first_reflow_us = u64::MAX;

        let started = Instant::now();
        let _cursor = screen.resize(test_size(3, 4, 96), test_cursor(0, 2, 1), 2, false);
        let total_us = duration_micros_u64(started.elapsed());

        let recorded = screen.last_viewport_first_reflow_us();
        assert_ne!(
            recorded,
            u64::MAX,
            "viewport reflow must record (overwrite) last_viewport_first_reflow_us"
        );
        assert!(
            recorded <= total_us,
            "recorded reflow micros ({recorded}) must be bounded by the resize window ({total_us})",
            recorded = recorded,
            total_us = total_us,
        );
    }

    #[test]
    fn viewport_first_reflow_is_isomorphic_to_full_scan() {
        let mut screen = test_screen(3, 8, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("cold0000", &attrs, 0, None),
            Line::from_text("cold1111", &attrs, 0, None),
            Line::from_text("near2222", &attrs, 0, None),
            Line::from_text("near3333", &attrs, 0, None),
            Line::from_text("view4444", &attrs, 0, None),
            Line::from_text("view5555", &attrs, 0, None),
            Line::from_text("view6666", &attrs, 0, None),
        ]));

        let logical_lines = screen.rebuild_logical_lines_from_physical(2);
        let logical_count = logical_lines.len();
        let viewport_plan = screen.build_viewport_reflow_plan_for_current_snapshot(logical_count);
        assert!(viewport_plan
            .batches
            .iter()
            .any(|batch| batch.priority == ReflowBatchPriority::Viewport));
        assert!(viewport_plan
            .batches
            .iter()
            .any(|batch| batch.priority == ReflowBatchPriority::ColdScrollback));

        let full_scan_plan = ViewportReflowPlan::full_scan(logical_count);
        let mut viewport_screen = screen.clone();
        let mut full_scan_screen = screen.clone();
        viewport_screen.wrap_logical_lines_for_resize(
            &logical_lines,
            4,
            2,
            Some(&viewport_plan),
            &|| false,
        );
        full_scan_screen.wrap_logical_lines_for_resize(
            &logical_lines,
            4,
            2,
            Some(&full_scan_plan),
            &|| false,
        );

        let wrapped_snapshot = |screen: &Screen| {
            screen
                .rewrap_scratch_slots
                .iter()
                .take(logical_count)
                .map(|slot| {
                    slot.as_ref()
                        .expect("missing rewrap scratch slot")
                        .shared_chunk(screen.lines.reflow_source())
                        .iter()
                        .map(|line| {
                            (
                                line.as_str().to_string(),
                                line.last_cell_was_wrapped(),
                                line.current_seqno(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            wrapped_snapshot(&viewport_screen),
            wrapped_snapshot(&full_scan_screen),
            "viewport-first reflow must preserve full-scan wrap points, order, and seqno"
        );
    }

    #[test]
    fn viewport_reflow_plan_is_deterministic_for_identical_snapshot() {
        let mut screen = test_screen(3, 5, 96);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("aa", &attrs, 0, None),
            Line::from_text_with_wrapped_last_col("bbbb", &attrs, 0),
            Line::from_text("cccc", &attrs, 0, None),
            Line::from_text("dd", &attrs, 0, None),
            Line::from_text("ee", &attrs, 0, None),
            Line::from_text("ff", &attrs, 0, None),
        ]));

        let logical_count =
            Screen::logical_line_physical_ranges(screen.lines.reflow_source()).len();
        let first = screen.build_viewport_reflow_plan_for_current_snapshot(logical_count);
        let second = screen.build_viewport_reflow_plan_for_current_snapshot(logical_count);

        assert_eq!(first, second);
        assert!(first.covers_each_logical_line_once(logical_count));
    }

    #[test]
    fn viewport_reflow_plan_handles_empty_buffer() {
        let plan = Screen::build_viewport_reflow_plan_from_ranges(&[], 0..0, 0);
        assert!(plan.batches.is_empty());
        assert!(plan.covers_each_logical_line_once(0));
    }

    #[test]
    fn viewport_reflow_plan_handles_huge_buffer_with_bounded_batches() {
        let logical_count = 4096usize;
        let logical_ranges: Vec<Range<usize>> =
            (0..logical_count).map(|idx| idx..idx + 1).collect();
        let visible_range = (logical_count - 32)..logical_count;
        let plan = Screen::build_viewport_reflow_plan_from_ranges(
            &logical_ranges,
            visible_range,
            logical_count,
        );

        assert!(plan.covers_each_logical_line_once(logical_count));
        assert!(plan
            .batches
            .iter()
            .all(|batch| batch.logical_range.len() <= MAX_REFLOW_BATCH_LOGICAL_LINES));
        assert_eq!(
            plan.batches
                .first()
                .expect("non-empty plan for non-empty logical ranges")
                .priority,
            ReflowBatchPriority::Viewport
        );
    }

    #[test]
    fn cold_scrollback_worker_cancels_stale_intent() {
        let mut worker = ColdScrollbackReflowWorker::default();
        worker.begin_intent(1, 42);
        assert_eq!(worker.active_intent(), Some(1));
        assert_eq!(worker.backlog_depth(), 42);
        assert_eq!(worker.cancellation_count(), 0);

        worker.begin_intent(2, 8);
        assert_eq!(worker.active_intent(), Some(2));
        assert_eq!(worker.backlog_depth(), 8);
        assert_eq!(worker.cancellation_count(), 1);
    }

    #[test]
    fn cold_scrollback_worker_tracks_completion_and_throughput() {
        let mut worker = ColdScrollbackReflowWorker::default();
        worker.begin_intent(7, 10);
        worker.complete_cold_batch(7, 4);
        worker.complete_cold_batch(7, 6);
        worker.finish_intent(7, std::time::Duration::from_millis(20), 10);

        assert_eq!(worker.backlog_depth(), 0);
        assert_eq!(worker.active_intent(), None);
        assert_eq!(worker.completed_batches_total(), 2);
        assert_eq!(worker.completed_lines_total(), 10);
        assert_eq!(worker.cancellation_count(), 0);
        assert!(
            worker.completion_throughput_lines_per_sec() >= 500,
            "expected throughput to be non-trivially positive"
        );
    }

    #[test]
    fn cold_scrollback_worker_caps_backlog_depth() {
        let mut worker = ColdScrollbackReflowWorker::default();
        worker.begin_intent(11, COLD_SCROLLBACK_BACKLOG_DEPTH_CAP.saturating_mul(2));
        assert_eq!(worker.backlog_depth(), COLD_SCROLLBACK_BACKLOG_DEPTH_CAP);
        assert_eq!(
            worker.peak_backlog_depth(),
            COLD_SCROLLBACK_BACKLOG_DEPTH_CAP
        );
    }

    #[test]
    fn last_good_frame_tracks_resize_begin_and_commit_lineage() {
        let mut screen = test_screen(3, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("efgh", &attrs, 0, None),
            Line::from_text("ijkl", &attrs, 0, None),
        ]));

        let cursor = test_cursor(1, 2, 7);
        let _ = screen.resize(test_size(3, 3, 96), cursor, 8, false);

        assert_eq!(screen.last_good_frame_lifecycle.capture_count, 2);
        assert!(
            screen.last_good_frame_lifecycle.current_retained_bytes > 0,
            "resize commit should retain a non-empty frame snapshot"
        );
        let frame = screen
            .last_good_frame
            .as_ref()
            .expect("resize commit should preserve last-good-frame");
        assert_eq!(frame.cols, 3);
        assert_eq!(frame.rows, 3);
        assert_eq!(frame.captured_seqno, 8);
        assert_eq!(
            frame.lineage_id,
            screen.last_good_frame_lifecycle.last_lineage_id
        );
        assert!(
            frame.estimated_bytes <= screen.last_good_frame_lifecycle.last_budget_bytes,
            "retained frame must fit within configured byte budget"
        );
    }

    #[test]
    fn last_good_frame_invalidates_on_content_mutation() {
        let mut screen = test_screen(2, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("wxyz", &attrs, 0, None),
        ]));

        let cursor = test_cursor(0, 1, 1);
        let _ = screen.resize(test_size(2, 3, 96), cursor, 2, false);
        assert!(
            screen.last_good_frame.is_some(),
            "resize should capture a retained frame before mutation"
        );
        let prior_invalidations = screen.last_good_frame_lifecycle.invalidation_count;

        screen.set_cell(0, 0, &Cell::new('Z', attrs.clone()), 3);

        assert!(screen.last_good_frame.is_none());
        assert_eq!(
            screen.last_good_frame_lifecycle.invalidation_count,
            prior_invalidations + 1
        );
        assert_eq!(screen.last_good_frame_lifecycle.current_retained_bytes, 0);
    }

    #[test]
    fn last_good_frame_drops_snapshot_when_budget_exceeded() {
        let mut screen = test_screen(1, 2, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![Line::from_text(
            "this line is intentionally oversized relative to viewport budget",
            &attrs,
            0,
            None,
        )]));

        let estimated = Screen::estimate_frame_bytes(&screen.visible_frame_snapshot());
        let budget = screen.retained_frame_byte_budget();
        assert!(estimated > budget);

        screen.retain_last_good_frame(4, LastGoodFrameTransition::ResizeBegin);

        assert!(screen.last_good_frame.is_none());
        assert_eq!(screen.last_good_frame_lifecycle.drop_over_budget_count, 1);
        assert_eq!(screen.last_good_frame_lifecycle.current_retained_bytes, 0);
    }

    #[test]
    fn last_good_frame_rolls_back_after_forced_resize_commit_failure() {
        let mut screen = test_screen(3, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("efgh", &attrs, 0, None),
            Line::from_text("ijkl", &attrs, 0, None),
        ]));

        let cursor = test_cursor(1, 1, 10);
        let before_lines: Vec<String> = screen
            .visible_lines()
            .into_iter()
            .map(|line| line.as_str().to_string())
            .collect();
        let before_dims = (screen.physical_cols, screen.physical_rows, screen.dpi);

        screen.force_resize_commit_rollback(LastGoodFrameRollbackCause::ForcedFailureInjection);
        let returned_cursor = screen.resize(test_size(4, 3, 144), cursor, 11, false);

        assert_eq!(returned_cursor, cursor);
        assert_eq!(
            (screen.physical_cols, screen.physical_rows, screen.dpi),
            before_dims
        );
        let after_lines: Vec<String> = screen
            .visible_lines()
            .into_iter()
            .map(|line| line.as_str().to_string())
            .collect();
        assert_eq!(after_lines, before_lines);
        assert_eq!(screen.last_good_frame_lifecycle.rollback_count, 1);
        assert_eq!(
            screen
                .last_good_frame_lifecycle
                .rollback_missing_snapshot_count,
            0
        );
    }

    #[test]
    fn forced_rollback_retry_matches_direct_resize_semantics() {
        let attrs = CellAttributes::blank();
        let seed_lines = VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("efgh", &attrs, 0, None),
            Line::from_text("ijkl", &attrs, 0, None),
        ]);
        let cursor = test_cursor(1, 1, 10);
        let target = test_size(4, 3, 144);

        let mut direct = test_screen(3, 4, 96);
        direct.lines = Rows::Legacy(seed_lines.clone());
        let direct_cursor = direct.resize(target, cursor, 11, false);

        let mut fallback_then_retry = test_screen(3, 4, 96);
        fallback_then_retry.lines = Rows::Legacy(seed_lines);
        fallback_then_retry
            .force_resize_commit_rollback(LastGoodFrameRollbackCause::ForcedFailureInjection);
        let fallback_cursor = fallback_then_retry.resize(target, cursor, 11, false);
        assert_eq!(
            fallback_cursor, cursor,
            "forced rollback path should preserve pre-resize cursor on rejected commit"
        );
        let retry_cursor = fallback_then_retry.resize(target, cursor, 12, false);

        let direct_lines: Vec<String> = direct
            .visible_lines()
            .into_iter()
            .map(|line| line.as_str().to_string())
            .collect();
        let retry_lines: Vec<String> = fallback_then_retry
            .visible_lines()
            .into_iter()
            .map(|line| line.as_str().to_string())
            .collect();

        assert_eq!(retry_cursor.x, direct_cursor.x);
        assert_eq!(retry_cursor.y, direct_cursor.y);
        assert_eq!(retry_cursor.shape, direct_cursor.shape);
        assert_eq!(retry_cursor.visibility, direct_cursor.visibility);
        assert_eq!(
            (
                fallback_then_retry.physical_cols,
                fallback_then_retry.physical_rows,
                fallback_then_retry.dpi
            ),
            (direct.physical_cols, direct.physical_rows, direct.dpi),
            "final geometry should converge after fallback retry"
        );
        assert_eq!(
            retry_lines, direct_lines,
            "final visible frame should match direct resize after fallback retry"
        );
        assert_eq!(
            fallback_then_retry.last_good_frame_lifecycle.rollback_count,
            1
        );
        assert_eq!(
            fallback_then_retry
                .last_good_frame_lifecycle
                .rollback_missing_snapshot_count,
            0
        );
    }

    #[test]
    fn last_good_frame_rollback_tracks_missing_snapshot_failures() {
        let mut screen = test_screen(2, 2, 96);
        assert!(!screen
            .rollback_to_last_good_frame(2, LastGoodFrameRollbackCause::ResizeCommitValidation));
        assert_eq!(screen.last_good_frame_lifecycle.rollback_count, 0);
        assert_eq!(
            screen
                .last_good_frame_lifecycle
                .rollback_missing_snapshot_count,
            1
        );
    }

    #[test]
    fn cursor_consistency_telemetry_records_passes_on_rewrap() {
        let mut screen = test_screen(4, 6, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdef", &attrs, 0),
            Line::from_text("ghij", &attrs, 0, None),
            Line::from_text("klmn", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(2, 2, 1);
        let _ = screen.resize(test_size(4, 4, 96), cursor, 1, false);

        assert!(
            screen.cursor_consistency_telemetry.total_checks() >= 1,
            "resize rewrap should emit at least one consistency telemetry check"
        );
        assert_eq!(
            screen.cursor_consistency_telemetry.checks_failed, 0,
            "expected no consistency failures for this deterministic rewrap path"
        );
    }

    #[test]
    fn cursor_consistency_telemetry_records_failures_for_invalid_cursor() {
        let mut screen = test_screen(2, 2, 96);

        screen.record_cursor_consistency_telemetry(9, 0, 99);

        assert_eq!(screen.cursor_consistency_telemetry.checks_passed, 0);
        assert_eq!(screen.cursor_consistency_telemetry.checks_failed, 1);
        assert_eq!(screen.cursor_consistency_telemetry.total_checks(), 1);
    }

    // =========================================================================
    // Core Screen::resize() behavior
    // =========================================================================

    #[test]
    fn clear_and_policy_trim_keep_packed_history_and_edited_viewport_rows() {
        let mut legacy = test_screen_with_history(GridEngine::Legacy);
        let mut page = test_screen_with_history(GridEngine::Page);
        for screen in [&mut legacy, &mut page] {
            let visible = screen.phys_row(0);
            screen.lines[visible] = Line::from_text(
                "edited beyond the page width",
                &CellAttributes::blank(),
                21,
                None,
            );
            screen.scrollback_policy.size = 2;
            assert_eq!(screen.trim_scrollback_to_policy(22), 6);
            assert_eq!(screen.trim_scrollback_to_policy(22), 0);
        }
        let first = page.phys_to_stable_row_index(0);
        assert_eq!(page.grid_engine(), GridEngine::Page);
        assert_eq!(page.cached_page_views(), 1);
        assert_eq!(page.stable_row_index_offset, legacy.stable_row_index_offset);
        for screen in [&mut legacy, &mut page] {
            screen.erase_scrollback().unwrap();
            screen.erase_scrollback().unwrap();
        }
        assert_eq!(page.grid_engine(), GridEngine::Page);
        assert_eq!(page.cached_page_views(), 1);
        assert_eq!(page.phys_to_stable_row_index(0), first + 2);
        assert_eq!(page.lines.len(), page.physical_rows);
        assert_eq!(page.lines, legacy.lines);
        assert_eq!(page.lines[0].as_str(), "edited beyond the page width");
        for screen in [&mut legacy, &mut page] {
            screen.scroll_up(&(0..4), 1, 23, CellAttributes::blank(), bidi_mode());
        }
        assert_eq!(page.grid_engine(), GridEngine::Page);
        assert_eq!(page.lines, legacy.lines);
        let list = page.lines.page().unwrap().list();
        assert_eq!(list.first_stable(), page.phys_to_stable_row_index(0));
        list.check_invariants().unwrap();
    }

    #[test]
    fn page_same_width_resize_preserves_history_cursor_selection_and_edited_views() {
        for is_conpty in [false, true] {
            let mut legacy = test_screen_with_history(GridEngine::Legacy);
            let mut page = test_screen_with_history(GridEngine::Page);
            let mut attrs = CellAttributes::blank();
            attrs.set_hyperlink(Some(Arc::new(frankenterm_cell::Hyperlink::new(
                "https://example.com/resize",
            ))));
            for screen in [&mut legacy, &mut page] {
                // This edited history row deliberately exceeds the page width:
                // preserving its authoritative view is part of resize parity.
                screen.lines[0] =
                    Line::from_text("history edited beyond the page width", &attrs, 21, None);
                let visible = screen.phys_row(0);
                screen.lines[visible] =
                    Line::from_text("A界e\u{301}👩\u{200d}💻", &attrs, 21, None);
                screen.lines[visible].set_bidi_info(true, ParagraphDirectionHint::RightToLeft, 21);
                let tail = screen.lines.len() - 1;
                screen.lines[tail] = Line::from_text("  ", &attrs, 21, None);
            }
            let first = page.phys_to_stable_row_index(0);
            let live = page.phys_to_stable_row_index(page.phys_row(0));
            let points = [
                anchor_point(0, first),
                anchor_point(0, first),
                anchor_point(4, live),
            ];
            let legacy_anchor = legacy.capture_selection_anchor(21, points).unwrap();
            let page_anchor = page.capture_selection_anchor(21, points).unwrap();
            let before_resize = page.capture_coordinate_witness();
            let stable_offset = page.stable_row_index_offset;
            let mut cursor = test_cursor(6, 0, 21);

            // .iter(), not .into_iter(): this crate is edition 2018, where an
            // array's .into_iter() yields references.
            for (step, &(height, dpi)) in [(2, 96), (7, 96), (7, 144), (1, 144), (6, 96), (6, 96)]
                .iter()
                .enumerate()
            {
                let seqno = 22 + step;
                let size = test_size(height, 8, dpi);
                let expected_cursor = legacy.resize(size, cursor, seqno, is_conpty);
                cursor = page.resize(size, cursor, seqno, is_conpty);
                assert_eq!(cursor, expected_cursor, "ConPTY={is_conpty}, step={step}");
                assert_eq!(page.grid_engine(), GridEngine::Page);
                assert_eq!(page.stable_row_index_offset, stable_offset);
                assert_eq!(page.stable_row_index_offset, legacy.stable_row_index_offset);
                assert!(!page.matches_coordinate_witness(&before_resize));
                if step == 0 {
                    assert!(
                        page.cached_page_views() < page.lines.len(),
                        "resize materialized history"
                    );
                }
                assert_eq!(page.lines, legacy.lines, "ConPTY={is_conpty}, step={step}");
                assert_eq!(
                    page.resolve_selection_anchor(&page_anchor, seqno),
                    legacy.resolve_selection_anchor(&legacy_anchor, seqno),
                );
                assert_eq!(
                    page.resolve_selection_anchor(&page_anchor, seqno),
                    Some(points)
                );
                let rows = page.lines.page().unwrap();
                assert!(
                    rows.is_edited(0),
                    "resize must not discard an unrepresentable edit"
                );
                assert_eq!(rows.list().first_stable(), first);
                assert_eq!(rows.list().viewport_rows(), height);
                assert_eq!(rows.list().hot_cap(), height + 8);
                rows.list().check_invariants().unwrap();
            }

            // Parsing/scrolling after resize still uses pages and the revised
            // retention cap, including ConPTY's extra rows below the cursor.
            for screen in [&mut legacy, &mut page] {
                screen.set_cell(0, cursor.y, &Cell::new('Z', CellAttributes::blank()), 30);
                screen.scroll_up(&(0..6), 1, 31, CellAttributes::blank(), bidi_mode());
            }
            assert_eq!(page.grid_engine(), GridEngine::Page);
            assert_eq!(page.lines, legacy.lines);
            assert_eq!(page.stable_row_index_offset, legacy.stable_row_index_offset);
            page.lines
                .page()
                .unwrap()
                .list()
                .check_invariants()
                .unwrap();
        }
    }

    #[test]
    fn page_height_and_dpi_resize_materializes_only_the_visible_frame() {
        let mut screen = test_screen_with_config(
            4,
            80,
            96,
            TestTermConfig {
                scrollback: 1_000,
                grid_engine: Some(GridEngine::Page),
                ..TestTermConfig::default()
            },
        );
        for seqno in 1..=800 {
            screen.scroll_up(&(0..4), 1, seqno, CellAttributes::blank(), bidi_mode());
        }
        screen.touch_all_rows(800);
        assert_eq!(screen.cached_page_views(), 0);
        let retained = screen.lines.len();
        let cursor = screen.resize(test_size(8, 80, 144), test_cursor(0, 3, 800), 801, false);
        assert_eq!(screen.grid_engine(), GridEngine::Page);
        assert_eq!(screen.lines.len(), retained);
        assert_eq!(cursor.y, 7);
        assert!(
            screen.cached_page_views() <= 8,
            "history acquired compatibility views"
        );
        screen.set_cell(0, cursor.y, &Cell::new('x', CellAttributes::blank()), 802);
        screen.scroll_up(&(0..8), 1, 803, CellAttributes::blank(), bidi_mode());
        assert_eq!(screen.grid_engine(), GridEngine::Page);
        screen
            .lines
            .page()
            .unwrap()
            .list()
            .check_invariants()
            .unwrap();
    }

    #[test]
    fn resize_changes_physical_dimensions() {
        let mut screen = test_screen(3, 4, 96);
        assert_eq!(screen.physical_rows, 3);
        assert_eq!(screen.physical_cols, 4);

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(5, 8, 96), cursor, 1, false);
        assert_eq!(screen.physical_rows, 5);
        assert_eq!(screen.physical_cols, 8);
    }

    #[test]
    fn resize_shrink_updates_dimensions() {
        let mut screen = test_screen(8, 10, 96);
        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(3, 4, 96), cursor, 1, false);
        assert_eq!(screen.physical_rows, 3);
        assert_eq!(screen.physical_cols, 4);
    }

    #[test]
    fn resize_updates_dpi() {
        let mut screen = test_screen(3, 4, 96);
        assert_eq!(screen.dpi, 96);

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(3, 4, 144), cursor, 1, false);
        assert_eq!(screen.dpi, 144);
    }

    #[test]
    fn read_only_physical_lines_handles_wrapped_ring_storage() {
        let mut screen = test_screen(2, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::with_capacity(4));
        for text in ["a", "b", "c", "d"] {
            screen
                .lines
                .push_back(Line::from_text(text, &attrs, 1, None));
        }
        screen.lines.pop_front();
        screen.lines.pop_front();
        for text in ["e", "f"] {
            screen
                .lines
                .push_back(Line::from_text(text, &attrs, 1, None));
        }
        let (first, second) = screen.lines.legacy_slices().expect("legacy rows");
        assert!(!first.is_empty() && !second.is_empty());

        for (range, expected) in [
            (0..4, vec!["c", "d", "e", "f"]),
            (1..3, vec!["d", "e"]),
            (2..4, vec!["e", "f"]),
            (0..1, vec!["c"]),
            (3..3, vec![]),
        ] {
            let mut calls = 0;
            screen.with_phys_lines(range, |lines| {
                calls += 1;
                let text: Vec<_> = lines
                    .iter()
                    .map(|line| line.as_str().into_owned())
                    .collect();
                assert_eq!(text, expected);
            });
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn reflow_trimmed_shared_tokens_preserve_trailing_virtual_cursor_column() {
        let source = Line::from_text("ab界e\u{301}🚀z   ", &CellAttributes::default(), 1, None);
        let compact = Line::try_compact_logical_rows(core::iter::once(&source), 1).unwrap();
        let mut screen = test_screen(1, 64, 96);
        screen.lines = Rows::Legacy(VecDeque::from([compact.clone()]));
        // Cover the cursor on text and past the final retained nonblank cell.
        for logical_x in [2, source.len() + 2] {
            screen.lines = Rows::Legacy(VecDeque::from([compact.clone()]));
            screen.physical_cols = 64;
            screen.rewrap_cache = Some(Arc::new(LogicalLineWrapCache::with_token_budget(
                Some(screen.compute_layout_signature()),
                vec![compact.clone()],
                0,
            )));
            let mut cursor = (logical_x, 0);
            for cols in [3, 8, 1, 12, 5, 3] {
                cursor = screen.rewrap_lines(
                    (cols, 1),
                    cursor,
                    2,
                    None,
                    &mut SelectionAnchorRegistry::default(),
                    &mut None,
                );
                screen.physical_cols = cols;
                assert_eq!(
                    screen.logical_cursor_from_physical(cursor.0, cursor.1),
                    Some((0, logical_x)),
                );
                assert!(screen
                    .rewrap_cache
                    .as_ref()
                    .unwrap()
                    .logical_lines
                    .iter()
                    .all(|line| line.wrap_source.is_none()));
            }
        }
    }

    #[test]
    fn reflow_cursor_tracks_actual_wide_grapheme_rows() {
        let mut screen = test_screen(1, 6, 96);
        screen.lines = Rows::Legacy(VecDeque::from([Line::from_text(
            "界界界",
            &CellAttributes::default(),
            1,
            None,
        )]));
        // The cursor is on the third grapheme, not its trailing spacer.
        let mut cursor = (4, 0);
        for cols in [3, 5, 2, 4, 6, 3] {
            cursor = screen.rewrap_lines(
                (cols, 1),
                cursor,
                2,
                None,
                &mut SelectionAnchorRegistry::default(),
                &mut None,
            );
            screen.physical_cols = cols;
            assert_eq!(
                screen.logical_cursor_from_physical(cursor.0, cursor.1),
                Some((0, 4))
            );
            assert!(
                screen.lines[cursor.1]
                    .visible_cells()
                    .any(|cell| cell.cell_index() == cursor.0),
                "width {} mapped cursor {:?} onto a spacer or past the line",
                cols,
                cursor
            );
        }
    }

    #[test]
    fn resize_returns_cursor_position() {
        let mut screen = test_screen(4, 6, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("aaa", &attrs, 0, None),
            Line::from_text("bbb", &attrs, 0, None),
            Line::from_text("ccc", &attrs, 0, None),
            Line::from_text("ddd", &attrs, 0, None),
        ]));

        let cursor = test_cursor(2, 1, 1);
        let new_cursor = screen.resize(test_size(4, 8, 96), cursor, 1, false);
        // Cursor should be valid within new dimensions
        assert!(
            (new_cursor.x as usize) < screen.physical_cols,
            "cursor x {} should be < cols {}",
            new_cursor.x,
            screen.physical_cols
        );
    }

    #[test]
    fn resize_same_dimensions_preserves_content() {
        let mut screen = test_screen(2, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("efgh", &attrs, 0, None),
        ]));

        let before: Vec<String> = screen
            .visible_lines()
            .into_iter()
            .map(|l| l.as_str().to_string())
            .collect();

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(2, 4, 96), cursor, 1, false);

        let after: Vec<String> = screen
            .visible_lines()
            .into_iter()
            .map(|l| l.as_str().to_string())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn resize_grow_adds_visible_lines() {
        let mut screen = test_screen(2, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("efgh", &attrs, 0, None),
        ]));

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(4, 4, 96), cursor, 1, false);

        let visible = screen.visible_lines();
        assert_eq!(visible.len(), 4);
    }

    #[test]
    fn cold_scrollback_worker_zero_backlog() {
        let mut worker = ColdScrollbackReflowWorker::default();
        worker.begin_intent(1, 0);
        assert_eq!(worker.backlog_depth(), 0);
        worker.finish_intent(1, std::time::Duration::from_millis(0), 0);
        assert_eq!(worker.active_intent(), None);
        assert_eq!(worker.completed_batches_total(), 0);
    }

    #[test]
    fn cold_scrollback_worker_peak_backlog_tracks_maximum() {
        let mut worker = ColdScrollbackReflowWorker::default();

        // First intent with backlog 50
        worker.begin_intent(1, 50);
        assert_eq!(worker.peak_backlog_depth(), 50);
        worker.finish_intent(1, std::time::Duration::from_millis(5), 50);

        // Second intent with smaller backlog
        worker.begin_intent(2, 20);
        assert_eq!(worker.peak_backlog_depth(), 50, "peak should persist");
        worker.finish_intent(2, std::time::Duration::from_millis(2), 20);
    }

    #[test]
    fn tiered_scrollback_enforces_hot_line_budget() {
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 8,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=16 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        assert!(
            screen.scrollback_rows() <= screen.physical_rows + 2,
            "hot tier should cap in-memory scrollback rows"
        );
        assert!(
            screen.scrollback_tiering.warm_spill_lines_total > 0,
            "scrollback beyond hot budget should spill into tier accounting"
        );
    }

    #[test]
    fn tiered_scrollback_hydrates_evicted_rows_from_cold_sink() {
        let cold_sink = Arc::new(TestColdScrollbackSink::default());
        let mut screen = test_screen_with_config(
            2,
            8,
            96,
            TestTermConfig {
                scrollback: 16,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(cold_sink.clone()),
                ..TestTermConfig::default()
            },
        );
        let attrs = CellAttributes::blank();
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=8 {
            let bottom = screen.phys_row(screen.physical_rows as VisibleRowIndex - 1);
            screen.lines[bottom] = Line::from_text(&format!("line-{seq}"), &attrs, seq, None);
            screen.scroll_up(&region, 1, seq, attrs.clone(), bidi_mode());
        }

        assert!(
            screen.in_memory_scrollback_rows() <= 1,
            "hot tier should keep only the configured resident scrollback"
        );
        assert!(
            cold_sink.retained_scrollback_rows() > 0,
            "evicted rows should be offered to the cold sink"
        );
        assert_eq!(
            screen.scrollback_top_stable_row(),
            cold_sink
                .oldest_scrollback_row()
                .expect("cold sink oldest row")
        );
        assert!(
            screen.reachable_scrollback_rows() > screen.scrollback_rows(),
            "reachable rows should include cold sink history beyond hot memory"
        );

        let batches_before = cold_sink.batch_reads.load(Ordering::Relaxed);
        let (first, lines) = screen.lines_in_stable_range(1..4);
        let texts: Vec<String> = lines.iter().map(|line| line.as_str().to_string()).collect();
        assert_eq!(first, 1);
        assert_eq!(texts, ["line-1", "line-2", "line-3"]);
        assert!(cold_sink.batch_reads.load(Ordering::Relaxed) > batches_before);

        let status = screen.tiered_scrollback_status();
        assert_eq!(
            status.cold_sink_retained_lines,
            cold_sink.retained_scrollback_rows()
        );
        assert!(status.cold_sink_retained_bytes > 0);
    }

    #[test]
    fn tiered_scrollback_retains_rows_in_memory_when_cold_sink_rejects_them() {
        let mut screen = test_screen_with_config(
            2,
            8,
            96,
            TestTermConfig {
                scrollback: 16,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(Arc::new(RejectingColdScrollbackSink)),
                ..TestTermConfig::default()
            },
        );
        let attrs = CellAttributes::blank();
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=8 {
            let bottom = screen.phys_row(screen.physical_rows as VisibleRowIndex - 1);
            screen.lines[bottom] = Line::from_text(&format!("line-{seq}"), &attrs, seq, None);
            screen.scroll_up(&region, 1, seq, attrs.clone(), bidi_mode());
        }

        assert!(
            screen.lines.len() > screen.physical_rows + 1,
            "durability failure must relax the hot-memory bound instead of discarding rows"
        );
        assert_eq!(
            screen.stable_row_index_offset, 0,
            "stable identity may advance only after a row is durably accepted"
        );
        assert_eq!(
            screen.scrollback_tiering.warm_spill_lines_total, 0,
            "rejected rows must not be counted as successful cold spill"
        );
    }

    #[test]
    fn tiered_scrollback_without_cold_sink_preserves_unaccepted_rows() {
        let mut screen = test_screen_with_config(
            2,
            8,
            96,
            TestTermConfig {
                scrollback: 16,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: None,
                ..TestTermConfig::default()
            },
        );
        let attrs = CellAttributes::blank();
        for seq in 1..=8 {
            let bottom = screen.phys_row(1);
            screen.lines[bottom] = Line::from_text(&format!("line-{seq}"), &attrs, seq, None);
            screen.scroll_up(&(0..2), 1, seq, attrs.clone(), bidi_mode());
        }
        let retained: Vec<_> = screen
            .lines
            .iter()
            .map(|line| line.as_str().into_owned())
            .filter(|line| line.starts_with("line-"))
            .collect();
        assert_eq!(
            retained,
            (1..=8).map(|seq| format!("line-{seq}")).collect::<Vec<_>>()
        );
        assert_eq!(screen.stable_row_index_offset, 0);
        assert_eq!(screen.scrollback_tiering.warm_spill_lines_total, 0);
        assert_eq!(screen.scrollback_tiering.cold_spill_lines_total, 0);
    }

    /// ft-qvt9l: a pane whose spill store never opened keeps classic bounded
    /// scrollback. Rows are held until all of `scrollback_lines` is resident,
    /// then the oldest go; before, every row past the hot tier stayed in
    /// memory for the pane's life.
    /// ft-qvt9l.1 on page rows: page_scroll_up offers every row past the hot
    /// tier before trimming any, and a store-less pane at its limit admitted
    /// them all, falling to the hot tier in one scroll. It now keeps exactly
    /// its limit and lets one row go per scroll, as legacy rows do.
    #[test]
    fn page_engine_tiered_scrollback_without_cold_sink_keeps_its_limit() {
        let mut screen = test_screen_with_config(
            2,
            8,
            96,
            TestTermConfig {
                scrollback: 16,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: None,
                grid_engine: Some(GridEngine::Page),
                ..TestTermConfig::default()
            },
        );
        assert_eq!(screen.grid_engine(), GridEngine::Page);
        let attrs = CellAttributes::blank();
        for seq in 1..=40 {
            let offset_before = screen.stable_row_index_offset;
            screen.scroll_up(&(0..2), 1, seq, attrs.clone(), bidi_mode());
            assert!(
                screen.lines.len() <= 2 + 16,
                "{} rows resident after {} scrolls",
                screen.lines.len(),
                seq
            );
            if seq > 16 {
                assert_eq!(
                    screen.lines.len(),
                    2 + 16,
                    "rows resident after {seq} scrolls"
                );
                assert_eq!(
                    screen.stable_row_index_offset,
                    offset_before + 1,
                    "one row goes per scroll at the limit ({seq})"
                );
            }
        }
        assert_eq!(screen.grid_engine(), GridEngine::Page, "the page path ran");
        assert_eq!(screen.stable_row_index_offset, 24);
    }

    #[test]
    fn tiered_scrollback_without_cold_sink_stays_bounded_by_scrollback_lines() {
        let mut screen = test_screen_with_config(
            2,
            8,
            96,
            TestTermConfig {
                scrollback: 16,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1,
                    warm_max_bytes: 0,
                },
                cold_sink: None,
                ..TestTermConfig::default()
            },
        );
        let attrs = CellAttributes::blank();
        for seq in 1..=40 {
            let bottom = screen.phys_row(1);
            screen.lines[bottom] = Line::from_text(&format!("line-{seq}"), &attrs, seq, None);
            let offset_before = screen.stable_row_index_offset;
            screen.scroll_up(&(0..2), 1, seq, attrs.clone(), bidi_mode());
            assert!(
                screen.lines.len() <= 2 + 16,
                "{} rows resident after {} scrolls",
                screen.lines.len(),
                seq
            );
            // ft-qvt9l.1: once full, each scroll lets exactly one row go and
            // recycles it; it used to free a second row and then refuse the
            // next scroll, alternating 17 and 18 resident rows.
            if seq > 16 {
                assert_eq!(
                    screen.lines.len(),
                    2 + 16,
                    "rows resident after {seq} scrolls"
                );
                assert_eq!(
                    screen.stable_row_index_offset,
                    offset_before + 1,
                    "one row goes per scroll at the limit ({seq})"
                );
            }
        }
        let retained: Vec<_> = screen
            .lines
            .iter()
            .map(|line| line.as_str().into_owned())
            .filter(|line| line.starts_with("line-"))
            .collect();
        assert_eq!(
            retained,
            (24..=40)
                .map(|seq| format!("line-{seq}"))
                .collect::<Vec<_>>(),
            "the newest rows stay"
        );
        assert_eq!(screen.lines.len(), 2 + 16);
        // Rows line-1..=line-23 and the screen's first blank row went.
        assert_eq!(screen.stable_row_index_offset, 24, "dropped rows advance");
    }

    #[test]
    fn tiered_scrollback_bounds_hot_memory_during_high_output() {
        let cold_sink = Arc::new(TestColdScrollbackSink::default());
        let hot_lines = 8;
        let configured_scrollback = 128;
        let mut screen = test_screen_with_config(
            4,
            16,
            96,
            TestTermConfig {
                scrollback: configured_scrollback,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(cold_sink.clone()),
                ..TestTermConfig::default()
            },
        );
        let attrs = CellAttributes::blank();
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=2_048 {
            let bottom = screen.phys_row(screen.physical_rows as VisibleRowIndex - 1);
            let text = format!("high-output-{seq:04}-{}", "x".repeat(120));
            screen.lines[bottom] = Line::from_text(&text, &attrs, seq, None);
            screen.scroll_up(&region, 1, seq, attrs.clone(), bidi_mode());
        }

        assert!(
            screen.in_memory_scrollback_rows() <= hot_lines,
            "screen should keep only the configured hot scrollback resident"
        );
        assert!(
            screen.lines.len() <= screen.physical_rows + hot_lines,
            "visible + hot rows should stay bounded after sustained output"
        );
        assert!(
            cold_sink.retained_scrollback_rows() <= configured_scrollback - hot_lines,
            "cold sink retention should cap old reachable rows"
        );
        assert!(
            screen.reachable_scrollback_rows() <= screen.physical_rows + configured_scrollback,
            "reachable history should not grow beyond configured scrollback"
        );
        assert!(
            screen.reachable_scrollback_rows() > screen.lines.len(),
            "cold sink should preserve reachable history beyond hot memory"
        );

        let oldest = screen.scrollback_top_stable_row();
        let (_first, cold_lines) = screen.lines_in_stable_range(oldest..oldest + 5);
        assert_eq!(cold_lines.len(), 5);
        assert!(
            cold_lines
                .iter()
                .all(|line| line.as_str().starts_with("high-output-")),
            "oldest reachable rows should hydrate from cold storage"
        );

        let status = screen.tiered_scrollback_status();
        assert!(status.cold_sink_retained_bytes > 0);
        assert_eq!(
            status.in_memory_scrollback_rows,
            screen.in_memory_scrollback_rows()
        );
    }

    #[test]
    fn zero_scrollback_preserves_no_history_without_tiering() {
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 0,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: false,
                    hot_lines: 0,
                    warm_max_bytes: 0,
                },
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=16 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        assert_eq!(
            screen.scrollback_rows(),
            screen.physical_rows,
            "zero scrollback should retain only the visible rows"
        );
    }

    #[test]
    fn zero_scrollback_preserves_no_history_with_tiering_enabled() {
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 0,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 1000,
                    warm_max_bytes: 64 * 1024 * 1024,
                },
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=16 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        assert_eq!(
            screen.scrollback_rows(),
            screen.physical_rows,
            "tiered mode must not override an explicit zero scrollback budget"
        );
        assert_eq!(
            screen.scrollback_tiering.warm_spill_lines_total, 0,
            "zero scrollback should not accumulate warm-tier spill telemetry"
        );
        assert_eq!(
            screen.scrollback_tiering.cold_spill_lines_total, 0,
            "zero scrollback should not accumulate cold-tier spill telemetry"
        );
        assert_eq!(
            screen.cold_scrollback_worker.completed_lines_total(),
            0,
            "zero scrollback should not drive cold spill worker activity"
        );
    }

    #[test]
    fn tiered_scrollback_spills_overflow_from_warm_to_cold() {
        let warm_max_bytes = std::mem::size_of::<Line>() * 2;
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=32 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        assert!(
            screen.scrollback_tiering.warm_bytes <= warm_max_bytes,
            "warm tier accounting should stay within configured byte budget"
        );
        assert!(
            screen.scrollback_tiering.warm_resident_lines() <= 2,
            "warm tier residency should be bounded by byte budget"
        );
        assert!(
            screen.scrollback_tiering.cold_spill_lines_total > 0,
            "overflow beyond warm budget should roll into cold tier accounting"
        );
    }

    #[test]
    fn tiered_scrollback_cold_spill_updates_worker_metrics() {
        let warm_max_bytes = std::mem::size_of::<Line>() * 2;
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=32 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        let cold_lines = screen.scrollback_tiering.cold_spill_lines_total;
        assert!(cold_lines > 0, "test requires warm→cold overflow to occur");
        assert_eq!(
            screen.cold_scrollback_worker.completed_lines_total(),
            cold_lines,
            "cold worker should account for tiered cold spill line completions"
        );
        assert!(
            screen.cold_scrollback_worker.completed_batches_total() > 0,
            "cold worker should track one or more completion batches"
        );
        assert_eq!(
            screen.cold_scrollback_worker.backlog_depth(),
            0,
            "spill processing should not leave residual backlog"
        );
        assert!(
            screen
                .cold_scrollback_worker
                .completion_throughput_lines_per_sec()
                > 0,
            "cold spill should produce throughput telemetry"
        );
    }

    #[test]
    fn evict_warm_scrollback_flushes_resident_warm_lines() {
        let warm_max_bytes = std::mem::size_of::<Line>() * 64;
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=16 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        let warm_lines_before = screen.scrollback_tiering.warm_resident_lines();
        let warm_bytes_before = screen.scrollback_tiering.warm_bytes;
        assert!(
            warm_lines_before > 0,
            "test requires resident warm-tier lines"
        );
        assert_eq!(
            screen.scrollback_tiering.cold_spill_lines_total, 0,
            "warm tier should still be resident before explicit eviction"
        );

        let evicted = screen.evict_warm_scrollback(999);

        assert_eq!(evicted, warm_lines_before);
        assert_eq!(screen.scrollback_tiering.warm_resident_lines(), 0);
        assert_eq!(screen.scrollback_tiering.warm_bytes, 0);
        assert_eq!(
            screen.scrollback_tiering.cold_spill_lines_total,
            warm_lines_before as u64
        );
        assert_eq!(
            screen.scrollback_tiering.cold_spill_bytes_total,
            warm_bytes_before as u64
        );
        assert_eq!(
            screen.cold_scrollback_worker.completed_lines_total(),
            warm_lines_before as u64
        );
        assert_eq!(screen.cold_scrollback_worker.completed_batches_total(), 1);
        assert_eq!(screen.cold_scrollback_worker.backlog_depth(), 0);
        assert!(
            screen
                .cold_scrollback_worker
                .completion_throughput_lines_per_sec()
                > 0,
            "explicit warm eviction should update cold worker throughput telemetry"
        );
    }

    #[test]
    fn evict_warm_scrollback_noops_when_no_warm_residency_exists() {
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes: std::mem::size_of::<Line>() * 64,
                },
                ..TestTermConfig::default()
            },
        );

        assert_eq!(screen.scrollback_tiering.warm_resident_lines(), 0);
        assert_eq!(screen.evict_warm_scrollback(1000), 0);
        assert_eq!(screen.scrollback_tiering.warm_resident_lines(), 0);
        assert_eq!(screen.scrollback_tiering.cold_spill_lines_total, 0);
        assert_eq!(screen.cold_scrollback_worker.completed_lines_total(), 0);
        assert_eq!(screen.cold_scrollback_worker.completed_batches_total(), 0);
    }

    #[test]
    fn erase_scrollback_retains_hot_and_cold_state_when_clear_does_not_commit() {
        let cold_sink = Arc::new(TestColdScrollbackSink::default());
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes: 0,
                },
                cold_sink: Some(cold_sink.clone()),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);
        for seq in 1..=8 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }
        let lines_before: Vec<_> = screen
            .lines
            .iter()
            .map(|line| {
                (
                    line.as_str().into_owned(),
                    line.current_seqno(),
                    line.last_cell_was_wrapped(),
                )
            })
            .collect();
        let offset_before = screen.stable_row_index_offset;
        let tiering_before = (
            screen.scrollback_tiering.warm_line_bytes.clone(),
            screen.scrollback_tiering.warm_bytes,
            screen.scrollback_tiering.warm_spill_lines_total,
            screen.scrollback_tiering.warm_spill_bytes_total,
            screen.scrollback_tiering.cold_spill_lines_total,
            screen.scrollback_tiering.cold_spill_bytes_total,
        );
        let cold_rows_before = cold_sink.retained_scrollback_rows();
        cold_sink.fail_clear.store(true, Ordering::Relaxed);
        let coordinate_witness = screen.capture_coordinate_witness();

        assert_eq!(
            screen.erase_scrollback(),
            Err(crate::config::ScrollbackSpillError::StorageUnavailable)
        );
        assert!(screen.matches_coordinate_witness(&coordinate_witness));
        let lines_after: Vec<_> = screen
            .lines
            .iter()
            .map(|line| {
                (
                    line.as_str().into_owned(),
                    line.current_seqno(),
                    line.last_cell_was_wrapped(),
                )
            })
            .collect();
        assert_eq!(lines_after, lines_before);
        assert_eq!(screen.stable_row_index_offset, offset_before);
        assert_eq!(
            (
                screen.scrollback_tiering.warm_line_bytes.clone(),
                screen.scrollback_tiering.warm_bytes,
                screen.scrollback_tiering.warm_spill_lines_total,
                screen.scrollback_tiering.warm_spill_bytes_total,
                screen.scrollback_tiering.cold_spill_lines_total,
                screen.scrollback_tiering.cold_spill_bytes_total,
            ),
            tiering_before
        );
        assert_eq!(cold_sink.retained_scrollback_rows(), cold_rows_before);
    }

    #[test]
    fn erase_scrollback_resets_tiered_scrollback_state_and_worker_metrics() {
        let warm_max_bytes = std::mem::size_of::<Line>() * 2;
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=32 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        assert!(
            screen.scrollback_tiering.warm_spill_lines_total > 0,
            "test requires pre-existing tier telemetry"
        );
        assert!(
            screen.scrollback_tiering.cold_spill_lines_total > 0,
            "test requires pre-existing cold spill telemetry"
        );
        assert!(
            screen.cold_scrollback_worker.completed_lines_total() > 0,
            "test requires pre-existing cold spill worker activity"
        );

        screen
            .erase_scrollback()
            .expect("test scrollback clear should commit");

        assert_eq!(
            screen.scrollback_rows(),
            screen.physical_rows,
            "erase_scrollback should leave only visible rows resident"
        );
        assert!(
            screen.scrollback_tiering.warm_line_bytes.is_empty(),
            "erase_scrollback should clear warm-tier residency tracking"
        );
        assert_eq!(screen.scrollback_tiering.warm_bytes, 0);
        assert_eq!(screen.scrollback_tiering.warm_spill_lines_total, 0);
        assert_eq!(screen.scrollback_tiering.warm_spill_bytes_total, 0);
        assert_eq!(screen.scrollback_tiering.cold_spill_lines_total, 0);
        assert_eq!(screen.scrollback_tiering.cold_spill_bytes_total, 0);
        assert_eq!(screen.cold_scrollback_worker.active_intent(), None);
        assert_eq!(screen.cold_scrollback_worker.backlog_depth(), 0);
        assert_eq!(screen.cold_scrollback_worker.peak_backlog_depth(), 0);
        assert_eq!(
            screen
                .cold_scrollback_worker
                .completion_throughput_lines_per_sec(),
            0
        );
        assert_eq!(screen.cold_scrollback_worker.completed_lines_total(), 0);
        assert_eq!(screen.cold_scrollback_worker.completed_batches_total(), 0);
        assert_eq!(screen.cold_scrollback_worker.cancellation_count(), 0);
    }

    #[test]
    fn tiered_scrollback_status_reports_current_config_and_metrics() {
        let warm_max_bytes = std::mem::size_of::<Line>() * 2;
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes,
                },
                cold_sink: Some(Arc::new(TestColdScrollbackSink::default())),
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=32 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }

        let status = screen.tiered_scrollback_status();
        assert_eq!(screen.try_tiered_scrollback_status(), Ok(Some(status)));
        assert!(status.tiering_enabled);
        assert_eq!(status.configured_scrollback_rows, 10);
        assert_eq!(status.configured_hot_lines, 2);
        assert_eq!(status.configured_warm_max_bytes, warm_max_bytes);
        assert_eq!(status.visible_rows, 2);
        assert!(
            status.in_memory_scrollback_rows <= 2,
            "hot tier should bound the in-memory scrollback rows"
        );
        assert_eq!(
            status.warm_spill_lines_total,
            status.cold_spill_lines_total + status.warm_resident_lines as u64
        );
        assert_eq!(
            status.warm_spill_bytes_total,
            status.cold_spill_bytes_total + status.warm_resident_bytes as u64
        );
        assert_eq!(
            status.cold_worker_completed_lines_total,
            status.cold_spill_lines_total
        );
        assert!(
            status.cold_worker_completed_batches_total > 0,
            "cold spill should produce completion batches"
        );
        assert!(
            status.cold_worker_completion_throughput_lines_per_sec > 0,
            "cold spill should record throughput telemetry"
        );
    }

    #[test]
    fn erase_scrollback_resets_tiered_scrollback_status_but_keeps_config() {
        let warm_max_bytes = std::mem::size_of::<Line>() * 2;
        let mut screen = test_screen_with_config(
            2,
            4,
            96,
            TestTermConfig {
                scrollback: 10,
                scrollback_tier: crate::config::ScrollbackTierConfig {
                    enabled: true,
                    hot_lines: 2,
                    warm_max_bytes,
                },
                ..TestTermConfig::default()
            },
        );
        let region: Range<VisibleRowIndex> = 0..(screen.physical_rows as VisibleRowIndex);

        for seq in 1..=32 {
            screen.scroll_up(&region, 1, seq, CellAttributes::blank(), bidi_mode());
        }
        screen
            .erase_scrollback()
            .expect("test scrollback clear should commit");

        let status = screen.tiered_scrollback_status();
        assert!(status.tiering_enabled);
        assert_eq!(status.configured_scrollback_rows, 10);
        assert_eq!(status.configured_hot_lines, 2);
        assert_eq!(status.configured_warm_max_bytes, warm_max_bytes);
        assert_eq!(status.visible_rows, 2);
        assert_eq!(status.in_memory_scrollback_rows, 0);
        assert_eq!(status.warm_resident_lines, 0);
        assert_eq!(status.warm_resident_bytes, 0);
        assert_eq!(status.warm_spill_lines_total, 0);
        assert_eq!(status.warm_spill_bytes_total, 0);
        assert_eq!(status.cold_spill_lines_total, 0);
        assert_eq!(status.cold_spill_bytes_total, 0);
        assert_eq!(status.cold_worker_peak_backlog_depth, 0);
        assert_eq!(status.cold_worker_completion_throughput_lines_per_sec, 0);
        assert_eq!(status.cold_worker_completed_lines_total, 0);
        assert_eq!(status.cold_worker_completed_batches_total, 0);
        assert_eq!(status.cold_worker_cancellation_count, 0);
    }

    #[test]
    fn multiple_resizes_preserve_rewrap_cache_integrity() {
        let mut screen = test_screen(3, 6, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdef", &attrs, 0),
            Line::from_text("ghij", &attrs, 0, None),
            Line::from_text("klmn", &attrs, 0, None),
        ]));

        let cursor = test_cursor(0, 0, 1);
        // Resize through multiple widths
        let cursor = screen.resize(test_size(3, 4, 96), cursor, 1, false);
        let cursor = screen.resize(test_size(3, 8, 96), cursor, 2, false);
        let _ = screen.resize(test_size(3, 3, 96), cursor, 3, false);

        // Cache should exist and contain entries
        let cache = screen.rewrap_cache.as_ref().expect("cache should exist");
        assert!(
            !cache.wrapped_by_key.is_empty(),
            "cache should have at least one entry after multiple resizes"
        );
    }

    #[test]
    fn last_good_frame_lifecycle_capture_count_increases_per_resize() {
        let mut screen = test_screen(2, 4, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("abcd", &attrs, 0, None),
            Line::from_text("efgh", &attrs, 0, None),
        ]));

        let cursor = test_cursor(0, 0, 1);
        let cursor = screen.resize(test_size(2, 3, 96), cursor, 1, false);
        let count_after_first = screen.last_good_frame_lifecycle.capture_count;

        let _ = screen.resize(test_size(2, 5, 96), cursor, 2, false);
        let count_after_second = screen.last_good_frame_lifecycle.capture_count;

        assert!(
            count_after_second > count_after_first,
            "capture count should increase: {} > {}",
            count_after_second,
            count_after_first
        );
    }

    // --- Resize quality / readability gate tests ---

    #[test]
    fn config_change_recomputes_cached_wraps_under_current_policy() {
        let mut screen = test_screen(3, 10, 96);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdefghij", &attrs, 1),
            Line::from_text_with_wrapped_last_col("klmnopqrst", &attrs, 1),
            Line::from_text("uvwx", &attrs, 1, None),
        ]));
        let mut cursor = test_cursor(0, 0, 1);
        for (seqno, cols) in [(2, 8), (3, 5), (4, 8)] {
            cursor = screen.resize(test_size(3, cols, 96), cursor, seqno, false);
        }
        let (_, _, _, cached, _) = screen
            .logical_wraps_for_resize(5, 5, true, &|| false)
            .unwrap();
        assert!(cached, "exercise a previously cached target width");
        assert!(screen.last_resize_wrap_scorecard.is_none());

        // Installing the same policy must keep useful whole-line wraps.
        let unchanged = Arc::clone(&screen.config);
        screen.set_config(&unchanged);
        let (_, _, _, cached, _) = screen
            .logical_wraps_for_resize(5, 5, true, &|| false)
            .unwrap();
        assert!(cached, "unchanged policy should retain cached wraps");

        let scored: Arc<dyn TerminalConfiguration> = Arc::new(TestTermConfig {
            scorecard_enabled: true,
            ..TestTermConfig::default()
        });
        screen.set_config(&scored);
        let mut uncached = screen.clone();
        uncached.rewrap_cache = None;
        let _ = uncached.resize(test_size(3, 5, 96), cursor, 6, false);
        let _ = screen.resize(test_size(3, 5, 96), cursor, 6, false);
        let scorecard = screen
            .last_resize_wrap_scorecard
            .as_ref()
            .expect("newly enabled scoring must execute even at a previously cached width");
        assert!(scorecard.scored_lines > 0);
        assert_eq!(
            screen.last_resize_wrap_scorecard,
            uncached.last_resize_wrap_scorecard
        );
        let text = |screen: &Screen| {
            screen
                .lines
                .iter()
                .map(|line| (line.as_str().into_owned(), line.last_cell_was_wrapped()))
                .collect::<Vec<_>>()
        };
        assert_eq!(text(&screen), text(&uncached));

        screen.set_config(&unchanged);
        assert!(screen.last_resize_wrap_scorecard.is_none());
        assert!(screen.last_resize_wrap_gate_payload.is_none());
    }

    fn test_screen_with_scorecard(rows: usize, cols: usize) -> Screen {
        test_screen_with_config(
            rows,
            cols,
            96,
            TestTermConfig {
                scrollback: 256,
                scrollback_tier: crate::config::ScrollbackTierConfig::default(),
                cold_sink: None,
                kp_cost_model: MonospaceKpCostModel::terminal_default(),
                scorecard_enabled: true,
                readability_gate: ResizeReadabilityGatePolicy {
                    enabled: true,
                    max_line_badness_delta: 500,
                    max_total_badness_delta: 2000,
                    max_fallback_ratio_percent: 20,
                },
                ..TestTermConfig::default()
            },
        )
    }

    #[test]
    fn cached_width_restores_its_readability_scorecard_and_gate_payload() {
        let mut screen = test_screen_with_scorecard(3, 20);
        let attrs = CellAttributes::blank();
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text(
                "alpha beta gamma delta epsilon zeta eta theta",
                &attrs,
                1,
                None,
            ),
            Line::from_text("one two three four five six seven eight", &attrs, 1, None),
            Line::new(1),
        ]));
        let mut cursor = screen.resize(test_size(3, 8, 96), test_cursor(0, 0, 1), 2, false);
        let narrow_scorecard = screen.last_resize_wrap_scorecard.clone();
        let narrow_payload = screen.last_resize_wrap_gate_payload.clone();
        assert!(narrow_scorecard.as_ref().unwrap().scored_lines > 0);
        cursor = screen.resize(test_size(3, 80, 96), cursor, 3, false);
        assert_ne!(screen.last_resize_wrap_scorecard, narrow_scorecard);
        assert!(screen
            .rewrap_cache
            .as_ref()
            .unwrap()
            .wrapped_by_key
            .contains_key(&WrapCacheKey {
                physical_cols: 8,
                dpi: 96,
            }));
        let _ = screen.resize(test_size(3, 8, 96), cursor, 4, false);
        assert_eq!(screen.last_resize_wrap_scorecard, narrow_scorecard);
        assert_eq!(screen.last_resize_wrap_gate_payload, narrow_payload);
    }

    #[test]
    fn scorecard_records_when_enabled() {
        let mut screen = test_screen_with_scorecard(3, 10);
        let attrs = CellAttributes::blank();

        // Insert a line that will wrap (longer than 10 cols)
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdefghijklmnop", &attrs, 0),
            Line::from_text("rest", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(3, 8, 96), cursor, 1, false);

        assert!(
            screen.last_resize_wrap_scorecard.is_some(),
            "scorecard should be populated when scorecard_enabled is true"
        );

        let scorecard = screen.last_resize_wrap_scorecard.as_ref().unwrap();
        assert!(
            scorecard.scored_lines > 0,
            "scorecard should track at least one scored line"
        );
    }

    #[test]
    fn scorecard_not_recorded_when_disabled() {
        let mut screen = test_screen(3, 10, 96);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col("abcdefghijklmnop", &attrs, 0),
            Line::from_text("rest", &attrs, 0, None),
            Line::new(0),
        ]));

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(3, 8, 96), cursor, 1, false);

        assert!(
            screen.last_resize_wrap_scorecard.is_none(),
            "scorecard should be None when scorecard_enabled is false"
        );
    }

    #[test]
    fn gate_status_disabled_when_gate_off() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 10,
            dp_lines: 5,
            fallback_lines: 5,
            greedy_total_cost: 100,
            selected_total_cost: 200,
            max_badness_delta: 9999,
            total_badness_delta: 99999,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: false,
            max_line_badness_delta: 1,
            max_total_badness_delta: 1,
            max_fallback_ratio_percent: 1,
        };
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Disabled,
            "gate should report Disabled when not enabled, regardless of metrics"
        );
    }

    #[test]
    fn gate_pass_when_within_thresholds() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 100,
            dp_lines: 95,
            fallback_lines: 5,
            greedy_total_cost: 1000,
            selected_total_cost: 800,
            max_badness_delta: 100,
            total_badness_delta: 500,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Pass,
            "gate should pass when all metrics are within thresholds"
        );
    }

    #[test]
    fn gate_fails_on_line_badness_exceeded() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 10,
            dp_lines: 10,
            fallback_lines: 0,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 501,
            total_badness_delta: 501,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Fail(ResizeWrapGateFailureReason::LineBadnessDeltaExceeded),
            "gate should fail when max_badness_delta exceeds threshold"
        );
    }

    #[test]
    fn gate_fails_on_total_badness_exceeded() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 10,
            dp_lines: 10,
            fallback_lines: 0,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 100,
            total_badness_delta: 2001,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Fail(ResizeWrapGateFailureReason::TotalBadnessDeltaExceeded),
            "gate should fail when total_badness_delta exceeds threshold"
        );
    }

    #[test]
    fn gate_fails_on_fallback_ratio_exceeded() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 10,
            dp_lines: 7,
            fallback_lines: 3,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 100,
            total_badness_delta: 500,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        // 3/10 = 30% > 20% threshold
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Fail(ResizeWrapGateFailureReason::FallbackRatioExceeded),
            "gate should fail when fallback ratio exceeds threshold"
        );
    }

    #[test]
    fn gate_pass_at_exact_fallback_boundary() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 10,
            dp_lines: 8,
            fallback_lines: 2,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 100,
            total_badness_delta: 500,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        // 2/10 = 20% == 20% threshold (not exceeded)
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Pass,
            "gate should pass when fallback ratio is exactly at threshold"
        );
    }

    #[test]
    fn scorecard_record_line_accumulates_correctly() {
        let mut scorecard = ResizeWrapScorecard::default();

        scorecard.record_line(MonospaceLineWrapScorecard {
            mode: MonospaceWrapMode::Dp,
            greedy_total_cost: 50,
            selected_total_cost: 40,
            badness_delta: 100,
            greedy_forced_breaks: 0,
            selected_forced_breaks: 0,
            line_count: 1,
            estimated_states: 10,
            evaluated_states: 8,
        });
        scorecard.record_line(MonospaceLineWrapScorecard {
            mode: MonospaceWrapMode::Fallback,
            greedy_total_cost: 30,
            selected_total_cost: 25,
            badness_delta: 200,
            greedy_forced_breaks: 1,
            selected_forced_breaks: 0,
            line_count: 1,
            estimated_states: 5,
            evaluated_states: 5,
        });
        scorecard.record_line(MonospaceLineWrapScorecard {
            mode: MonospaceWrapMode::Dp,
            greedy_total_cost: 20,
            selected_total_cost: 15,
            badness_delta: 50,
            greedy_forced_breaks: 0,
            selected_forced_breaks: 0,
            line_count: 1,
            estimated_states: 8,
            evaluated_states: 6,
        });

        assert_eq!(scorecard.scored_lines, 3);
        assert_eq!(scorecard.dp_lines, 2);
        assert_eq!(scorecard.fallback_lines, 1);
        assert_eq!(scorecard.greedy_total_cost, 100);
        assert_eq!(scorecard.selected_total_cost, 80);
        assert_eq!(scorecard.max_badness_delta, 200);
        assert_eq!(scorecard.total_badness_delta, 350);
    }

    #[test]
    fn scorecard_machine_payload_contains_all_fields() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 5,
            dp_lines: 4,
            fallback_lines: 1,
            greedy_total_cost: 500,
            selected_total_cost: 400,
            max_badness_delta: 100,
            total_badness_delta: 300,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        let payload = scorecard.to_machine_payload(policy);
        assert!(payload.contains("\"gate\":\"resize_wrap_readability\""));
        assert!(payload.contains("\"status\":\"pass\""));
        assert!(payload.contains("\"reason\":null"));
        assert!(payload.contains("\"scored_lines\":5"));
        assert!(payload.contains("\"dp_lines\":4"));
        assert!(payload.contains("\"fallback_lines\":1"));
        assert!(payload.contains("\"max_badness_delta\":100"));
        assert!(payload.contains("\"total_badness_delta\":300"));
        assert!(payload.contains("\"enabled\":true"));
        assert!(payload.contains("\"max_line_badness_delta\":500"));
    }

    #[test]
    fn scorecard_machine_payload_reports_failure_reason() {
        let scorecard = ResizeWrapScorecard {
            scored_lines: 1,
            dp_lines: 1,
            fallback_lines: 0,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 600,
            total_badness_delta: 600,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        let payload = scorecard.to_machine_payload(policy);
        assert!(payload.contains("\"status\":\"fail\""));
        assert!(payload.contains("\"reason\":\"line_badness_delta_exceeded\""));
    }

    #[test]
    fn fallback_ratio_percent_zero_when_no_lines() {
        let scorecard = ResizeWrapScorecard::default();
        assert_eq!(scorecard.fallback_ratio_percent(), 0);
    }

    #[test]
    fn line_badness_priority_over_total_badness() {
        // When both line and total badness exceed thresholds,
        // line badness should be reported first (checked first).
        let scorecard = ResizeWrapScorecard {
            scored_lines: 1,
            dp_lines: 1,
            fallback_lines: 0,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 600,
            total_badness_delta: 3000,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Fail(ResizeWrapGateFailureReason::LineBadnessDeltaExceeded),
            "line badness check should take priority over total badness"
        );
    }

    // --- Content-specific reflow tests (ft-1memj.29) ---

    #[test]
    fn scorecard_clean_code_reflows_with_low_badness() {
        // Short code-like lines should reflow cleanly with low badness.
        let mut screen = test_screen_with_scorecard(5, 40);
        let attrs = CellAttributes::blank();

        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text("fn main() {", &attrs, 0, None),
            Line::from_text("    println!(\"hello\");", &attrs, 0, None),
            Line::from_text("}", &attrs, 0, None),
            Line::new(0),
            Line::new(0),
        ]));

        let cursor = test_cursor(0, 3, 1);
        let _ = screen.resize(test_size(5, 30, 96), cursor, 1, false);

        if let Some(ref scorecard) = screen.last_resize_wrap_scorecard {
            // Clean code that fits should have zero or very low badness.
            // Lines are short enough to not require wrapping at 30 cols.
            assert!(
                scorecard.max_badness_delta <= 500,
                "clean code should have low max badness: got {}",
                scorecard.max_badness_delta
            );
        }
    }

    #[test]
    fn scorecard_wide_line_reflows_with_higher_badness() {
        // A very wide line should cause measurable badness when resized narrow.
        let mut screen = test_screen_with_scorecard(3, 120);
        let attrs = CellAttributes::blank();

        // Create a wide line that will definitely wrap
        let wide_line = "x".repeat(100);
        screen.lines = Rows::Legacy(VecDeque::from(vec![
            Line::from_text_with_wrapped_last_col(&wide_line, &attrs, 0),
            Line::new(0),
            Line::new(0),
        ]));

        let cursor = test_cursor(0, 0, 1);
        let _ = screen.resize(test_size(3, 20, 96), cursor, 1, false);

        if let Some(ref scorecard) = screen.last_resize_wrap_scorecard {
            assert!(
                scorecard.scored_lines > 0,
                "wide line should produce scored lines"
            );
        }
    }

    #[test]
    fn scorecard_default_is_zero() {
        let scorecard = ResizeWrapScorecard::default();
        assert_eq!(scorecard.scored_lines, 0);
        assert_eq!(scorecard.dp_lines, 0);
        assert_eq!(scorecard.fallback_lines, 0);
        assert_eq!(scorecard.greedy_total_cost, 0);
        assert_eq!(scorecard.selected_total_cost, 0);
        assert_eq!(scorecard.max_badness_delta, 0);
        assert_eq!(scorecard.total_badness_delta, 0);
    }

    #[test]
    fn gate_fallback_ratio_triggers_before_total_badness() {
        // When fallback ratio is exceeded but total badness is not,
        // the gate should fail with FallbackRatioExceeded.
        let scorecard = ResizeWrapScorecard {
            scored_lines: 10,
            dp_lines: 5,
            fallback_lines: 5,
            greedy_total_cost: 100,
            selected_total_cost: 80,
            max_badness_delta: 50,
            total_badness_delta: 200,
        };
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        // 5/10 = 50% > 20%
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Fail(ResizeWrapGateFailureReason::FallbackRatioExceeded),
        );
    }

    #[test]
    fn scorecard_gate_pass_for_zero_scored_lines() {
        // Edge case: no lines scored at all — should still pass gate.
        let scorecard = ResizeWrapScorecard::default();
        let policy = ResizeReadabilityGatePolicy {
            enabled: true,
            max_line_badness_delta: 500,
            max_total_badness_delta: 2000,
            max_fallback_ratio_percent: 20,
        };
        assert_eq!(
            scorecard.gate_status(policy),
            ResizeWrapGateStatus::Pass,
            "zero scored lines should not trigger any gate failure"
        );
    }

    #[cfg(feature = "use_serde")]
    #[test]
    fn authoritative_geometry_preserves_busy_and_advances_on_real_eviction() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let source = Line::from_text("cold", &CellAttributes::blank(), 1, None);
        // Plant cold rows -5..0 in the sink
        {
            let mut rows = sink.rows.lock().unwrap();
            for r in -5..0 {
                rows.insert(r, source.clone());
            }
        }
        let mut screen = test_screen_with_config(
            3,
            8,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );

        // Before refresh, direct legacy read queries sink directly and sees -5..3
        assert_eq!(screen.scrollback_geometry(), (-5, 8));
        assert_eq!(screen.scrollback_top_stable_row(), -5);

        // Successful refresh establishes cached cold observation
        assert_eq!(screen.refresh_cold_source_observation(), Ok(Some(true)));
        assert_eq!(screen.observed_scrollback_geometry(), Some((-5, 8)));
        assert_eq!(screen.scrollback_geometry(), (-5, 8));

        // Hold exact cold metadata lock on a background thread to simulate writer contention
        let (lock_tx, lock_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let sink_clone = sink.clone();
        let handle = std::thread::spawn(move || {
            let _guard = sink_clone.rows.lock().unwrap();
            lock_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        lock_rx.recv().unwrap();

        // While lock is held:
        // 1. refresh_cold_source_observation returns Err(ColdReadMetadataBusy)
        assert_eq!(
            screen.refresh_cold_source_observation(),
            Err(ColdReadMetadataBusy)
        );
        // 2. Infallible legacy reads fall back to identity-matched cached observation on Busy,
        //    computing newest from live hot rows rather than fabricating eviction to hot_top (0)
        assert_eq!(screen.scrollback_geometry(), (-5, 8));
        assert_eq!(screen.scrollback_top_stable_row(), -5);

        // Release the lock
        release_tx.send(()).unwrap();
        handle.join().unwrap();

        // Plant real eviction: remove rows -5 and -4 from the sink
        {
            let mut rows = sink.rows.lock().unwrap();
            rows.remove(&-5);
            rows.remove(&-4);
        }

        // Direct legacy read after real eviction WITHOUT preceding try_capture refresh
        // must see actual Ready eviction immediately!
        assert_eq!(
            screen.scrollback_geometry(),
            (-3, 6),
            "direct legacy read must reflect real eviction without requiring a preceding refresh"
        );
        assert_eq!(screen.scrollback_top_stable_row(), -3);

        // Refresh updates the authoritative cached observation
        assert_eq!(screen.refresh_cold_source_observation(), Ok(Some(true)));
        assert_eq!(screen.observed_scrollback_geometry(), Some((-3, 6)));

        // Scrollback erase clears observation and resets
        screen.erase_scrollback().unwrap();
        assert_eq!(screen.observed_scrollback_geometry(), None);
        assert_eq!(screen.refresh_cold_source_observation(), Ok(Some(true)));
        assert_eq!(screen.observed_scrollback_geometry(), Some((0, 3)));
        assert_eq!(screen.scrollback_geometry(), (0, 3));

        // When interval capture returns Unavailable, observed_scrollback_geometry returns None
        #[derive(Debug)]
        struct UnavailableSink;
        impl crate::config::ScrollbackSpillSink for UnavailableSink {
            fn try_capture_scrollback_interval(&self) -> crate::config::ScrollbackIntervalCapture {
                crate::config::ScrollbackIntervalCapture::Unavailable
            }
            fn store_scrollback_line(&self, _: StableRowIndex, _: &Line, _: usize) -> bool {
                false
            }
            fn load_scrollback_line(&self, _: StableRowIndex) -> Option<Line> {
                None
            }
            fn oldest_scrollback_row(&self) -> Option<StableRowIndex> {
                None
            }
            fn retained_scrollback_rows(&self) -> usize {
                0
            }
            fn retained_scrollback_bytes(&self) -> usize {
                0
            }
            fn snapshot_scrollback(
                &self,
                _: StableRowIndex,
                _: crate::config::ScrollbackSnapshotLimits,
            ) -> Result<crate::config::ScrollbackSnapshot, crate::config::ScrollbackSpillError>
            {
                Err(crate::config::ScrollbackSpillError::StorageUnavailable)
            }
            fn replace_scrollback_prefix(
                &self,
                _: Option<crate::config::ScrollbackSnapshotGeneration>,
                _: crate::config::ScrollbackPrefix<'_>,
                _: usize,
            ) -> Result<crate::config::ScrollbackReplaceCommit, crate::config::ScrollbackSpillError>
            {
                Err(crate::config::ScrollbackSpillError::StorageUnavailable)
            }
            fn clear_scrollback(
                &self,
            ) -> Result<crate::config::ScrollbackClearCommit, crate::config::ScrollbackSpillError>
            {
                Err(crate::config::ScrollbackSpillError::StorageUnavailable)
            }
        }
        let mut unavail_screen = test_screen_with_config(
            3,
            8,
            96,
            TestTermConfig {
                cold_sink: Some(Arc::new(UnavailableSink)),
                ..TestTermConfig::default()
            },
        );
        assert_eq!(unavail_screen.refresh_cold_source_observation(), Ok(None));
        assert_eq!(unavail_screen.observed_scrollback_geometry(), None);
    }

    /// ft-wpgjw: evicting the oldest cold rows keeps every retained row's
    /// stable coordinates, so without an installed cold visual layout it is
    /// not a coordinate change; it still refreshes the observation (geometry,
    /// index budget). Losing newer rows or the lineage is a change.
    #[cfg(feature = "use_serde")]
    #[test]
    fn evicting_oldest_cold_rows_is_not_a_coordinate_change() {
        let sink = Arc::new(TestColdScrollbackSink::default());
        let source = Line::from_text("cold", &CellAttributes::blank(), 1, None);
        {
            let mut rows = sink.rows.lock().unwrap();
            for r in -6..0 {
                rows.insert(r, source.clone());
            }
        }
        let mut screen = test_screen_with_config(
            3,
            8,
            96,
            TestTermConfig {
                cold_sink: Some(sink.clone()),
                ..TestTermConfig::default()
            },
        );
        assert_eq!(screen.refresh_cold_source_coordinates(), Ok(Some(true)));
        assert_eq!(screen.refresh_cold_source_coordinates(), Ok(Some(false)));
        assert_eq!(screen.observed_scrollback_geometry(), Some((-6, 9)));

        sink.rows.lock().unwrap().remove(&-6);
        assert_eq!(
            screen.refresh_cold_source_coordinates(),
            Ok(Some(false)),
            "oldest-row eviction leaves retained coordinates alone"
        );
        assert_eq!(screen.observed_scrollback_geometry(), Some((-5, 8)));
        sink.rows.lock().unwrap().remove(&-5);
        assert_eq!(
            screen.refresh_cold_source_observation(),
            Ok(Some(true)),
            "the observation itself still changed"
        );

        sink.rows.lock().unwrap().remove(&-1);
        assert_eq!(
            screen.refresh_cold_source_coordinates(),
            Ok(Some(true)),
            "losing the newest cold row is a change"
        );
        *sink.interval_identity.lock().unwrap() =
            crate::config::ScrollbackIntervalIdentity::default();
        assert_eq!(
            screen.refresh_cold_source_coordinates(),
            Ok(Some(true)),
            "a new lineage is a change"
        );
        {
            let mut rows = sink.rows.lock().unwrap();
            rows.remove(&-4);
            rows.remove(&-3);
            rows.remove(&-2);
        }
        assert_eq!(
            screen.refresh_cold_source_coordinates(),
            Ok(Some(true)),
            "evicting every observed row is a change"
        );
    }
}
